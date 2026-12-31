//! Which files a search reads, in order, and what it leaves out.

use super::{GrepRequest, Position, Readable, Stop};
use ignore::overrides::{Override, OverrideBuilder};
use ignore::types::{Types, TypesBuilder};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::{Error, ErrorKind};
use std::path::{Path, PathBuf};

/// Larger files are skipped, unless the search path names them.
pub(super) const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Skipped entries named for every reason; the rest are only counted.
const MAX_NAMED: usize = 3;
const MAX_NAME_CHARS: usize = 160;

/// A file to search.
#[derive(Debug)]
pub(super) struct File {
    /// Relative to the search path, or the name of the search path if that is a file.
    pub(super) path: PathBuf,
    pub(super) is_search_path: bool,
    /// The last line reported by an earlier call; 0 for none.
    pub(super) after_line: u64,
}

impl File {
    pub(super) const fn too_large(&self, len: u64) -> bool {
        len > MAX_FILE_BYTES && !self.is_search_path
    }
}

pub(super) struct Batch {
    pub(super) files: Vec<File>,
    /// Whether no file is left.
    pub(super) last: bool,
}

/// The files below a search path, by path.
pub(super) struct Files {
    directory: PathBuf,
    filter: Filter,
    start: Option<Position>,
    /// The search path, while it is a file not yet returned.
    single: Option<File>,
    /// Whether the search path is a file.
    named_itself: bool,
    /// The entries left in the current directory and each of its parents, last one first.
    levels: Vec<Vec<Entry>>,
    /// The current directory, relative to the search path.
    current: PathBuf,
    pub(super) visited: usize,
    /// The last entry looked at, relative to the search path.
    pub(super) last_visited: Option<PathBuf>,
    pub(super) skipped: Skipped,
}

struct Entry {
    name: OsString,
    kind: Option<std::fs::FileType>,
}

impl Files {
    pub(super) fn new(request: &GrepRequest, start: Option<&Position>) -> Result<Self, Error> {
        let root = &request.path;
        let with_path =
            |error: &Error| Error::new(error.kind(), format!("{}: {error}", root.display()));
        let metadata = std::fs::metadata(root).map_err(|error| with_path(&error))?;
        let mut files = Self {
            directory: root.clone(),
            filter: Filter::new(request)?,
            start: start.cloned(),
            single: None,
            named_itself: false,
            levels: Vec::new(),
            current: PathBuf::new(),
            visited: 0,
            last_visited: None,
            skipped: Skipped::default(),
        };
        if metadata.is_dir() {
            let entries = read_directory(root, &mut |error| {
                files.skipped.unreadable.add_error(Path::new(""), error);
            })
            .map_err(|error| with_path(&error))?;
            files.levels.push(entries);
        } else if let (true, Some(name)) = (metadata.is_file(), root.file_name()) {
            files.directory = match root.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent.to_owned(),
                _ => PathBuf::from("."),
            };
            files.named_itself = true;
            files.single = Some(File {
                path: PathBuf::from(name),
                is_search_path: true,
                after_line: 0,
            });
        } else {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "{}: the search path is neither a file nor a directory",
                    root.display()
                ),
            ));
        }
        Ok(files)
    }

    /// The directory that the paths of the files are relative to.
    pub(super) fn directory(&self) -> &Path {
        &self.directory
    }

    /// The next files, until there are `max_files`, or the time to stop.
    pub(super) fn next_batch(&mut self, max_files: usize, stop: &Stop) -> Batch {
        let mut files = Vec::new();
        while files.len() < max_files {
            let Some(file) = self.next(stop) else {
                break;
            };
            files.push(file);
        }
        Batch {
            files,
            last: self.levels.is_empty(),
        }
    }

    /// Remove the files that the permission rules do not let the call read, and count them.
    /// Nothing is asked about a search path that is a file.
    pub(super) async fn leave_out_denied(
        &mut self,
        files: &mut Vec<File>,
        readable: &impl Readable,
    ) -> Result<(), Error> {
        if files.is_empty() || files[0].is_search_path {
            return Ok(());
        }
        let paths = files
            .iter()
            .map(|file| self.directory.join(&file.path))
            .collect::<Vec<_>>();
        let mut answers = readable.readable(&paths).await?.into_iter();
        let found = files.len();
        files.retain(|_| answers.next() == Some(true));
        self.skipped.denied += found - files.len();
        Ok(())
    }

    /// Forget the names of skipped entries that the rules do not let the call read. Returns
    /// `path` unless it is one of those.
    pub(super) async fn leave_out_denied_names(
        &mut self,
        path: Option<PathBuf>,
        readable: &impl Readable,
    ) -> Option<PathBuf> {
        if self.named_itself {
            return path;
        }
        let mut names = self.skipped.names();
        let paths = names
            .iter()
            .map(|(path, _)| path.as_path())
            .chain(path.as_deref())
            .map(|path| self.directory.join(path))
            .collect::<Vec<_>>();
        if paths.is_empty() {
            return None;
        }
        // Without an answer, no name is shown.
        let mut answers = readable
            .readable(&paths)
            .await
            .unwrap_or_default()
            .into_iter();
        for (_, name) in &mut names {
            if answers.next() != Some(true) {
                *name = None;
            }
        }
        path.filter(|_| answers.next() == Some(true))
    }

    fn next(&mut self, stop: &Stop) -> Option<File> {
        if let Some(mut file) = self.single.take() {
            self.visited += 1;
            file.after_line = self.after_line(&file.path)?;
            return Some(file);
        }
        while !stop.reached() {
            let Some(entry) = self.levels.last_mut()?.pop() else {
                self.levels.pop();
                self.current.pop();
                continue;
            };
            let path = self.current.join(&entry.name);
            self.last_visited = Some(path.clone());
            if let Some(file) = self.visit(path, &entry) {
                return Some(file);
            }
        }
        None
    }

    /// Enter a directory, or return a file that is to be searched.
    fn visit(&mut self, path: PathBuf, entry: &Entry) -> Option<File> {
        let kind = entry.kind;
        let is_directory = kind.is_some_and(|kind| kind.is_dir());
        let after_line = if is_directory {
            let done = self
                .start
                .as_ref()
                .is_some_and(|start| path < start.path && !start.path.starts_with(&path));
            if done {
                return None;
            }
            0
        } else {
            self.after_line(&path)?
        };
        self.visited += 1;
        // A link to a directory is one for the globs too, which else hide that it was left out.
        let is_link = kind.is_some_and(|kind| kind.is_symlink());
        let like_directory = is_directory || (is_link && self.directory.join(&path).is_dir());
        let choice = self.filter.choose(&path, &entry.name, like_directory);
        let Some(kind) = kind else {
            if choice == Choice::Search {
                self.skipped.unreadable.add(&path);
            }
            return None;
        };
        match choice {
            Choice::Unselected => return None,
            Choice::Ignored => {
                self.skipped.ignored.add_entry(&path, is_directory);
                return None;
            }
            Choice::Hidden => {
                self.skipped.hidden.add_entry(&path, is_directory);
                return None;
            }
            Choice::Search => {}
        }
        if is_link {
            self.skipped.symlinks.add(&path);
            return None;
        }
        if is_directory {
            let skipped = &mut self.skipped;
            let entries = read_directory(&self.directory.join(&path), &mut |error| {
                skipped.unreadable.add_error(&path, error);
            });
            match entries {
                Ok(entries) => {
                    self.levels.push(entries);
                    self.current = path;
                }
                Err(error) => self.skipped.unreadable.add_error(&path, &error.to_string()),
            }
            return None;
        }
        // Pipes, sockets and devices hold no text, and reading them may never end.
        kind.is_file().then_some(File {
            path,
            is_search_path: false,
            after_line,
        })
    }

    /// The last line of a file that an earlier call reported, or `None` if it did the whole.
    fn after_line(&self, path: &Path) -> Option<u64> {
        let Some(start) = &self.start else {
            return Some(0);
        };
        match path.cmp(&start.path) {
            std::cmp::Ordering::Less => None,
            std::cmp::Ordering::Equal => start.line,
            std::cmp::Ordering::Greater => Some(0),
        }
    }
}

/// The entries of a directory, last one first. `failed` gets the error of an entry.
fn read_directory(path: &Path, failed: &mut dyn FnMut(&str)) -> Result<Vec<Entry>, Error> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(path)? {
        match entry {
            Ok(entry) => entries.push(Entry {
                kind: entry.file_type().ok(),
                name: entry.file_name(),
            }),
            Err(error) => failed(&error.to_string()),
        }
    }
    entries.sort_unstable_by(|left, right| right.name.cmp(&left.name));
    Ok(entries)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choice {
    Search,
    /// A glob or file type does not ask for it.
    Unselected,
    Ignored,
    Hidden,
}

/// Decides like `rg` what to search.
struct Filter {
    globs: Override,
    types: Types,
    /// The ignore rules, or `None` to search ignored entries too.
    ignore: Option<ignore::IncrementalIgnore>,
    include_hidden: bool,
}

impl Filter {
    fn new(request: &GrepRequest) -> Result<Self, Error> {
        let invalid = |what: &str, value: &str, reason: &str| {
            Error::new(
                ErrorKind::InvalidInput,
                format!("invalid grep {what} {value:?}: {reason}"),
            )
        };
        let mut globs = OverrideBuilder::new("");
        if let Some(glob) = &request.glob {
            globs
                .add(glob)
                .map_err(|error| invalid("glob", glob, &error.to_string()))?;
        }
        for glob in &request.include {
            if glob.starts_with('!') {
                return Err(invalid(
                    "include",
                    glob,
                    "leave out the `!` or use `exclude`",
                ));
            }
            globs
                .add(glob)
                .map_err(|error| invalid("include", glob, &error.to_string()))?;
        }
        for glob in &request.exclude {
            if glob.starts_with('!') {
                return Err(invalid("exclude", glob, "leave out the `!`"));
            }
            globs
                .add(&format!("!{glob}"))
                .map_err(|error| invalid("exclude", glob, &error.to_string()))?;
        }
        let globs = globs
            .build()
            .map_err(|error| invalid("glob", "", &error.to_string()))?;
        let mut types = TypesBuilder::new();
        types.add_defaults();
        for name in &request.types {
            types.select(name);
        }
        let types = types.build().map_err(|error| {
            Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "invalid grep types: {error}. Use names of `rg --type-list`, such as rust, py, ts, js, go, java, c, cpp, md, toml, json or yaml, or a `glob` such as *.rs"
                ),
            )
        })?;
        let ignore = if request.include_ignored {
            None
        } else {
            ignore::WalkBuilder::new(&request.path)
                .hidden(false)
                .add_custom_ignore_filename(".rgignore")
                .build_matchers()
                .pop()
        };
        Ok(Self {
            globs,
            types,
            ignore,
            include_hidden: request.include_hidden,
        })
    }

    fn choose(&mut self, path: &Path, name: &OsStr, is_directory: bool) -> Choice {
        let glob = self.globs.matched(path, is_directory);
        if glob.is_ignore() {
            return Choice::Unselected;
        }
        if glob.is_whitelist() {
            return Choice::Search;
        }
        let kind = self.types.matched(path, is_directory);
        if kind.is_ignore() {
            return Choice::Unselected;
        }
        let mut wanted = kind.is_whitelist();
        if let Some(ignore) = &mut self.ignore {
            let matched = ignore.matched(path, is_directory);
            if matched.is_ignore() {
                return Choice::Ignored;
            }
            wanted |= matched.is_whitelist();
        }
        if wanted || !name.as_encoded_bytes().starts_with(b".") {
            Choice::Search
        } else if !self.include_hidden {
            Choice::Hidden
        } else if is_directory && name == ".git" && self.ignore.is_some() {
            Choice::Ignored
        } else {
            Choice::Search
        }
    }
}

/// Entries that were not searched, by reason.
#[derive(Debug, Default)]
pub(super) struct Skipped {
    pub(super) binary: Entries,
    pub(super) too_large: Entries,
    pub(super) unreadable: Entries,
    /// Files that the permission rules do not let the call read. Their names stay secret.
    denied: usize,
    ignored: Entries,
    hidden: Entries,
    symlinks: Entries,
}

/// The number of some entries, and the names of the first ones.
#[derive(Debug, Default)]
pub(super) struct Entries {
    count: usize,
    /// The path of an entry and what to show for it, or `None` if that must not be shown.
    named: Vec<(PathBuf, Option<String>)>,
}

impl Entries {
    pub(super) fn add(&mut self, path: &Path) {
        self.add_named(path, |name| name);
    }

    pub(super) fn add_error(&mut self, path: &Path, error: &str) {
        self.add_named(path, |name| format!("{name}: {error}"));
    }

    fn add_entry(&mut self, path: &Path, is_directory: bool) {
        let end = if is_directory { "/" } else { "" };
        self.add_named(path, |name| format!("{name}{end}"));
    }

    fn add_named(&mut self, path: &Path, shown: impl FnOnce(String) -> String) {
        self.count += 1;
        if self.named.len() < MAX_NAMED {
            let name = if path.as_os_str().is_empty() {
                ".".to_owned()
            } else {
                path.display().to_string()
            };
            let mut name = shown(name);
            if let Some((end, _)) = name.char_indices().nth(MAX_NAME_CHARS) {
                name.truncate(end);
                name.push('…');
            }
            self.named.push((path.to_owned(), Some(name)));
        }
    }

    pub(super) const fn count(&self) -> usize {
        self.count
    }

    /// The names after the number, such as ` (a, b, …)`.
    pub(super) fn names(&self) -> String {
        let mut names = self
            .named
            .iter()
            .filter_map(|(_, name)| name.as_deref())
            .collect::<Vec<_>>();
        if names.is_empty() {
            return String::new();
        }
        if self.count > names.len() {
            names.push("…");
        }
        format!(" ({})", names.join(", "))
    }
}

impl Skipped {
    /// Every reason with the number of entries and the names of some.
    fn reasons(&self) -> impl Iterator<Item = (&'static str, usize, String)> {
        [
            ("binary", &self.binary),
            ("too_large", &self.too_large),
            ("unreadable", &self.unreadable),
            ("ignored", &self.ignored),
            ("hidden", &self.hidden),
            ("symlinks", &self.symlinks),
        ]
        .into_iter()
        .map(|(reason, entries)| (reason, entries.count, entries.names()))
        .chain([("denied", self.denied, String::new())])
        .filter(|(_, count, _)| *count > 0)
    }

    /// Everything the message would name.
    fn names(&mut self) -> Vec<&mut (PathBuf, Option<String>)> {
        [
            &mut self.binary,
            &mut self.too_large,
            &mut self.unreadable,
            &mut self.ignored,
            &mut self.hidden,
            &mut self.symlinks,
        ]
        .into_iter()
        .flat_map(|entries| &mut entries.named)
        .collect()
    }

    /// Whether files that were asked for could not be searched.
    pub(super) const fn may_hold_matches(&self) -> bool {
        self.too_large.count > 0 || self.unreadable.count > 0 || self.denied > 0
    }

    pub(super) fn counts(&self) -> BTreeMap<&'static str, usize> {
        self.reasons()
            .map(|(reason, count, _)| (reason, count))
            .collect()
    }

    pub(super) fn message(&self) -> Option<String> {
        let parts = self
            .reasons()
            .map(|(reason, count, names)| {
                let reason = match reason {
                    "too_large" => "too large",
                    "symlinks" => "symlinked",
                    "denied" => "that the permission rules do not let this call read",
                    reason => reason,
                };
                format!("{count} {reason}{names}")
            })
            .collect::<Vec<_>>();
        (!parts.is_empty()).then(|| {
            let partial = if self.may_hold_matches() {
                "; results are partial"
            } else {
                ""
            };
            format!("not searched: {}{partial}", parts.join("; "))
        })
    }
}
