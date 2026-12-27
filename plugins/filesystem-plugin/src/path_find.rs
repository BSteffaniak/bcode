//! `filesystem.find`: one rule, three interchangeable backends.
//!
//! # The rule
//!
//! * A pattern without a slash matches the name of an entry at any depth. `*.rs` matches
//!   `src/lib.rs`.
//! * A pattern with a slash matches the whole path relative to the search root. `src/*.rs`
//!   matches `src/lib.rs`, but neither `src/a/b.rs` nor `x/src/lib.rs`; `**/src/**/*.rs`
//!   matches all of them. A leading `./` counts as a slash but is otherwise ignored, and an
//!   absolute pattern is accepted when it lies below the search root.
//! * `*` and `?` stay within one path component, `**` spans components, `[…]` and `{a,b}`
//!   work as usual. Matching is case-sensitive. An entry spelled exactly like the pattern
//!   also matches, so `app/[id]/page.tsx` finds that file.
//! * A pattern that ends with a slash matches directories only. That slash alone does not
//!   anchor it to the search root: `src/` matches at any depth.
//! * Hidden entries are searched like all others.
//! * Entries that Git ignores in a repository, or that an `.ignore` file names, are left out,
//!   and `.git` directories are not entered. `include_ignored` searches both. The result says
//!   when one of them may hold a match. A search path is always searched, even if ignored.
//! * Symlinks match by their own name. Symlinked directories are not entered, except for
//!   the search root itself; the result counts them.
//! * Matches that the permission rules do not let the call read are left out and counted.
//! * Over the result limit, the entries closest to the search root are kept.
//!
//! # How the backends agree
//!
//! `fd` and `find` have different glob dialects and different defaults for what they skip.
//! Every backend therefore only lists directories, and [`Search`] alone decides what matches,
//! what is ignored, and what to enter. It goes through the tree one level at a time and
//! enters only directories that can hold a match. So whatever ends a search early, the limit
//! or the time, no entry of an earlier level is missing.

use super::{
    DEFAULT_FIND_MAX_RESULTS, FindRequest, FindResponse, ProgressReporter, SearchBudget,
    command_exists, configure_command_for_timeout, denied_message, run_external_command_with,
    skipped,
};
use crate::text_search::Readable;
use bcode_plugin_sdk::ServiceCancellation;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Error, ErrorKind, Read};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

/// Failures quoted in a response; the rest are only counted.
const MAX_QUOTED_FAILURES: usize = 3;
const MAX_QUOTED_FAILURE_CHARS: usize = 300;
/// Ignored entries named in a response; the rest are only counted.
const MAX_NAMED_IGNORED: usize = 3;
/// Matches that the host is asked about at once.
const ADMISSION_BATCH: usize = 1024;
/// Bytes of directory paths passed to a program at once. Windows limits a command line to
/// 32 KiB; Unix systems allow far more.
const MAX_BATCH_BYTES: usize = if cfg!(windows) { 16 * 1024 } else { 64 * 1024 };

/// A program or implementation that lists the entries of directories.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backend {
    /// The `fd` program.
    Fd,
    /// The Unix `find` program. Windows has an unrelated program of that name.
    Find,
    /// The standard library, which is always available.
    Rust,
}

impl Backend {
    /// All backends in order of preference.
    const ALL: [Self; 3] = [Self::Fd, Self::Find, Self::Rust];

    /// Whether the program of this name does what the backend needs on this platform.
    const fn supported(self) -> bool {
        cfg!(unix) || !matches!(self, Self::Find)
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Fd => "fd",
            Self::Find => "find",
            Self::Rust => "rust",
        }
    }
}

/// Find paths with the first backend that is available, leaving out what `readable` does not let
/// the call read.
///
/// # Errors
///
/// * It is not known which paths the call may read.
/// * The pattern is not valid.
/// * The search root is missing or is not a directory.
/// * A backend could not be run.
pub async fn find_paths(
    request: &FindRequest,
    readable: &impl Readable,
    cancellation: &ServiceCancellation,
    mut progress: Option<&mut ProgressReporter>,
) -> Result<FindResponse, Error> {
    for backend in Backend::ALL {
        if let Some(response) = find_paths_with(
            backend,
            request,
            readable,
            cancellation,
            progress.as_deref_mut(),
        )
        .await?
        {
            return Ok(response);
        }
    }
    Err(Error::other("no find backend is available"))
}

/// Find paths with one backend, or return `None` when it is not usable on this machine.
async fn find_paths_with(
    backend: Backend,
    request: &FindRequest,
    readable: &impl Readable,
    cancellation: &ServiceCancellation,
    progress: Option<&mut ProgressReporter>,
) -> Result<Option<FindResponse>, Error> {
    let pattern = Pattern::new(&request.pattern, &request.path)?;
    let metadata = std::fs::metadata(&request.path).map_err(|error| {
        Error::new(error.kind(), format!("{}: {error}", request.path.display()))
    })?;
    if !metadata.is_dir() {
        return Err(Error::new(
            ErrorKind::NotADirectory,
            format!(
                "{}: the search path is not a directory",
                request.path.display()
            ),
        ));
    }
    if backend != Backend::Rust && !(backend.supported() && command_exists(backend.name())) {
        return Ok(None);
    }
    let search = Search::new(request, pattern);
    search
        .run(backend, request, readable, cancellation, progress)
        .await
}

/// A parsed pattern. See the module documentation for the rule.
struct Pattern {
    literal: String,
    glob: globset::GlobMatcher,
    whole_path: bool,
    directories_only: bool,
    /// The parts between slashes, unless a slash inside `{…}` or `[…]` makes them ambiguous.
    parts: Option<Vec<PatternPart>>,
}

/// One path component of a pattern with slashes.
enum PatternPart {
    /// `**`, which stands for any number of components.
    AnyDepth,
    Name {
        literal: String,
        glob: globset::GlobMatcher,
    },
}

impl PatternPart {
    /// Parse a part, or return `None` when it is not a complete glob by itself.
    fn new(part: &str) -> Option<Self> {
        if part == "**" {
            return Some(Self::AnyDepth);
        }
        if part.matches('{').count() != part.matches('}').count() {
            return None;
        }
        Some(Self::Name {
            literal: part.to_owned(),
            glob: glob(part).ok()?,
        })
    }
}

fn glob(pattern: &str) -> Result<globset::GlobMatcher, globset::Error> {
    globset::GlobBuilder::new(pattern)
        .literal_separator(true)
        .empty_alternates(true)
        .build()
        .map(|glob| glob.compile_matcher())
}

impl Pattern {
    fn new(pattern: &str, root: &Path) -> Result<Self, Error> {
        let invalid = |reason: &str| {
            Error::new(
                ErrorKind::InvalidInput,
                format!("invalid find pattern {pattern:?}: {reason}"),
            )
        };
        let slashes = |text: &str| {
            if cfg!(windows) {
                text.replace('\\', "/")
            } else {
                text.to_owned()
            }
        };
        let mut relative = slashes(pattern);
        if Path::new(pattern).is_absolute() {
            // The root is removed as text, so special characters in it stay literal.
            let root = slashes(&root.to_string_lossy());
            relative = relative
                .strip_prefix(root.trim_end_matches('/'))
                .filter(|rest| rest.starts_with('/'))
                .ok_or_else(|| invalid("it is absolute and not below the search path"))?
                .to_owned();
        }
        let parts = relative
            .split('/')
            .filter(|part| !part.is_empty() && *part != ".")
            .collect::<Vec<_>>();
        if parts.is_empty() {
            return Err(invalid("it names no entry"));
        }
        if parts.contains(&"..") {
            return Err(invalid(
                "`..` leaves the search path; change the path instead",
            ));
        }
        let literal = parts.join("/");
        let glob = glob(&literal).map_err(|error| invalid(&error.kind().to_string()))?;
        let parts = parts.into_iter().map(PatternPart::new).collect();
        Ok(Self {
            literal,
            glob,
            // A trailing slash alone does not anchor a pattern to the root.
            whole_path: relative.trim_end_matches('/').contains('/'),
            directories_only: relative.ends_with('/'),
            parts,
        })
    }

    fn matches(&self, relative: &Path, is_directory: bool) -> bool {
        if self.directories_only && !is_directory {
            return false;
        }
        let candidate = if self.whole_path {
            relative
        } else {
            relative.file_name().map_or(relative, Path::new)
        };
        self.glob.is_match(candidate) || candidate == Path::new(&self.literal)
    }

    /// Whether an entry below this directory can match.
    fn may_match_below(&self, directory: &Path) -> bool {
        let (true, Some(parts)) = (self.whole_path, &self.parts) else {
            return true;
        };
        let mut parts = parts.iter();
        for component in directory.components() {
            match parts.next() {
                None => return false,
                Some(PatternPart::AnyDepth) => return true,
                Some(PatternPart::Name { literal, glob }) => {
                    let name = Path::new(component.as_os_str());
                    if !glob.is_match(name) && name != Path::new(literal) {
                        return false;
                    }
                }
            }
        }
        parts.next().is_some()
    }
}

/// The state of one search, shared by all backends.
struct Search {
    root: PathBuf,
    pattern: Pattern,
    limit: usize,
    /// The ignore rules, or `None` to search ignored entries too.
    ignore: Option<ignore::IncrementalIgnore>,
    /// Matches the host was not asked about yet; all of one level.
    found: Vec<PathBuf>,
    /// Matches that the call may not read.
    denied: usize,
    /// Kept matches by depth, then path, so every backend drops the same ones.
    kept: BTreeSet<(usize, PathBuf)>,
    matched: usize,
    visited: usize,
    linked_directories: usize,
    /// Ignored entries that match or may contain a match.
    ignored: usize,
    /// The first of them by depth, then path.
    named_ignored: BTreeSet<(usize, PathBuf)>,
    /// `.git` directories that may contain a match.
    git_directories: usize,
    /// Directories found on this level, to be listed on the next one.
    next: Vec<PathBuf>,
}

impl Search {
    fn new(request: &FindRequest, pattern: Pattern) -> Self {
        // A relative root may start with a minus, which `find` would take for an option.
        let root = if request.path.is_absolute() {
            request.path.clone()
        } else {
            Path::new(".").join(&request.path)
        };
        let ignore = if request.include_ignored {
            None
        } else {
            ignore::WalkBuilder::new(&root)
                .hidden(false)
                .build_matchers()
                .pop()
        };
        Self {
            root,
            pattern,
            limit: request.max_results.unwrap_or(DEFAULT_FIND_MAX_RESULTS),
            ignore,
            found: Vec::new(),
            denied: 0,
            kept: BTreeSet::new(),
            matched: 0,
            visited: 0,
            linked_directories: 0,
            ignored: 0,
            named_ignored: BTreeSet::new(),
            git_directories: 0,
            next: Vec::new(),
        }
    }

    /// Search level by level. Returns `None` when the backend turns out not to be usable.
    async fn run(
        mut self,
        backend: Backend,
        request: &FindRequest,
        readable: &impl Readable,
        cancellation: &ServiceCancellation,
        mut progress: Option<&mut ProgressReporter>,
    ) -> Result<Option<FindResponse>, Error> {
        let mut budget = SearchBudget::new(request.timeout_ms, cancellation.clone());
        let mut failures = Failures::default();
        let mut level = vec![PathBuf::new()];
        let mut searched_levels = 0_usize;
        'levels: while !level.is_empty() {
            let mut rest = level.as_slice();
            while !rest.is_empty() {
                if !budget.check() {
                    break 'levels;
                }
                if backend == Backend::Rust {
                    self.read_directories(rest, &mut budget, &mut failures);
                    rest = &[];
                } else {
                    let (batch, later) = rest.split_at(self.batch_len(rest));
                    match self.list_with_program(backend, batch, &mut budget, &mut failures)? {
                        Some(search) => self = search,
                        None => return Ok(None),
                    }
                    rest = later;
                }
                match self.admit(readable).await {
                    Err(error) if error.kind() == ErrorKind::Interrupted => budget.timed_out = true,
                    admitted => admitted?,
                }
                if let Some(progress) = progress.as_deref_mut() {
                    progress.maybe_visited("find", self.visited).await;
                }
                if budget.timed_out {
                    break 'levels;
                }
            }
            searched_levels += 1;
            // Deeper matches are farther away than all of these, so none of them would be kept.
            if self.matched > self.limit {
                break;
            }
            level = std::mem::take(&mut self.next);
        }
        if let Some(progress) = progress {
            progress
                .emit(format!(
                    "find: visited {} entries; matched {}",
                    self.visited, self.matched
                ))
                .await;
        }
        let interruption = budget.interruption("find").map(|reason| {
            format!("{reason}. Levels below the search path that were searched completely: {searched_levels}")
        });
        self.leave_out_denied_names(&mut failures, readable).await;
        Ok(Some(self.finish(backend, request, interruption, &failures)))
    }

    /// Keep the matches found that the call may read, and count the others.
    async fn admit(&mut self, readable: &impl Readable) -> Result<(), Error> {
        let mut found = std::mem::take(&mut self.found);
        found.sort_unstable();
        let matched = self.matched;
        for batch in found.chunks(ADMISSION_BATCH) {
            // All that follow are as far away and later by path, so none would be kept.
            if self.matched - matched > self.limit {
                break;
            }
            let paths = batch
                .iter()
                .map(|path| self.root.join(path))
                .collect::<Vec<_>>();
            for (relative, readable) in batch.iter().zip(readable.readable(&paths).await?) {
                if readable {
                    self.matched = self.matched.saturating_add(1);
                    let depth = relative.components().count();
                    insert_bounded(&mut self.kept, (depth, relative.clone()), self.limit);
                } else {
                    self.denied = self.denied.saturating_add(1);
                }
            }
        }
        Ok(())
    }

    /// Forget the names of ignored entries and unreadable places that the call may not read.
    async fn leave_out_denied_names(&mut self, failures: &mut Failures, readable: &impl Readable) {
        let paths = failures
            .named
            .iter()
            .map(|(path, _)| path.clone())
            .chain(
                self.named_ignored
                    .iter()
                    .map(|(_, path)| self.root.join(path)),
            )
            .collect::<Vec<_>>();
        if paths.is_empty() {
            return;
        }
        // Without an answer, no name is shown.
        let mut answers = readable
            .readable(&paths)
            .await
            .unwrap_or_default()
            .into_iter();
        failures.named.retain(|_| answers.next() == Some(true));
        self.named_ignored.retain(|_| answers.next() == Some(true));
    }

    /// How many of the directories to pass to a program at once; at least one.
    fn batch_len(&self, directories: &[PathBuf]) -> usize {
        let root = self.root.as_os_str().len();
        let mut bytes = 0_usize;
        directories
            .iter()
            .take_while(|directory| {
                let fits = bytes < MAX_BATCH_BYTES;
                bytes += root + directory.as_os_str().len() + 2;
                fits
            })
            .count()
    }

    /// Visit an entry by its path relative to the root.
    fn visit(&mut self, relative: PathBuf, file_type: Option<std::fs::FileType>) {
        self.visited = self.visited.saturating_add(1);
        let directory = file_type.is_some_and(|kind| kind.is_dir());
        let linked_directory =
            file_type.is_some_and(|kind| kind.is_symlink()) && self.root.join(&relative).is_dir();
        let matches = self
            .pattern
            .matches(&relative, directory || linked_directory);
        let relevant_below =
            (directory || linked_directory) && self.pattern.may_match_below(&relative);
        if !matches && !relevant_below {
            return;
        }
        let depth = relative.components().count();
        if let Some(ignore) = &mut self.ignore
            && ignore.matched(&relative, directory).is_ignore()
        {
            self.ignored = self.ignored.saturating_add(1);
            insert_bounded(
                &mut self.named_ignored,
                (depth, relative),
                MAX_NAMED_IGNORED,
            );
            return;
        }
        if relevant_below {
            if linked_directory {
                self.linked_directories = self.linked_directories.saturating_add(1);
            } else if self.ignore.is_some() && relative.file_name() == Some(OsStr::new(".git")) {
                self.git_directories = self.git_directories.saturating_add(1);
            } else {
                self.next.push(relative.clone());
            }
        }
        if matches {
            self.found.push(relative);
        }
    }

    fn read_directories(
        &mut self,
        directories: &[PathBuf],
        budget: &mut SearchBudget,
        failures: &mut Failures,
    ) {
        for directory in directories {
            let absolute = self.root.join(directory);
            let entries = match std::fs::read_dir(&absolute) {
                Ok(entries) => entries,
                Err(error) => {
                    failures.record(absolute, &error);
                    continue;
                }
            };
            for entry in entries {
                if !budget.check() {
                    return;
                }
                match entry {
                    Ok(entry) => {
                        self.visit(directory.join(entry.file_name()), entry.file_type().ok());
                    }
                    Err(error) => {
                        failures.record(absolute.clone(), &error);
                    }
                }
            }
        }
    }

    /// Record why a program reported errors for some of `directories`. Its own words may name what
    /// the call may not read, so they are not quoted.
    fn record_failures(&self, directories: &[PathBuf], reported: usize, failures: &mut Failures) {
        let before = failures.count;
        for directory in directories {
            let directory = self.root.join(directory);
            if let Err(error) = std::fs::read_dir(&directory) {
                failures.record(directory, &error);
            }
        }
        failures.count = failures.count.max(before.saturating_add(reported));
    }

    /// List directories with a program. Returns `None` when it does not work as expected.
    fn list_with_program(
        self,
        backend: Backend,
        directories: &[PathBuf],
        budget: &mut SearchBudget,
        failures: &mut Failures,
    ) -> Result<Option<Self>, Error> {
        let paths = directories
            .iter()
            .map(|directory| self.root.join(directory));
        let mut command = Command::new(backend.name());
        configure_command_for_timeout(&mut command);
        if backend == Backend::Fd {
            command
                .args(["--color", "never", "--hidden", "--no-ignore"])
                .args(["--show-errors", "--max-depth", "1", "--print0", "--", ""])
                .args(paths);
        } else {
            // `-H` enters the search root itself when it is a symlink, as the others do.
            command
                .arg("-H")
                .args(paths)
                .args(["-mindepth", "1", "-maxdepth", "1", "-print0"]);
        }
        let remaining = budget.timeout.saturating_sub(budget.started.elapsed());
        let output = run_external_command_with(
            command,
            Some(u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX)),
            &budget.cancellation,
            move |stdout| self.read_entries(stdout),
            count_lines,
        )?;
        let reported = output.stderr;
        let search = output.stdout;
        if output.timed_out || output.cancelled {
            budget.timed_out = true;
            failures.count = failures.count.saturating_add(reported);
            return Ok(Some(search));
        }
        match output.exit_code {
            Some(0) if reported == 0 => {}
            Some(0 | 1) => search.record_failures(directories, reported.max(1), failures),
            // The program did not understand the call or was killed.
            _ => return Ok(None),
        }
        Ok(Some(search))
    }

    /// Visit the null-terminated paths that a program prints.
    fn read_entries(mut self, output: impl Read) -> Result<Self, Error> {
        let mut reader = BufReader::new(output);
        let mut record = Vec::new();
        // An unterminated record is a path cut off when the program was stopped.
        while reader.read_until(0, &mut record)? > 0 && record.pop() == Some(0) {
            if let Some(relative) = relative_entry(&record, &self.root) {
                let file_type = std::fs::symlink_metadata(self.root.join(&relative))
                    .ok()
                    .map(|metadata| metadata.file_type());
                self.visit(relative, file_type);
            }
            record.clear();
        }
        Ok(self)
    }

    /// Build the response. `interruption` says why the search ended early, if it did.
    fn finish(
        self,
        backend: Backend,
        request: &FindRequest,
        interruption: Option<String>,
        failures: &Failures,
    ) -> FindResponse {
        let timed_out = interruption.is_some();
        let dropped = self.matched > self.kept.len();
        let mut notes = Vec::from_iter(interruption);
        if dropped {
            notes.push(format!(
                "more than {} paths match, and only those closest to the search path are listed; results are partial. Use a narrower pattern or path, or raise max_results",
                self.kept.len()
            ));
        }
        notes.extend(failures.message());
        notes.extend(denied_message(self.denied));
        notes.extend(self.ignored_message());
        if self.linked_directories > 0 {
            notes.push(format!(
                "symlinked directories that were not entered: {}. Search one by passing it as path",
                self.linked_directories
            ));
        }
        let mut paths = self
            .kept
            .into_iter()
            .map(|(_, relative)| request.path.join(relative).display().to_string())
            .collect::<Vec<_>>();
        paths.sort();
        FindResponse {
            paths,
            backend: backend.name().to_owned(),
            timed_out,
            partial: timed_out || dropped || failures.count > 0 || self.denied > 0,
            visited_entries: self.visited,
            skipped: skipped(self.denied),
            message: (!notes.is_empty()).then(|| notes.join("\n")),
        }
    }

    /// What the ignore rules left out that may be a missing result.
    fn ignored_message(&self) -> Option<String> {
        let mut left_out = Vec::new();
        if self.ignored > 0 {
            let mut names = self
                .named_ignored
                .iter()
                .map(|(_, path)| path.display().to_string())
                .collect::<Vec<_>>();
            let names = if names.is_empty() {
                String::new()
            } else {
                if self.ignored > names.len() {
                    names.push("…".to_owned());
                }
                format!(" ({})", names.join(", "))
            };
            left_out.push(format!("{} ignored{names}", self.ignored));
        }
        if self.git_directories > 0 {
            left_out.push("the contents of .git".to_owned());
        }
        (!left_out.is_empty()).then(|| {
            format!(
                "left out, may hold matches: {}. Pass include_ignored to search them",
                left_out.join(" and ")
            )
        })
    }
}

fn insert_bounded(set: &mut BTreeSet<(usize, PathBuf)>, entry: (usize, PathBuf), limit: usize) {
    set.insert(entry);
    if set.len() > limit {
        set.pop_last();
    }
}

/// Places that could not be searched.
#[derive(Default)]
struct Failures {
    count: usize,
    /// The first of them, and why.
    named: Vec<(PathBuf, String)>,
}

impl Failures {
    fn record(&mut self, path: PathBuf, error: &Error) {
        self.count = self.count.saturating_add(1);
        if self.named.len() < MAX_QUOTED_FAILURES {
            self.named.push((path, error.to_string()));
        }
    }

    fn message(&self) -> Option<String> {
        (self.count > 0).then(|| {
            let mut quoted = self
                .named
                .iter()
                .map(|(path, error)| {
                    let failure = format!("{}: {error}", path.display());
                    failure.chars().take(MAX_QUOTED_FAILURE_CHARS).collect()
                })
                .collect::<Vec<String>>();
            match self.count - quoted.len() {
                0 => {}
                more if quoted.is_empty() => quoted.push(more.to_string()),
                more => quoted.push(format!("and {more} more")),
            }
            format!(
                "some places could not be searched; results are partial: {}",
                quoted.join("; ")
            )
        })
    }
}

/// Count the lines a program prints as errors, reading to the end so that a long report cannot
/// block or stop the program.
fn count_lines(reader: impl Read) -> Result<usize, Error> {
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    let mut count = 0_usize;
    while reader.read_until(b'\n', &mut line)? > 0 {
        if !line.trim_ascii().is_empty() {
            count = count.saturating_add(1);
        }
        line.clear();
    }
    Ok(count)
}

/// The path of a printed entry relative to the root, or `None` for the root itself.
fn relative_entry(record: &[u8], root: &Path) -> Option<PathBuf> {
    #[cfg(unix)]
    let path = <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(record);
    #[cfg(not(unix))]
    let text = String::from_utf8_lossy(record);
    #[cfg(not(unix))]
    let path = text.as_ref();
    let path = Path::new(path);
    // Collecting components also removes the slash that `fd` prints after directories.
    let relative = path
        .strip_prefix(root)
        .unwrap_or(path)
        .components()
        .filter(|part| !matches!(part, Component::CurDir))
        .collect::<PathBuf>();
    (!relative.as_os_str().is_empty()).then_some(relative)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{Answers, settled};

    struct Root(PathBuf);

    impl Root {
        fn new(name: &str, backend: Backend) -> Self {
            Self(crate::tests::temp_dir(&format!(
                "find-{name}-{}",
                backend.name()
            )))
        }

        fn file(&self, path: &str) {
            let path = self.0.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x").unwrap();
        }

        fn request(&self, pattern: &str) -> FindRequest {
            FindRequest {
                path: self.0.clone(),
                pattern: pattern.to_owned(),
                max_results: None,
                timeout_ms: None,
                include_ignored: false,
            }
        }

        fn relative(&self, response: &FindResponse) -> Vec<String> {
            response
                .paths
                .iter()
                .map(|path| {
                    let path = Path::new(path).strip_prefix(&self.0).unwrap();
                    path.to_string_lossy()
                        .replace(std::path::MAIN_SEPARATOR, "/")
                })
                .collect()
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Run one backend. A missing program fails the test instead of skipping it.
    fn run(backend: Backend, request: &FindRequest) -> Result<FindResponse, Error> {
        run_readable(backend, request, |paths| Ok(vec![true; paths.len()]))
    }

    fn run_readable(
        backend: Backend,
        request: &FindRequest,
        readable: impl Fn(&[PathBuf]) -> Result<Vec<bool>, Error> + Sync,
    ) -> Result<FindResponse, Error> {
        let cancellation = ServiceCancellation::default();
        let readable = Answers(readable);
        settled(find_paths_with(
            backend,
            request,
            &readable,
            &cancellation,
            None,
        ))
        .map(|response| {
            let response = response.unwrap_or_else(|| {
                panic!(
                    "`{0}` is not usable, so this backend is untested; install `{0}`",
                    backend.name()
                )
            });
            assert_eq!(response.backend, backend.name());
            response
        })
    }

    /// Every behavior that all backends share.
    fn check_backend(backend: Backend) {
        patterns(backend);
        ignored_entries(backend);
        rejected_requests(backend);
        limits(backend);
        denied_paths(backend);
        #[cfg(unix)]
        links_and_unusual_names(backend);
        #[cfg(unix)]
        unreadable_directory(backend);
    }

    fn patterns(backend: Backend) {
        let root = Root::new("patterns", backend);
        for path in [
            ".gitignore",
            ".github/ci.yml",
            ".hidden/visible.rs",
            "README.md",
            "app/[id]/page.tsx",
            "nested/src/deep.rs",
            "src/a/b.rs",
            "src/lib.rs",
            "src/main.rs",
        ] {
            root.file(path);
        }
        let absolute = format!("{}/src/*.rs", root.0.display());
        let cases: &[(&str, &[&str])] = &[
            ("lib.rs", &["src/lib.rs"]),
            ("src/*.rs", &["src/lib.rs", "src/main.rs"]),
            ("./src/*.rs", &["src/lib.rs", "src/main.rs"]),
            (&absolute, &["src/lib.rs", "src/main.rs"]),
            ("src/**/*.rs", &["src/a/b.rs", "src/lib.rs", "src/main.rs"]),
            (
                "**/src/*.rs",
                &["nested/src/deep.rs", "src/lib.rs", "src/main.rs"],
            ),
            ("*src*lib.rs", &[]),
            ("{lib,main}.rs", &["src/lib.rs", "src/main.rs"]),
            ("ma?n.[r]s", &["src/main.rs"]),
            (".gitignore", &[".gitignore"]),
            ("*ignore", &[".gitignore"]),
            ("*.yml", &[".github/ci.yml"]),
            ("visible.rs", &[".hidden/visible.rs"]),
            (
                "{app/[[]id],src}/*.{rs,tsx}",
                &["app/[id]/page.tsx", "src/lib.rs", "src/main.rs"],
            ),
            (
                "src/**",
                &["src/a", "src/a/b.rs", "src/lib.rs", "src/main.rs"],
            ),
            ("readme.md", &[]),
            ("src", &["nested/src", "src"]),
            ("src/", &["nested/src", "src"]),
            ("lib.rs/", &[]),
            ("app/[id]/page.tsx", &["app/[id]/page.tsx"]),
            ("missing", &[]),
        ];
        for (pattern, expected) in cases {
            let response = run(backend, &root.request(pattern)).unwrap();
            assert_eq!(root.relative(&response), *expected, "pattern {pattern}");
            assert!(!response.partial, "pattern {pattern}");
            assert_eq!(response.message, None, "pattern {pattern}");
            if !pattern.contains('/') {
                assert_eq!(response.visited_entries, 17, "pattern {pattern}");
            }
        }
        // Only the search path and `src` can hold a match.
        let anchored = run(backend, &root.request("src/*.rs")).unwrap();
        assert_eq!(anchored.visited_entries, 7 + 3);
    }

    fn ignored_entries(backend: Backend) {
        let root = Root::new("ignored", backend);
        for path in [
            ".env",
            ".git/config",
            "dist/config",
            "nested/.gitignore",
            "nested/local.txt",
            "src/config",
            "src/debug.log",
            "target/debug/config",
        ] {
            root.file(path);
        }
        std::fs::write(root.0.join(".gitignore"), "/target/\n*.log\n.env\n").unwrap();
        std::fs::write(root.0.join(".ignore"), "dist\n").unwrap();
        std::fs::write(root.0.join("nested/.gitignore"), "local.txt\n").unwrap();
        let ignored = "Pass include_ignored to search them";
        for (pattern, found, left_out, all) in [
            (
                "config",
                &["src/config"][..],
                "2 ignored (dist, target) and the contents of .git",
                &[
                    ".git/config",
                    "dist/config",
                    "src/config",
                    "target/debug/config",
                ][..],
            ),
            (
                "*.log",
                &[],
                "3 ignored (dist, target, src/debug.log)",
                &["src/debug.log"],
            ),
            (".env", &[], "3 ignored (.env, dist, target)", &[".env"]),
            (
                "nested/*.txt",
                &[],
                "1 ignored (nested/local.txt)",
                &["nested/local.txt"],
            ),
            (
                ".git/config",
                &[],
                "matches: the contents of .git",
                &[".git/config"],
            ),
            ("target/", &[], "2 ignored (dist, target)", &["target"]),
        ] {
            let mut request = root.request(pattern);
            let response = run(backend, &request).unwrap();
            assert_eq!(root.relative(&response), found, "pattern {pattern}");
            assert!(!response.partial, "pattern {pattern}");
            let message = response.message.unwrap();
            assert!(message.contains(left_out), "pattern {pattern}: {message}");
            assert!(message.contains(ignored), "pattern {pattern}: {message}");
            request.include_ignored = true;
            let response = run(backend, &request).unwrap();
            assert_eq!(root.relative(&response), all, "pattern {pattern}");
            assert_eq!(response.message, None, "pattern {pattern}");
        }
        // Where nothing left out can match, the result does not mention it.
        let response = run(backend, &root.request("src/*")).unwrap();
        assert_eq!(root.relative(&response), ["src/config"]);
        assert!(!response.message.unwrap().contains(".git"));
        let response = run(backend, &root.request("src/con*")).unwrap();
        assert_eq!(response.message, None);
        // An ignored directory is searched when it is the search path.
        for path in [".git", "target/debug", "dist"] {
            let mut request = root.request("config");
            request.path.push(path);
            let response = run(backend, &request).unwrap();
            assert_eq!(root.relative(&response), [format!("{path}/config")]);
        }
    }

    fn rejected_requests(backend: Backend) {
        let root = Root::new("rejected", backend);
        root.file("file");
        let elsewhere = if cfg!(windows) {
            "C:/elsewhere/*.rs"
        } else {
            "/elsewhere/*.rs"
        };
        for pattern in ["", "/", "./", "../x", "a/../b", "[a", elsewhere] {
            let error = run(backend, &root.request(pattern)).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidInput, "pattern {pattern}");
        }
        for (path, kind) in [
            ("missing", ErrorKind::NotFound),
            ("file", ErrorKind::NotADirectory),
        ] {
            let mut request = root.request("*");
            request.path.push(path);
            assert_eq!(run(backend, &request).unwrap_err().kind(), kind);
        }
    }

    fn limits(backend: Backend) {
        let root = Root::new("limits", backend);
        for path in ["a/deep/1.txt", "b/2.txt", "z.txt"] {
            root.file(path);
        }
        let mut request = root.request("*.txt");
        request.max_results = Some(3);
        let exact = run(backend, &request).unwrap();
        assert_eq!(exact.paths.len(), 3);
        assert!(!exact.partial);
        request.max_results = Some(2);
        let limited = run(backend, &request).unwrap();
        assert_eq!(root.relative(&limited), ["b/2.txt", "z.txt"]);
        assert!(limited.partial);
        assert!(limited.message.unwrap().contains("more than 2 paths match"));
        // Nothing below the level that exceeded the limit is read.
        root.file("y.txt");
        request.max_results = Some(1);
        let shallow = run(backend, &request).unwrap();
        assert_eq!(root.relative(&shallow), ["y.txt"]);
        assert_eq!(shallow.visited_entries, 4);

        request.timeout_ms = Some(0);
        let timed_out = run(backend, &request).unwrap();
        assert!(timed_out.partial && timed_out.timed_out);
        let message = timed_out.message.unwrap();
        assert!(message.contains("searched completely: 0"), "{message}");

        let cancellation = ServiceCancellation::default();
        cancellation.cancel();
        let cancelled = settled(find_paths_with(
            backend,
            &request,
            &Answers(|paths: &[PathBuf]| Ok(vec![true; paths.len()])),
            &cancellation,
            None,
        ))
        .unwrap()
        .unwrap();
        assert!(cancelled.partial);
        assert!(cancelled.message.unwrap().contains("cancelled"));
    }

    fn denied_paths(backend: Backend) {
        let root = Root::new("denied", backend);
        for path in [
            "a.txt",
            "b.txt",
            "secret/a.txt",
            "secret/public.txt",
            "z/secret/deep.txt",
            "z/z.txt",
        ] {
            root.file(path);
        }
        std::fs::write(root.0.join(".ignore"), "ignored.txt\n").unwrap();
        root.file("secret/ignored.txt");
        let readable = |paths: &[PathBuf]| {
            assert!(paths.iter().all(|path| path.starts_with(&root.0)));
            Ok(paths
                .iter()
                .map(|path| {
                    path.ends_with("public.txt") || !path.iter().any(|name| name == "secret")
                })
                .collect())
        };
        let mut request = root.request("*.txt");
        let response = run_readable(backend, &request, readable).unwrap();
        assert_eq!(
            root.relative(&response),
            ["a.txt", "b.txt", "secret/public.txt", "z/z.txt"]
        );
        assert_eq!(response.skipped, skipped(2));
        assert!(response.partial);
        let message = response.message.unwrap();
        assert!(message.contains("left out: 2 that"), "{message}");
        assert!(message.contains("1 ignored."), "{message}");
        for name in ["deep", "secret", "ignored.txt"] {
            assert!(!message.contains(name), "{message}");
        }
        // What is left out takes no place of the limit.
        request.max_results = Some(4);
        let response = run_readable(backend, &request, readable).unwrap();
        assert_eq!(response.paths.len(), 4);
        assert!(!response.message.unwrap().contains("more than"));
        let response = run(backend, &root.request("a.txt")).unwrap();
        assert_eq!(root.relative(&response), ["a.txt", "secret/a.txt"]);
        assert_eq!(response.skipped, skipped(0));
        assert!(!response.partial);
    }

    #[cfg(unix)]
    fn links_and_unusual_names(backend: Backend) {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::symlink;
        let root = Root::new("links", backend);
        root.file("real/inner.txt");
        root.file("line\nbreak.txt");
        symlink("missing", root.0.join("dangling.txt")).unwrap();
        symlink("real", root.0.join("link")).unwrap();
        symlink("..", root.0.join("real/cycle")).unwrap();
        let mut entries = 6;
        // Darwin does not accept such a name.
        if cfg!(target_os = "linux") {
            std::fs::write(root.0.join(std::ffi::OsStr::from_bytes(b"\xff")), "x").unwrap();
            entries += 1;
        }
        let response = run(backend, &root.request("*.txt")).unwrap();
        assert_eq!(
            root.relative(&response),
            ["dangling.txt", "line\nbreak.txt", "real/inner.txt"]
        );
        assert!(!response.partial);
        assert!(response.message.unwrap().contains("not entered: 2"));
        assert_eq!(response.visited_entries, entries);
        let all = run(backend, &root.request("*")).unwrap();
        assert_eq!(all.paths.len(), entries);

        let mut through_link = root.request("inner.txt");
        through_link.path.push("link");
        let response = run(backend, &through_link).unwrap();
        assert_eq!(root.relative(&response), ["link/inner.txt"]);
    }

    #[cfg(unix)]
    fn unreadable_directory(backend: Backend) {
        use std::os::unix::fs::PermissionsExt as _;
        let root = Root::new("unreadable", backend);
        root.file("open.txt");
        root.file("closed/secret.txt");
        let closed = root.0.join("closed");
        let set_mode = |mode| {
            std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        set_mode(0o000);
        let readable_anyway = std::fs::read_dir(&closed).is_ok();
        let response = run(backend, &root.request("*.txt"));
        let hidden = run_readable(backend, &root.request("*.txt"), |paths| {
            Ok(paths.iter().map(|path| *path != closed).collect())
        });
        set_mode(0o755);
        assert!(
            !readable_anyway,
            "this test needs a user that file permissions apply to, not root"
        );
        let response = response.unwrap();
        assert_eq!(root.relative(&response), ["open.txt"]);
        assert!(response.partial);
        let message = response.message.unwrap();
        assert!(message.contains("could not be searched"), "{message}");
        assert!(message.contains("closed"), "{message}");
        let message = hidden.unwrap().message.unwrap();
        assert!(message.contains("could not be searched"), "{message}");
        assert!(!message.contains("closed"), "{message}");
    }

    #[test]
    fn fd_backend_follows_the_rule() {
        check_backend(Backend::Fd);
    }

    #[cfg(unix)]
    #[test]
    fn find_backend_follows_the_rule() {
        check_backend(Backend::Find);
    }

    #[test]
    fn rust_backend_follows_the_rule() {
        check_backend(Backend::Rust);
    }
}
