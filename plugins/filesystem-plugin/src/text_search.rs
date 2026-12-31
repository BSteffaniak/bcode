//! `filesystem.grep`: search text in files.
//!
//! # The rule
//!
//! * A pattern is literal text, or with `regex` a regular expression of the Rust `regex` crate,
//!   the dialect of `rg`. It matches within one line. Multiple patterns (`patterns`) match a line
//!   when any pattern matches it (logical OR, as in `rg -e`); a line matching several patterns is
//!   reported and counted once. In a regular expression `$` also matches before `\r\n`, unless a
//!   pattern names `\r` itself.
//! * The search path is searched even if it is hidden or ignored. Below it, hidden entries,
//!   entries that Git, `.ignore` or `.rgignore` files ignore, and symlinks are left out, as
//!   `rg` does. As in `rg`, a `glob`, an `include` glob, or a file type that selects a hidden file
//!   includes it, and a `glob` or `include` glob also includes an ignored file.
//! * Globs follow the rules of `.gitignore`, relative to the search path.
//! * A file with a NUL byte is binary, and has no matches. Text in UTF-16 is recognized by its
//!   byte order mark.
//! * Results are ordered by path, component by component in byte order, and then by line.
//! * A search ends at the first result that does not fit the limits. When `max_matches_per_file`
//!   omits later matches in a file, the last returned match of that file carries `more_in_file`
//!   and the response is marked `partial`. So a result that is not partial is complete, except for
//!   what `skipped` counts.
//! * Below a directory, only files that the permission rules let the call read are searched. Of
//!   the others the result tells the number, never a name.
//!
//! [`files::Files`] decides which files are searched and in which order, and
//! [`lines::search_file`] what is reported from a file.

mod files;
mod lines;
#[cfg(test)]
mod tests;

use super::{DEFAULT_SEARCH_TIMEOUT_MS, ProgressReporter, cancelled_message, timeout_message};
use bcode_plugin_sdk::ServiceCancellation;
use files::{File, Files};
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use lines::{Found, LineOptions, Outcome};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher as _};
use std::io::{Error, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const DEFAULT_MAX_MATCHES: usize = 100;
/// Files are short results, so more of them are useful at once.
const DEFAULT_MAX_FILES: usize = 1_000;
/// Keeps a whole response below the 16,000 characters of a tool result that the model sees by
/// default. A longer one would lose its middle after this tool has called it complete.
const DEFAULT_MAX_BYTES: usize = 12_000;
const MAX_MAX_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_MAX_LINE_BYTES: usize = 1_000;
const MIN_MAX_LINE_BYTES: usize = 16;
const MAX_CONTEXT_LINES: usize = 50;
const FIRST_BATCH_FILES: usize = 64;
const MAX_BATCH_FILES: usize = 4_096;
/// Files are collected no longer than this before they are searched, and never longer than half
/// of the time that is left. So the time ends with results, not with a list of files.
const MAX_BATCH_TIME: Duration = Duration::from_millis(500);
const MAX_THREADS: usize = 8;

/// What a search reports.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Every matching line.
    #[default]
    Matches,
    /// The files with a match.
    Files,
    /// The number of matching lines of every file with a match.
    Count,
}

/// The arguments of `filesystem.grep`.
#[derive(Debug, Default, Deserialize)]
// The switches are independent of each other and named by the tool schema.
#[allow(clippy::struct_excessive_bools)]
pub struct GrepRequest {
    pub path: PathBuf,
    #[serde(default)]
    pub pattern: Option<String>,
    /// Multiple patterns to match with logical OR semantics (a line matches if any pattern matches).
    #[serde(default)]
    pub patterns: Vec<String>,
    #[serde(default)]
    pub regex: bool,
    #[serde(default)]
    pub ignore_case: bool,
    /// Ignore case unless a pattern has an uppercase letter.
    #[serde(default)]
    pub smart_case: bool,
    #[serde(default)]
    pub whole_word: bool,
    #[serde(default)]
    pub mode: Mode,
    /// Lines shown on both sides of a match, unless one of the next two fields says otherwise.
    #[serde(default)]
    pub context: Option<usize>,
    #[serde(default)]
    pub before_context: Option<usize>,
    #[serde(default)]
    pub after_context: Option<usize>,
    #[serde(default)]
    pub glob: Option<String>,
    /// Include globs relative to `path`; a file is included if it matches any of them.
    #[serde(default)]
    pub include: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub types: Vec<String>,
    #[serde(default)]
    pub include_hidden: bool,
    #[serde(default)]
    pub include_ignored: bool,
    /// The most results of the mode: matching lines, or files.
    #[serde(default)]
    pub max_matches: Option<usize>,
    /// The most matching lines returned per file in `matches` mode.
    #[serde(default)]
    pub max_matches_per_file: Option<usize>,
    #[serde(default)]
    pub max_bytes: Option<usize>,
    #[serde(default)]
    pub max_line_bytes: Option<usize>,
    /// The `next` of an earlier response, to go on behind its results.
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

impl GrepRequest {
    /// The patterns to match: either the single `pattern` or the non-empty `patterns` list.
    ///
    /// # Errors
    ///
    /// * Both `pattern` and `patterns` were provided, or neither was provided.
    pub fn effective_patterns(&self) -> Result<Vec<&str>, Error> {
        match (self.pattern.as_deref(), self.patterns.is_empty()) {
            (Some(pattern), true) => Ok(vec![pattern]),
            (None, false) => Ok(self.patterns.iter().map(String::as_str).collect()),
            (Some(_), false) => Err(Error::new(
                ErrorKind::InvalidInput,
                "pass either `pattern` or `patterns`, not both",
            )),
            (None, true) => Err(Error::new(
                ErrorKind::InvalidInput,
                "provide `pattern` or a non-empty `patterns` list",
            )),
        }
    }
}

/// A matching line. Lines of context that two matches share are given once.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct GrepMatch {
    pub path: String,
    pub line_number: usize,
    pub line: String,
    /// Set when `line` is only a part of the line.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excerpt: Option<Excerpt>,
    /// The lines directly before `line_number`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub before: Vec<String>,
    /// The lines directly after `line_number`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub after: Vec<String>,
    /// Set when the farthest lines of context were left out, because the match with all of them
    /// is longer than `max_bytes`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub context_cut: bool,
    /// Set when a line was not UTF-8, so that U+FFFD stands for some of its bytes.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub invalid_utf8: bool,
    /// Set on the last returned match of a file when `max_matches_per_file` omitted later matches in it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub more_in_file: Option<u64>,
}

/// The place of a shortened line, as `filesystem.read` takes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Excerpt {
    /// Where the shown part starts in its line.
    pub line_offset_bytes: usize,
    /// The length of the whole line.
    pub line_bytes: usize,
}

/// The number of matching lines in one file.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct FileCount {
    pub path: String,
    pub count: u64,
}

/// The results of a search. Exactly the list of the requested mode is present.
#[derive(Debug, Default, Serialize)]
pub struct GrepResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matches: Option<Vec<GrepMatch>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counts: Option<Vec<FileCount>>,
    /// The sum of `counts`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    /// Always `rust`. Earlier versions could also search with a program.
    pub backend: &'static str,
    pub timed_out: bool,
    /// Whether there may be more results than these.
    pub partial: bool,
    pub visited_entries: usize,
    /// How many entries were not searched, by reason: `denied` is by the permission rules. An ignored directory is one entry.
    pub skipped: BTreeMap<&'static str, usize>,
    /// Pass this as `cursor` to go on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    pub message: Option<String>,
}

/// Tells which files a call may read.
pub trait Readable: Sync {
    /// The answers in the order of `paths`, which are those of the results.
    fn readable(&self, paths: &[PathBuf]) -> impl Future<Output = Result<Vec<bool>, Error>> + Send;
}

impl Readable for bcode_plugin_sdk::InvocationHostPort {
    fn readable(&self, paths: &[PathBuf]) -> impl Future<Output = Result<Vec<bool>, Error>> + Send {
        bcode_plugin_sdk::read_admission::readable(self, paths)
    }
}

/// Search as `request` says.
///
/// # Errors
///
/// * The pattern, a glob, a file type, the lines of context or the cursor is not valid.
/// * The search path is missing, or is neither a file nor a directory.
/// * `readable` fails. It is not asked about a search path that is a file, because the call
///   itself was judged by that path.
pub async fn search_text(
    request: &GrepRequest,
    readable: &impl Readable,
    cancellation: &ServiceCancellation,
    progress: Option<&mut ProgressReporter>,
) -> Result<GrepResponse, Error> {
    search_text_with_options(request, readable, cancellation, progress, false).await
}

/// Search a single saved artifact file without discarding NUL-containing output as binary.
///
/// # Errors
///
/// * The pattern, lines of context, or cursor is not valid.
/// * The search path is missing or not a file.
pub async fn search_artifact_text(
    request: &GrepRequest,
    readable: &impl Readable,
    cancellation: &ServiceCancellation,
) -> Result<GrepResponse, Error> {
    search_text_with_options(request, readable, cancellation, None, true).await
}

async fn search_text_with_options(
    request: &GrepRequest,
    readable: &impl Readable,
    cancellation: &ServiceCancellation,
    mut progress: Option<&mut ProgressReporter>,
    allow_binary: bool,
) -> Result<GrepResponse, Error> {
    let stop = Stop {
        started: Instant::now(),
        timeout: Duration::from_millis(request.timeout_ms.unwrap_or(DEFAULT_SEARCH_TIMEOUT_MS)),
        cancellation,
    };
    let query = Query::new(request, allow_binary)?;
    let start = request
        .cursor
        .as_deref()
        .map(|cursor| Position::parse(cursor, request))
        .transpose()?;
    let mut files = Files::new(request, start.as_ref())?;
    let mut report = Report::new(request, start);
    let mut batch_files = FIRST_BATCH_FILES;
    let interrupted = loop {
        if stop.reached() {
            break true;
        }
        let mut batch = files.next_batch(batch_files, &stop.for_batch());
        if let Err(error) = files.leave_out_denied(&mut batch.files, readable).await {
            if cancellation.is_cancelled() {
                break true;
            }
            return Err(error);
        }
        let outcomes = search_files(files.directory(), &batch.files, &query, &stop);
        if !report.add(batch.files, outcomes, &mut files.skipped, &stop) {
            break report.limit.is_none();
        }
        if let Some(progress) = progress.as_deref_mut() {
            progress.maybe_visited("grep", files.visited).await;
        }
        if batch.last {
            break false;
        }
        report.walked_up_to(files.last_visited.as_deref());
        batch_files = (batch_files * 2).min(MAX_BATCH_FILES);
    };
    if let Some(progress) = progress {
        progress
            .emit(format!(
                "grep: visited {} entries; found {}",
                files.visited,
                report.len()
            ))
            .await;
    }
    let walked = report.walked.take();
    if let Some(path) = files.leave_out_denied_names(walked, readable).await {
        report.position = Some(Position { path, line: None });
    }
    Ok(report.finish(request, interrupted, &files, &stop))
}

/// When a search has to end early.
struct Stop<'a> {
    started: Instant,
    timeout: Duration,
    cancellation: &'a ServiceCancellation,
}

impl Stop<'_> {
    fn reached(&self) -> bool {
        self.cancellation.is_cancelled() || self.started.elapsed() >= self.timeout
    }

    /// When to end collecting files, so that time is left to search them.
    fn for_batch(&self) -> Self {
        let left = self.timeout.saturating_sub(self.started.elapsed());
        Self {
            started: Instant::now(),
            timeout: (left / 2).min(MAX_BATCH_TIME),
            cancellation: self.cancellation,
        }
    }
}

/// One compiled regex matcher, or a pair that preserves the union when regex patterns mix
/// implicit CRLF handling with explicit `\r` matching.
enum QueryMatcher {
    Single(RegexMatcher),
    Mixed {
        crlf: RegexMatcher,
        raw: RegexMatcher,
    },
}

impl grep_matcher::Matcher for QueryMatcher {
    type Captures = grep_matcher::NoCaptures;
    type Error = grep_matcher::NoError;

    fn find_at(
        &self,
        haystack: &[u8],
        at: usize,
    ) -> Result<Option<grep_matcher::Match>, Self::Error> {
        match self {
            Self::Single(matcher) => matcher.find_at(haystack, at),
            Self::Mixed { crlf, raw } => {
                let first = crlf.find_at(haystack, at)?;
                let second = raw.find_at(haystack, at)?;
                Ok(match (first, second) {
                    (Some(left), Some(right)) => Some(if left.start() <= right.start() {
                        left
                    } else {
                        right
                    }),
                    (left, right) => left.or(right),
                })
            }
        }
    }

    fn new_captures(&self) -> Result<Self::Captures, Self::Error> {
        Ok(grep_matcher::NoCaptures::new())
    }

    fn is_match_at(&self, haystack: &[u8], at: usize) -> Result<bool, Self::Error> {
        match self {
            Self::Single(matcher) => matcher.is_match_at(haystack, at),
            Self::Mixed { crlf, raw } => {
                Ok(crlf.is_match_at(haystack, at)? || raw.is_match_at(haystack, at)?)
            }
        }
    }

    fn shortest_match_at(&self, haystack: &[u8], at: usize) -> Result<Option<usize>, Self::Error> {
        match self {
            Self::Single(matcher) => matcher.shortest_match_at(haystack, at),
            Self::Mixed { crlf, raw } => {
                let first = crlf.shortest_match_at(haystack, at)?;
                let second = raw.shortest_match_at(haystack, at)?;
                Ok(match (first, second) {
                    (Some(left), Some(right)) => Some(left.min(right)),
                    (left, right) => left.or(right),
                })
            }
        }
    }

    fn line_terminator(&self) -> Option<grep_matcher::LineTerminator> {
        match self {
            Self::Single(matcher) => matcher.line_terminator(),
            Self::Mixed { .. } => Some(grep_matcher::LineTerminator::byte(b'\n')),
        }
    }

    fn find_candidate_line(
        &self,
        haystack: &[u8],
    ) -> Result<Option<grep_matcher::LineMatchKind>, Self::Error> {
        match self {
            Self::Single(matcher) => matcher.find_candidate_line(haystack),
            Self::Mixed { crlf, raw } => {
                let first = crlf.find_candidate_line(haystack)?;
                let second = raw.find_candidate_line(haystack)?;
                let position = |kind: grep_matcher::LineMatchKind| match kind {
                    grep_matcher::LineMatchKind::Confirmed(index)
                    | grep_matcher::LineMatchKind::Candidate(index) => index,
                };
                Ok(match (first, second) {
                    (Some(left), Some(right)) => Some(if position(left) <= position(right) {
                        left
                    } else {
                        right
                    }),
                    (left, right) => left.or(right),
                })
            }
        }
    }
}

/// A compiled pattern and what to report about its matches.
struct Query {
    matcher: QueryMatcher,
    /// Whether `\r\n` ends a line for the searcher.
    crlf: bool,
    /// Whether NUL-containing files are searched instead of skipped as binary.
    allow_binary: bool,
    options: LineOptions,
}

fn compile_group(
    patterns: &[&str],
    sources: &[String],
    ignore_case: bool,
    whole_word: bool,
    crlf: bool,
) -> Result<RegexMatcher, Error> {
    let mut builder = RegexMatcherBuilder::new();
    builder
        .case_insensitive(ignore_case)
        .word(whole_word)
        // `^` and `$` are the ends of a line, not of a buffer.
        .multi_line(true)
        .line_terminator(Some(b'\n'));
    if crlf {
        builder.crlf(true);
    }
    if sources.len() == 1 {
        builder
            .build(&sources[0])
            .map_err(|error| pattern_error(patterns[0], &error))
    } else {
        builder.build_many(sources).map_err(|error| {
            for (pattern, source) in patterns.iter().zip(sources) {
                if let Err(single) = builder.build(source) {
                    return pattern_error(pattern, &single);
                }
            }
            pattern_error(&patterns.join(" | "), &error)
        })
    }
}

fn compile_matcher(
    request: &GrepRequest,
    patterns: &[&str],
) -> Result<(QueryMatcher, bool), Error> {
    let sources = patterns
        .iter()
        .map(|pattern| {
            if request.regex {
                (*pattern).to_owned()
            } else {
                regex::escape(pattern)
            }
        })
        .collect::<Vec<_>>();
    let ignore_case = request.ignore_case
        || (request.smart_case
            && !patterns
                .iter()
                .any(|pattern| has_uppercase(pattern, request.regex)));
    if !request.regex {
        return Ok((
            QueryMatcher::Single(compile_group(
                patterns,
                &sources,
                ignore_case,
                request.whole_word,
                false,
            )?),
            false,
        ));
    }
    let mut crlf_patterns = Vec::new();
    let mut crlf_sources = Vec::new();
    let mut raw_patterns = Vec::new();
    let mut raw_sources = Vec::new();
    for (&pattern, source) in patterns.iter().zip(&sources) {
        if source.contains("\\r") || source.contains('\r') {
            raw_patterns.push(pattern);
            raw_sources.push(source.clone());
        } else {
            crlf_patterns.push(pattern);
            crlf_sources.push(source.clone());
        }
    }
    match (crlf_sources.is_empty(), raw_sources.is_empty()) {
        (false, true) => Ok((
            QueryMatcher::Single(compile_group(
                &crlf_patterns,
                &crlf_sources,
                ignore_case,
                request.whole_word,
                true,
            )?),
            true,
        )),
        (true, false) => Ok((
            QueryMatcher::Single(compile_group(
                &raw_patterns,
                &raw_sources,
                ignore_case,
                request.whole_word,
                false,
            )?),
            false,
        )),
        (false, false) => Ok((
            QueryMatcher::Mixed {
                crlf: compile_group(
                    &crlf_patterns,
                    &crlf_sources,
                    ignore_case,
                    request.whole_word,
                    true,
                )?,
                raw: compile_group(
                    &raw_patterns,
                    &raw_sources,
                    ignore_case,
                    request.whole_word,
                    false,
                )?,
            },
            false,
        )),
        (true, true) => unreachable!("effective_patterns is non-empty"),
    }
}

impl Query {
    fn new(request: &GrepRequest, allow_binary: bool) -> Result<Self, Error> {
        let patterns = request.effective_patterns()?;
        if let Some(limit) = request.max_matches_per_file {
            if limit == 0 {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "max_matches_per_file must be at least 1",
                ));
            }
            if request.mode != Mode::Matches {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "max_matches_per_file only applies in mode `matches`",
                ));
            }
        }
        let (matcher, crlf) = compile_matcher(request, &patterns)?;
        let context = |side: Option<usize>| {
            let lines = side.or(request.context).unwrap_or_default();
            if lines > MAX_CONTEXT_LINES {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "grep shows at most {MAX_CONTEXT_LINES} lines of context on each side of a match, not {lines}; filesystem.read shows more of a file"
                    ),
                ));
            }
            Ok(lines)
        };
        let max_bytes = max_bytes(request);
        Ok(Self {
            matcher,
            crlf,
            allow_binary,
            options: LineOptions {
                keep_lines: request.mode == Mode::Matches,
                before: context(request.before_context)?,
                after: context(request.after_context)?,
                max_results: max_results(request),
                max_matches_per_file: request.max_matches_per_file,
                max_bytes,
                max_line_bytes: request
                    .max_line_bytes
                    .unwrap_or(DEFAULT_MAX_LINE_BYTES)
                    .min(max_bytes)
                    .max(MIN_MAX_LINE_BYTES),
            },
        })
    }
}

fn max_results(request: &GrepRequest) -> usize {
    let default = match request.mode {
        Mode::Matches => DEFAULT_MAX_MATCHES,
        Mode::Files | Mode::Count => DEFAULT_MAX_FILES,
    };
    request.max_matches.unwrap_or(default).max(1)
}

fn max_bytes(request: &GrepRequest) -> usize {
    request
        .max_bytes
        .unwrap_or(DEFAULT_MAX_BYTES)
        .min(MAX_MAX_BYTES)
}

/// Whether a pattern has an uppercase letter that stands for itself. Classes such as `\W` and
/// `\p{Lu}` do not count.
fn has_uppercase(pattern: &str, regex: bool) -> bool {
    let mut letters = pattern.chars();
    while let Some(letter) = letters.next() {
        if regex && letter == '\\' {
            if matches!(letters.next(), Some('p' | 'P')) && letters.next() == Some('{') {
                letters.by_ref().find(|letter| *letter == '}');
            }
        } else if letter.is_uppercase() {
            return true;
        }
    }
    false
}

/// Say what is wrong with a pattern, and what to do instead.
fn pattern_error(pattern: &str, error: &grep_regex::Error) -> Error {
    let hint = if matches!(error.kind(), grep_regex::ErrorKind::NotAllowed(_)) {
        "A pattern matches within one line. Search for one of the lines, with `context` to see those around it, or pass multiple `patterns` to find either"
    } else {
        "The dialect is that of `rg`: no look-around and no backreferences. Write a special character as `\\(`, or leave out `regex` to find the text literally"
    };
    Error::new(
        ErrorKind::InvalidInput,
        format!("invalid grep pattern {pattern:?}: {error}\n{hint}"),
    )
}

/// A place in the order of all results: behind `line` of `path`, or behind the whole file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Position {
    /// Relative to the search path.
    path: PathBuf,
    line: Option<u64>,
}

const WHOLE_FILE: &str = "end";

/// Tells the searches apart whose results a cursor can not go on with: all arguments that decide
/// what is found, but not the limits and the context.
fn fingerprint(request: &GrepRequest) -> String {
    let mut hasher = DefaultHasher::new();
    let patterns = request.effective_patterns().unwrap_or_default();
    (&request.path, patterns, request.mode).hash(&mut hasher);
    (request.regex, request.ignore_case).hash(&mut hasher);
    (request.smart_case, request.whole_word).hash(&mut hasher);
    (
        &request.glob,
        &request.include,
        &request.exclude,
        &request.types,
    )
        .hash(&mut hasher);
    (request.include_hidden, request.include_ignored).hash(&mut hasher);
    request.max_matches_per_file.hash(&mut hasher);
    // Enough to notice a mistake. A cursor grants nothing, so nobody gains by forging one.
    format!("{:08x}", hasher.finish() & 0xFFFF_FFFF)
}

impl Position {
    /// Write the path with `/`, and what is not printable text in it as `%XX`.
    fn encode(&self, request: &GrepRequest) -> String {
        let mut text = fingerprint(request);
        text.push(':');
        for (index, component) in self.path.components().enumerate() {
            if index > 0 {
                text.push('/');
            }
            for chunk in component.as_os_str().as_encoded_bytes().utf8_chunks() {
                for character in chunk.valid().chars() {
                    if character == '%' || character.is_control() {
                        let mut bytes = [0; 4];
                        escape_bytes(&mut text, character.encode_utf8(&mut bytes).as_bytes());
                    } else {
                        text.push(character);
                    }
                }
                escape_bytes(&mut text, chunk.invalid());
            }
        }
        text.push(':');
        match self.line {
            Some(line) => text.push_str(&line.to_string()),
            None => text.push_str(WHOLE_FILE),
        }
        text
    }

    fn parse(cursor: &str, request: &GrepRequest) -> Result<Self, Error> {
        let parsed = || {
            let (search, position) = cursor.split_once(':')?;
            let (path, line) = position.rsplit_once(':')?;
            let line = match line {
                WHOLE_FILE => None,
                line => Some(line.parse().ok()?),
            };
            let mut bytes = Vec::with_capacity(path.len());
            let mut rest = path.as_bytes();
            while let Some((&byte, after)) = rest.split_first() {
                if byte == b'%' {
                    let digits = std::str::from_utf8(after.get(..2)?).ok()?;
                    bytes.push(u8::from_str_radix(digits, 16).ok()?);
                    rest = &after[2..];
                } else {
                    bytes.push(byte);
                    rest = after;
                }
            }
            #[cfg(unix)]
            let path = PathBuf::from(
                <std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(bytes),
            );
            #[cfg(not(unix))]
            let path = PathBuf::from(String::from_utf8_lossy(&bytes).into_owned());
            (!path.as_os_str().is_empty()).then_some((search, Self { path, line }))
        };
        let invalid = |reason: &str| {
            Error::new(
                ErrorKind::InvalidInput,
                format!("invalid grep cursor {cursor:?}: {reason}"),
            )
        };
        let (search, position) =
            parsed().ok_or_else(|| invalid("pass the `next` of an earlier result unchanged"))?;
        if search != fingerprint(request) {
            return Err(invalid(
                "it belongs to another search. Repeat the path, pattern, mode and filters of that search, or leave out `cursor` to begin a new one",
            ));
        }
        Ok(position)
    }
}

fn escape_bytes(text: &mut String, bytes: &[u8]) {
    use std::fmt::Write as _;
    for byte in bytes {
        let _ = write!(text, "%{byte:02X}");
    }
}

/// Search files on several threads. The outcomes have the order of the files. Those not reached
/// before the stop are missing, and so are those behind enough results to fill the response.
fn search_files(
    directory: &Path,
    files: &[File],
    query: &Query,
    stop: &Stop,
) -> Vec<Option<Outcome>> {
    let mut outcomes = files.iter().map(|_| None).collect::<Vec<_>>();
    let threads = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(MAX_THREADS)
        .min(files.len());
    let next = AtomicUsize::new(0);
    let (results, bytes) = (AtomicUsize::new(0), AtomicUsize::new(0));
    // The files are taken in order, so all of these results come before the next file. This also
    // bounds the memory for results that will not be reported.
    let enough = || {
        let results = results.load(Ordering::Relaxed);
        results > query.options.max_results
            || (results > 1 && bytes.load(Ordering::Relaxed) > query.options.max_bytes)
    };
    let work = || {
        let mut searcher = query.searcher();
        let mut done = Vec::new();
        while !enough() {
            let index = next.fetch_add(1, Ordering::Relaxed);
            let Some(file) = files.get(index) else {
                break;
            };
            let Some(outcome) = lines::search_file(&mut searcher, directory, file, query, stop)
            else {
                break;
            };
            if let Outcome::Text(found) = &outcome {
                bytes.fetch_add(found.bytes, Ordering::Relaxed);
                results.fetch_add(
                    if query.options.keep_lines {
                        found.lines.len()
                    } else {
                        usize::from(found.count > 0)
                    },
                    Ordering::Relaxed,
                );
            }
            done.push((index, outcome));
        }
        done
    };
    let done = if threads <= 1 {
        work()
    } else {
        std::thread::scope(|scope| {
            let mut workers = Vec::with_capacity(threads);
            for _ in 0..threads {
                workers.push(scope.spawn(work));
            }
            let mut done = Vec::new();
            for worker in workers {
                match worker.join() {
                    Ok(outcomes) => done.extend(outcomes),
                    Err(panic) => std::panic::resume_unwind(panic),
                }
            }
            done
        })
    };
    for (index, outcome) in done {
        outcomes[index] = Some(outcome);
    }
    outcomes
}

/// The limit that ended a search.
#[derive(Debug, Clone, Copy)]
enum Limit {
    Results,
    Bytes,
}

/// Collects results in order until one does not fit.
struct Report {
    root: PathBuf,
    mode: Mode,
    max_results: usize,
    max_matches_per_file: Option<usize>,
    max_bytes: usize,
    bytes: usize,
    matches: Vec<GrepMatch>,
    files: Vec<String>,
    counts: Vec<FileCount>,
    limit: Option<Limit>,
    /// How many matches have less context than was asked for.
    context_cut: usize,
    /// Matches omitted by `max_matches_per_file`, and the files affected.
    per_file_omitted_matches: u64,
    per_file_limited: files::Entries,
    /// Where the search began.
    start: Option<Position>,
    /// Everything up to here is reported.
    position: Option<Position>,
    /// The last entry that was looked at, if everything up to it is reported. It lies behind
    /// `position`, and its name may be one that must not be shown.
    walked: Option<PathBuf>,
}

impl Report {
    fn new(request: &GrepRequest, position: Option<Position>) -> Self {
        Self {
            root: request.path.clone(),
            mode: request.mode,
            max_results: max_results(request),
            max_matches_per_file: request.max_matches_per_file,
            max_bytes: max_bytes(request),
            bytes: 0,
            matches: Vec::new(),
            files: Vec::new(),
            counts: Vec::new(),
            limit: None,
            context_cut: 0,
            per_file_omitted_matches: 0,
            per_file_limited: files::Entries::default(),
            start: position.clone(),
            position,
            walked: None,
        }
    }

    const fn len(&self) -> usize {
        self.matches.len() + self.files.len() + self.counts.len()
    }

    /// Add the outcomes of a batch. Returns whether the search goes on.
    fn add(
        &mut self,
        files: Vec<File>,
        outcomes: Vec<Option<Outcome>>,
        skipped: &mut files::Skipped,
        stop: &Stop,
    ) -> bool {
        for (file, outcome) in files.into_iter().zip(outcomes) {
            let Some(outcome) = outcome else {
                // Not searched, because the results before it are more than enough.
                if !stop.reached() {
                    self.limit = Some(Limit::Bytes);
                }
                return false;
            };
            match outcome {
                Outcome::Binary => skipped.binary.add(&file.path),
                Outcome::TooLarge => skipped.too_large.add(&file.path),
                Outcome::Unreadable(error) => skipped.unreadable.add_error(&file.path, &error),
                Outcome::Text(found) => {
                    if found.count > 0 && !self.add_file(&file, found) {
                        return false;
                    }
                }
            }
            self.report_up_to(file.path, None);
        }
        true
    }

    fn report_up_to(&mut self, path: PathBuf, line: Option<u64>) {
        self.position = Some(Position { path, line });
        self.walked = None;
    }

    /// Note how far the walk got. While it passes what lies before the cursor, that is no
    /// progress.
    fn walked_up_to(&mut self, path: Option<&Path>) {
        let done = self.position.as_ref().map(|done| done.path.as_path());
        self.walked = path.filter(|path| Some(*path) > done).map(Path::to_owned);
    }

    /// Add the results of one file. Returns whether all of them fit.
    fn add_file(&mut self, file: &File, found: Found) -> bool {
        let path = if file.is_search_path {
            self.root.display().to_string()
        } else {
            self.root.join(&file.path).display().to_string()
        };
        match self.mode {
            Mode::Files => {
                self.fits(&path) && {
                    self.files.push(path);
                    true
                }
            }
            Mode::Count => {
                let count = FileCount {
                    path,
                    count: found.count,
                };
                self.fits(&count) && {
                    self.counts.push(count);
                    true
                }
            }
            Mode::Matches => {
                let kept = u64::try_from(found.lines.len()).unwrap_or(u64::MAX);
                let last_index = found.lines.len().checked_sub(1);
                for (index, mut line) in found.lines.into_iter().enumerate() {
                    line.path.clone_from(&path);
                    if found.omitted_in_file > 0 && Some(index) == last_index {
                        line.more_in_file = Some(found.omitted_in_file);
                    }
                    lines::cut_context(&mut line, self.max_bytes);
                    if !self.fits(&line) {
                        return false;
                    }
                    self.report_up_to(file.path.clone(), u64::try_from(line.line_number).ok());
                    self.context_cut += usize::from(line.context_cut);
                    self.matches.push(line);
                }
                if found.omitted_in_file > 0 {
                    self.per_file_omitted_matches = self
                        .per_file_omitted_matches
                        .saturating_add(found.omitted_in_file);
                    self.per_file_limited.add(&file.path);
                }
                if kept.saturating_add(found.omitted_in_file) < found.count {
                    // The file was cut at one of these limits before the report could be.
                    self.limit = Some(if self.len() >= self.max_results {
                        Limit::Results
                    } else {
                        Limit::Bytes
                    });
                }
                self.limit.is_none()
            }
        }
    }

    /// Whether another result fits. The first one always does, so that every call advances.
    fn fits(&mut self, result: &impl Serialize) -> bool {
        let bytes = self.bytes.saturating_add(json_len(result));
        if self.len() >= self.max_results {
            self.limit = Some(Limit::Results);
        } else if self.len() > 0 && bytes > self.max_bytes {
            self.limit = Some(Limit::Bytes);
        }
        self.bytes = bytes;
        self.limit.is_none()
    }

    fn finish(
        self,
        request: &GrepRequest,
        interrupted: bool,
        files: &Files,
        stop: &Stop,
    ) -> GrepResponse {
        let mut notes = Vec::new();
        // The same place again would only repeat this search.
        let next = self
            .position
            .as_ref()
            .filter(|_| interrupted || self.limit.is_some())
            .filter(|position| Some(*position) != self.start.as_ref())
            .map(|position| position.encode(request));
        if interrupted {
            notes.push(if stop.cancellation.is_cancelled() {
                cancelled_message("grep")
            } else {
                timeout_message(
                    "grep",
                    u64::try_from(stop.timeout.as_millis()).unwrap_or(u64::MAX),
                )
            });
        }
        match self.limit {
            Some(Limit::Results) => notes.push(format!(
                "grep stopped after reaching limit {}; results are partial",
                self.max_results
            )),
            Some(Limit::Bytes) => notes.push(format!(
                "grep stopped after {} bytes of results; results are partial",
                self.max_bytes
            )),
            None => {}
        }
        if next.is_some() {
            notes.push("pass `next` as `cursor` to go on, or narrow the search".to_owned());
        } else if interrupted && !stop.cancellation.is_cancelled() {
            notes.push(
                "the time was too short to get any further: narrow the search, or set a longer `timeout_ms`"
                    .to_owned(),
            );
        }
        if self.context_cut > 0 {
            notes.push(format!(
                "{} matches (`context_cut`) are shown without their farthest lines of context, which do not fit into {} bytes",
                self.context_cut, self.max_bytes
            ));
        }
        if self.per_file_omitted_matches > 0
            && let Some(cap) = self.max_matches_per_file
        {
            let omitted = self.per_file_omitted_matches;
            let file_count = self.per_file_limited.count();
            let match_noun = if omitted == 1 { "match" } else { "matches" };
            let file_noun = if file_count == 1 { "file" } else { "files" };
            let names = self.per_file_limited.names();
            notes.push(format!(
                "capped at {cap} per file: omitted {omitted} more {match_noun} in {file_count} {file_noun}{names}; narrow the search to a file to see all of its matches; results are partial"
            ));
        }
        notes.extend(files.skipped.message());
        GrepResponse {
            total: (self.mode == Mode::Count)
                .then(|| self.counts.iter().map(|count| count.count).sum()),
            matches: (self.mode == Mode::Matches).then_some(self.matches),
            files: (self.mode == Mode::Files).then_some(self.files),
            counts: (self.mode == Mode::Count).then_some(self.counts),
            backend: "rust",
            timed_out: interrupted,
            partial: interrupted
                || self.limit.is_some()
                || self.per_file_omitted_matches > 0
                || files.skipped.may_hold_matches(),
            visited_entries: files.visited,
            skipped: files.skipped.counts(),
            next,
            message: (!notes.is_empty()).then(|| notes.join("\n")),
        }
    }
}

/// The length of a result in the response.
fn json_len(result: &impl Serialize) -> usize {
    serde_json::to_vec(result).map_or(0, |json| json.len() + 1)
}
