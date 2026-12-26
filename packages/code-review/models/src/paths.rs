//! Reviews of code as it is now: path selectors, browse selections, and the path operations
//! behind the path picker, `find_paths`, and uncommitted-change marks.
//!
//! One path syntax is used everywhere (the CLI, the picker's filter, and the assistant's
//! `create_review`):
//!
//! * `path`: a file or a folder, decided by the working tree ([`ParsedSelector::Path`]);
//! * `folder/`: every file under a folder;
//! * a glob such as `src/**/*.rs` (`*`, `?` or `[`; `\` escapes them);
//! * `path:START-END` (or `path:LINE`): lines of one file.
//!
//! Paths are repository-relative and `/`-separated. Parsing is purely syntactic; the service
//! confines paths to the repository.

use crate::{BrowseOptions, BrowseUntracked, PathSelector, ReviewWorktreeFileMarks};
use std::fmt;

/// Files one browse source lists by default before it is cut.
pub const REVIEW_FILES_DEFAULT_MAX_FILES: u32 = 5_000;
/// Upper bound on a configured per-source file limit.
pub const REVIEW_FILES_MAX_FILES_LIMIT: u32 = 100_000;
/// Include (and, separately, exclude) selectors one source may have.
pub const REVIEW_MAX_SELECTORS: usize = 200;
/// Paths the path index holds at most; beyond it the index is marked truncated.
pub const REVIEW_PATH_INDEX_MAX_PATHS: usize = 200_000;
/// Paths one `worktree-marks` request may name.
pub const REVIEW_WORKTREE_MARKS_MAX_PATHS: usize = 100;
/// Files over this size are not marked (`too_large`).
pub const REVIEW_WORKTREE_MARKS_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// Default matches of `paths-find`.
pub const REVIEW_PATHS_FIND_DEFAULT_LIMIT: u32 = 10;
/// Maximum matches of `paths-find`.
pub const REVIEW_PATHS_FIND_MAX_LIMIT: u32 = 50;
/// Diagnostic code: a browse listing was cut to its file limit.
///
/// No operation reports it: a cut listing sets
/// [`ReviewIndexResponse::untruncated_entries`](crate::ReviewIndexResponse::untruncated_entries).
pub const REVIEW_DIAGNOSTIC_LISTING_TRUNCATED: &str = "listing_truncated";

impl PathSelector {
    /// Parse the selector syntax.
    ///
    /// It is `path`, `folder/`, `path:START-END`, `path:LINE`, or a glob: any text with `*`, `?` or
    /// `[`, unless `\` escapes them.
    ///
    /// # Errors
    ///
    /// * [`SelectorError`] for an empty selector, one naming the repository root, or a
    ///   malformed line range.
    pub fn parse(text: &str) -> Result<ParsedSelector, SelectorError> {
        let trimmed = text.trim();
        let stripped = strip_dot_slash(trimmed);
        if stripped.is_empty() || stripped == "." {
            return Err(SelectorError::new(
                text,
                "names the whole repository; review the repository instead",
            ));
        }
        if has_glob_characters(stripped) {
            return Ok(ParsedSelector::Selector(Self::Glob {
                pattern: stripped.to_owned(),
            }));
        }
        let unescaped = unescape(stripped);
        if let Some((path, start, end)) = split_range(&unescaped, text)? {
            return Ok(ParsedSelector::Selector(Self::FileRange {
                path,
                start,
                end,
            }));
        }
        if let Some(folder) = unescaped.strip_suffix('/') {
            let folder = folder.trim_end_matches('/');
            if folder.is_empty() || folder == "." {
                return Err(SelectorError::new(
                    text,
                    "names the whole repository; review the repository instead",
                ));
            }
            return Ok(ParsedSelector::Selector(Self::Folder {
                path: folder.to_owned(),
            }));
        }
        Ok(ParsedSelector::Path(unescaped))
    }

    /// The repository-relative path a file, range, or folder selector names; `None` for a glob.
    #[must_use]
    pub fn path(&self) -> Option<&str> {
        match self {
            Self::File { path } | Self::FileRange { path, .. } | Self::Folder { path } => {
                Some(path)
            }
            Self::Glob { .. } => None,
        }
    }

    /// Whether the selector names one file explicitly (a file or a range).
    #[must_use]
    pub const fn is_explicit_file(&self) -> bool {
        matches!(self, Self::File { .. } | Self::FileRange { .. })
    }

    /// The git pathspec selecting the selector's files, with explicit magic so a path is never
    /// read as a pattern: `:(literal)path`, `:(literal)folder/`, `:(glob)pattern`.
    #[must_use]
    pub fn pathspec(&self) -> String {
        self.pathspec_with("")
    }

    /// The git pathspec excluding the selector's files: `:(exclude,literal)path`,
    /// `:(exclude,literal)folder/`, `:(exclude,glob)pattern`.
    #[must_use]
    pub fn exclude_pathspec(&self) -> String {
        self.pathspec_with("exclude,")
    }

    fn pathspec_with(&self, extra: &str) -> String {
        match self {
            Self::File { path } | Self::FileRange { path, .. } => {
                format!(":({extra}literal){path}")
            }
            Self::Folder { path } => format!(":({extra}literal){path}/"),
            Self::Glob { pattern } => format!(":({extra}glob){pattern}"),
        }
    }
}

/// The selector syntax: `path`, `folder/`, a glob, or `path:START-END`.
impl fmt::Display for PathSelector {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File { path } => formatter.write_str(&escape(path)),
            Self::FileRange { path, start, end } => {
                write!(formatter, "{}:{start}-{end}", escape(path))
            }
            Self::Folder { path } => write!(formatter, "{}/", escape(path)),
            Self::Glob { pattern } => formatter.write_str(pattern),
        }
    }
}

/// A parsed selector: a complete [`PathSelector`], or a plain path that is a file or a folder
/// depending on the working tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedSelector {
    /// Fully determined by the syntax.
    Selector(PathSelector),
    /// A plain path: a [`PathSelector::File`] or a [`PathSelector::Folder`], by what it is.
    Path(String),
}

impl ParsedSelector {
    /// The selector, deciding a plain path with `is_dir` (whether the path is a folder).
    #[must_use]
    pub fn classify(self, is_dir: impl FnOnce(&str) -> bool) -> PathSelector {
        match self {
            Self::Selector(selector) => selector,
            Self::Path(path) if is_dir(&path) => PathSelector::Folder { path },
            Self::Path(path) => PathSelector::File { path },
        }
    }
}

/// A selector string that does not parse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectorError {
    /// The selector as written.
    pub selector: String,
    /// What is wrong with it.
    pub reason: String,
}

impl SelectorError {
    fn new(selector: &str, reason: &str) -> Self {
        Self {
            selector: selector.to_owned(),
            reason: reason.to_owned(),
        }
    }
}

impl fmt::Display for SelectorError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:?}: {}", self.selector, self.reason)
    }
}

impl std::error::Error for SelectorError {}

/// `text` without leading `./` segments.
fn strip_dot_slash(mut text: &str) -> &str {
    while let Some(rest) = text.strip_prefix("./") {
        text = rest.trim_start_matches('/');
    }
    text
}

/// Whether `text` has an unescaped `*`, `?` or `[`.
fn has_glob_characters(text: &str) -> bool {
    let mut escaped = false;
    for character in text.chars() {
        if escaped {
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if matches!(character, '*' | '?' | '[') {
            return true;
        }
    }
    false
}

/// `text` with `\` escapes removed.
fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut escaped = false;
    for character in text.chars() {
        if escaped || character != '\\' {
            out.push(character);
            escaped = false;
        } else {
            escaped = true;
        }
    }
    out
}

/// `path` with its glob characters and backslashes escaped, so they are read literally. A
/// trailing `:N` is not escaped, so such a path parses back as a line range.
fn escape(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for character in path.chars() {
        if matches!(character, '*' | '?' | '[' | '\\') {
            out.push('\\');
        }
        out.push(character);
    }
    out
}

/// A trailing `:N-M` or `:N` range: the path and the ordered lines.
fn split_range(text: &str, original: &str) -> Result<Option<(String, u32, u32)>, SelectorError> {
    let Some((path, range)) = text.rsplit_once(':') else {
        return Ok(None);
    };
    if range.is_empty() || !range.chars().all(|c| c.is_ascii_digit() || c == '-') {
        return Ok(None);
    }
    let parse = |value: &str| {
        value
            .parse::<u32>()
            .ok()
            .filter(|line| *line >= 1)
            .ok_or_else(|| SelectorError::new(original, "line numbers start at 1"))
    };
    let (start, end) = if let Some((start, end)) = range.split_once('-') {
        (parse(start)?, parse(end)?)
    } else {
        let line = parse(range)?;
        (line, line)
    };
    if path.is_empty() || path.ends_with('/') {
        return Err(SelectorError::new(original, "a line range needs a file"));
    }
    Ok(Some((path.to_owned(), start.min(end), start.max(end))))
}

impl BrowseUntracked {
    /// The listing for an ignored-files toggle.
    #[must_use]
    pub const fn with_ignored(include_ignored: bool) -> Self {
        if include_ignored {
            Self::All
        } else {
            Self::Unignored
        }
    }
}

impl BrowseOptions {
    /// Whether every option has its default.
    #[must_use]
    pub const fn is_default(&self) -> bool {
        !self.include_ignored && self.max_files.is_none()
    }

    /// The effective file limit.
    #[must_use]
    pub fn max_files(&self) -> u32 {
        self.max_files
            .unwrap_or(REVIEW_FILES_DEFAULT_MAX_FILES)
            .clamp(1, REVIEW_FILES_MAX_FILES_LIMIT)
    }
}

/// The message for a browse listing cut to its file limit.
#[must_use]
pub fn listing_truncated_message(label: &str, total: u32, shown: u32) -> String {
    format!(
        "{label} resolves to {total} files; showing the first {shown} (files.max_files). \
         Choose narrower folders or raise the limit."
    )
}

impl ReviewWorktreeFileMarks {
    /// Whether the file changed since `HEAD`: new, renamed, binary content, or marked lines.
    /// `false` for [`Self::missing`] and [`Self::too_large`] files, which are not compared.
    #[must_use]
    pub const fn is_changed(&self) -> bool {
        self.untracked
            || self.binary
            || self.renamed_from.is_some()
            || !self.added.is_empty()
            || !self.removed.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BrowseSelection;

    fn parse(text: &str) -> ParsedSelector {
        PathSelector::parse(text).expect("parses")
    }

    fn selector(text: &str) -> PathSelector {
        match parse(text) {
            ParsedSelector::Selector(selector) => selector,
            ParsedSelector::Path(path) => panic!("{text} is a plain path {path}"),
        }
    }

    #[test]
    fn selector_syntax_parses_files_folders_globs_and_ranges() {
        assert_eq!(
            parse("src/lib.rs"),
            ParsedSelector::Path("src/lib.rs".into())
        );
        assert_eq!(
            parse("./src/lib.rs"),
            ParsedSelector::Path("src/lib.rs".into())
        );
        assert_eq!(
            selector("examples/hello-plugin/"),
            PathSelector::Folder {
                path: "examples/hello-plugin".into()
            }
        );
        assert_eq!(
            selector("src/**/*.rs"),
            PathSelector::Glob {
                pattern: "src/**/*.rs".into()
            }
        );
        assert_eq!(
            selector("src/lib.rs:40-10"),
            PathSelector::FileRange {
                path: "src/lib.rs".into(),
                start: 10,
                end: 40
            }
        );
        assert_eq!(
            selector("src/lib.rs:7"),
            PathSelector::FileRange {
                path: "src/lib.rs".into(),
                start: 7,
                end: 7
            }
        );
        // A colon not followed by a range is part of the name.
        assert_eq!(parse("a:b.txt"), ParsedSelector::Path("a:b.txt".into()));
        // Escaped glob characters are literal.
        assert_eq!(
            parse(r"a/\[x\].txt"),
            ParsedSelector::Path("a/[x].txt".into())
        );
        assert!(PathSelector::parse("src/lib.rs:0-3").is_err());
        assert!(PathSelector::parse("src/:1-2").is_err());
        assert!(PathSelector::parse("").is_err());
        assert!(PathSelector::parse("./").is_err());
        assert!(PathSelector::parse(".").is_err());
    }

    #[test]
    fn selectors_print_back_in_the_syntax_and_map_to_literal_or_glob_pathspecs() {
        for text in [
            "src/lib.rs",
            "examples/hello-plugin/",
            "src/**/*.rs",
            "src/lib.rs:10-40",
            r"a/\[x].txt",
        ] {
            let parsed = parse(text).classify(|path| path.ends_with('/'));
            assert_eq!(parsed.to_string(), text);
        }
        let folder = PathSelector::Folder { path: "a/b".into() };
        assert_eq!(folder.pathspec(), ":(literal)a/b/");
        assert_eq!(folder.exclude_pathspec(), ":(exclude,literal)a/b/");
        let file = parse(r"a/\[x].txt").classify(|_| false);
        assert_eq!(
            file,
            PathSelector::File {
                path: "a/[x].txt".into()
            }
        );
        assert_eq!(file.pathspec(), ":(literal)a/[x].txt");
        assert_eq!(
            PathSelector::Glob {
                pattern: "*.rs".into()
            }
            .pathspec(),
            ":(glob)*.rs"
        );
    }

    #[test]
    fn a_plain_path_is_classified_by_the_working_tree() {
        assert_eq!(
            parse("examples").classify(|_| true),
            PathSelector::Folder {
                path: "examples".into()
            }
        );
        assert_eq!(
            parse("README.md").classify(|_| false),
            PathSelector::File {
                path: "README.md".into()
            }
        );
    }

    #[test]
    fn selections_and_options_default_for_older_payloads() {
        let selection: BrowseSelection = serde_json::from_str("{}").expect("selection");
        assert_eq!(selection.untracked, BrowseUntracked::Tracked);
        assert_eq!(selection.max_files, REVIEW_FILES_DEFAULT_MAX_FILES);
        let options = BrowseOptions::default();
        assert!(options.is_default());
        assert_eq!(options.max_files(), REVIEW_FILES_DEFAULT_MAX_FILES);
        let json = serde_json::to_value(PathSelector::Folder { path: "a".into() }).expect("json");
        assert_eq!(json, serde_json::json!({"kind": "folder", "path": "a"}));
    }
}
