//! Discovery and loading over one kind of session log.

use crate::files::{self, Line};
use crate::{Transcript, timestamp_ms};
use bcode_config::{SessionImportConfig, SessionImportPathMode};
use bcode_session_import::{
    DiscoverImportableSessionsRequest, DiscoverImportableSessionsResponse, ImportFailure,
    ImportSourceInfo, ImportWarning, ImportableSession, ImportableSessionStatus,
    ImportableSessionSummary, ListImportSourcesResponse, LoadImportableSessionRequest,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const TITLE_MAX_CHARS: usize = 120;

/// Resolved configuration of one importer.
#[derive(Debug, Clone)]
pub struct Settings {
    /// Whether this source is on.
    pub enabled: bool,
    /// Directories that hold the source's logs.
    pub roots: Vec<PathBuf>,
}

impl Settings {
    /// Read the importer's current configuration.
    ///
    /// `source` picks whether the source is on, its path mode and its own paths. `default` is
    /// the directory the other agent uses.
    ///
    /// # Errors
    ///
    /// Returns `configuration_unavailable` when the configuration cannot be loaded, so that a
    /// source that may be turned off is not read.
    pub fn load(
        default: Option<PathBuf>,
        source: impl FnOnce(SessionImportConfig) -> (bool, SessionImportPathMode, Vec<PathBuf>),
    ) -> Result<Self, ImportFailure> {
        let config = bcode_config::load_config().map_err(|_| {
            ImportFailure::new(
                "configuration_unavailable",
                "session import configuration is unavailable",
            )
        })?;
        let all_enabled = config.session_import.enabled;
        let (enabled, mode, custom) = source(config.session_import);
        let default = default.into_iter();
        Ok(Self {
            enabled: all_enabled && enabled,
            roots: match mode {
                SessionImportPathMode::DefaultsOnly => default.collect(),
                SessionImportPathMode::CustomOnly => custom,
                SessionImportPathMode::DefaultsAndCustom => default.chain(custom).collect(),
            },
        })
    }
}

/// `subdirectory` of the directory that `variable` names, or of `fallback` in the home directory.
#[must_use]
pub fn agent_directory(variable: &str, fallback: &str, subdirectory: &str) -> Option<PathBuf> {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    set(variable)
        .map(PathBuf::from)
        .or_else(|| set("HOME").map(|home| PathBuf::from(home).join(fallback)))
        .map(|directory| directory.join(subdirectory))
}

/// What discovery learns about a log from the entries it reads.
#[derive(Debug, Clone, Default)]
pub struct Preview {
    /// The source's session identity; the file name is used without it.
    pub session_id: Option<String>,
    /// Title that the user gave the session.
    pub title: Option<String>,
    /// Title that the source made up for the session.
    pub generated_title: Option<String>,
    /// Beginning of the user's first message, the title of an unnamed session.
    pub first_prompt: Option<String>,
    /// Directory the session ran in.
    pub working_directory: Option<String>,
    /// Time of the first entry.
    pub created_at_ms: Option<u64>,
    /// Whether the user or the assistant said anything.
    pub has_conversation: bool,
    /// Whether the log belongs to a subagent, which is not a session of its own.
    pub is_subagent: bool,
}

impl Preview {
    /// Whether the start of the log has told all it can.
    const fn is_complete(&self) -> bool {
        self.is_subagent
            || (self.first_prompt.is_some()
                && self.working_directory.is_some()
                && self.created_at_ms.is_some())
    }

    /// Keep the time of the first entry that has one.
    pub fn created(&mut self, timestamp: Option<&str>) {
        if self.created_at_ms.is_none() {
            self.created_at_ms = timestamp.and_then(timestamp_ms);
        }
    }

    /// Keep the first text the user wrote.
    pub fn prompt(&mut self, text: &str) {
        if self.first_prompt.is_none() && !text.trim().is_empty() {
            self.first_prompt = Some(short_title(text));
        }
    }
}

/// The shape of one agent's session logs.
pub trait SessionLog {
    /// Stable source identity.
    const SOURCE_ID: &'static str;
    /// Name shown to users.
    const DISPLAY_NAME: &'static str;
    /// One line about the source.
    const DESCRIPTION: &'static str;
    /// How many directories below a root the logs lie.
    const DEPTH: usize;

    /// Whether a file name, without its extension, names a session's log.
    fn is_session(stem: &str) -> bool;

    /// Learn from one entry. Called for entries at the start of a log, then at its end.
    fn preview(entry: &Value, preview: &mut Preview);

    /// Start reading one log.
    fn reader() -> impl LogReader;
}

/// Imports the entries of one log.
pub trait LogReader {
    /// Whether [`Self::survey`] must see the whole log before the first entry is read.
    const SURVEYS: bool = false;

    /// Learn how an entry relates to the others. Called for every entry, in order, but only when
    /// [`Self::SURVEYS`] is `true`.
    fn survey(&mut self, _entry: &Value) {}

    /// Import an entry. Called for every entry, in order.
    fn read(&mut self, entry: &Value, transcript: &mut Transcript);
}

fn accepts<S: SessionLog>(path: &Path) -> bool {
    files::log_stem(path).is_some_and(S::is_session)
}

/// The one source that the importer offers.
#[must_use]
pub fn list_sources<S: SessionLog>() -> ListImportSourcesResponse {
    ListImportSourcesResponse {
        sources: vec![ImportSourceInfo {
            source_id: S::SOURCE_ID.to_owned(),
            display_name: S::DISPLAY_NAME.to_owned(),
            description: Some(S::DESCRIPTION.to_owned()),
        }],
    }
}

/// List the sessions below the configured roots, newest first.
///
/// At most [`crate::HEAD_BYTES`] and [`crate::TAIL_BYTES`] of each file are read. A file that
/// cannot be read is left out, and so are subagent logs and logs without a conversation. Of
/// several logs with one session identity the newest is listed. A source that is turned off
/// has no sessions.
///
/// A root that exists but cannot be read is skipped and gets a row with the status
/// `Unavailable`. A missing root gets a row only when the request asks for diagnostics.
///
/// # Errors
///
/// Returns `discover_failed` when a root cannot be read and no other could be, unless the
/// request asks for diagnostics; then only the root's row reports it.
pub fn discover<S: SessionLog>(
    settings: &Settings,
    request: &DiscoverImportableSessionsRequest,
) -> Result<DiscoverImportableSessionsResponse, ImportFailure> {
    let roots = if settings.enabled {
        settings.roots.as_slice()
    } else {
        &[]
    };
    let directory = request
        .working_directory
        .as_deref()
        .map(|directory| (directory, fs::canonicalize(directory).ok()));
    let in_directory = |summary: &ImportableSessionSummary| {
        directory.as_ref().is_none_or(|(plain, resolved)| {
            summary
                .working_directory
                .as_deref()
                .is_some_and(|own| own == *plain || resolved.as_deref() == Some(Path::new(own)))
        })
    };
    let mut sessions = BTreeMap::<String, ImportableSessionSummary>::new();
    let mut diagnostics = Vec::new();
    let mut read_any = false;
    let mut failure = None;
    for root in roots {
        let paths = match files::scan(root, S::DEPTH, &accepts::<S>) {
            Ok(paths) => paths,
            // The other agent is not installed, or has not run yet.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if request.include_diagnostics {
                    diagnostics.push(diagnostic::<S>(root, &error));
                }
                continue;
            }
            Err(error) => {
                diagnostics.push(diagnostic::<S>(root, &error));
                failure = Some(error);
                continue;
            }
        };
        read_any = true;
        for path in paths {
            let Ok(Some(summary)) = summarize::<S>(&path) else {
                continue;
            };
            if in_directory(&summary)
                && sessions
                    .get(&summary.external_session_id)
                    .is_none_or(|known| known.updated_at_ms < summary.updated_at_ms)
            {
                sessions.insert(summary.external_session_id.clone(), summary);
            }
        }
    }
    if let Some(error) = failure
        && !read_any
        && !request.include_diagnostics
    {
        return Err(ImportFailure::new(
            "discover_failed",
            format!("cannot read {} sessions: {error}", S::DISPLAY_NAME),
        ));
    }
    let mut sessions = sessions
        .into_values()
        .chain(diagnostics)
        .collect::<Vec<_>>();
    sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at_ms));
    Ok(DiscoverImportableSessionsResponse { sessions })
}

/// Load one session's log.
///
/// # Errors
///
/// * `unsupported_source` when the request names another source
/// * `source_disabled` when the source is turned off
/// * `outside_source` when the locator is not a session log below a configured root
/// * `not_a_session` when the log holds no conversation, or belongs to a subagent
/// * `session_mismatch` when the log holds another session than the requested one
/// * `load_failed` when the file cannot be read
///
/// Damaged lines do not fail the load; they are counted in the session's warnings.
pub fn load<S: SessionLog>(
    settings: &Settings,
    request: &LoadImportableSessionRequest,
) -> Result<ImportableSession, ImportFailure> {
    if request.source_id != S::SOURCE_ID {
        return Err(ImportFailure::new(
            "unsupported_source",
            "unsupported import source",
        ));
    }
    if !settings.enabled {
        return Err(ImportFailure::new(
            "source_disabled",
            "this import source is disabled",
        ));
    }
    let path = Path::new(&request.locator);
    if !files::is_below(path, &settings.roots, S::DEPTH, &accepts::<S>) {
        return Err(ImportFailure::new(
            "outside_source",
            format!(
                "the file is not a session below a configured {} directory",
                S::DISPLAY_NAME
            ),
        ));
    }
    let failed = |error: io::Error| ImportFailure::new("load_failed", error.to_string());
    let summary = summarize::<S>(path)
        .map_err(failed)?
        .ok_or_else(|| ImportFailure::new("not_a_session", "the file holds no conversation"))?;
    if !request.external_session_id.is_empty()
        && request.external_session_id != summary.external_session_id
    {
        return Err(ImportFailure::new(
            "session_mismatch",
            "the file holds another session",
        ));
    }
    let mut transcript = Transcript::default();
    let mut reader = S::reader();
    // Both passes see the same entries, also when the log grows between them.
    let length = fs::metadata(path).map_err(failed)?.len();
    if surveys(&reader) {
        files::read_lines(path, length, |line| {
            if let Line::Entry(entry) = line {
                reader.survey(&entry);
            }
        })
        .map_err(failed)?;
    }
    files::read_lines(path, length, |line| match line {
        Line::Entry(entry) => reader.read(&entry, &mut transcript),
        Line::Damaged => {
            transcript.count("damaged_lines", "damaged or oversized line(s) skipped");
        }
        Line::Unfinished => transcript.count(
            "unfinished_last_line",
            "unfinished last line skipped; the session may still have been running",
        ),
        Line::Truncated => {
            transcript.count("truncated_log", "unreadable end of the log left out");
        }
    })
    .map_err(failed)?;
    let (events, warnings) = transcript.finish();
    Ok(ImportableSession {
        summary,
        events,
        warnings,
    })
}

const fn surveys<R: LogReader>(_reader: &R) -> bool {
    R::SURVEYS
}

/// Read a log's bounded preview; `None` when it is not a session to list.
fn summarize<S: SessionLog>(path: &Path) -> io::Result<Option<ImportableSessionSummary>> {
    let metadata = fs::metadata(path)?;
    let mut preview = Preview::default();
    let whole = files::read_head(path, |entry| {
        S::preview(entry, &mut preview);
        !preview.is_complete()
    })?;
    if preview.is_subagent || (whole && !preview.has_conversation) {
        return Ok(None);
    }
    if !whole {
        files::read_tail(path, |entry| S::preview(entry, &mut preview))?;
    }
    let Some(external_session_id) = preview
        .session_id
        .filter(|id| !id.trim().is_empty())
        .or_else(|| files::log_stem(path).map(str::to_owned))
    else {
        return Ok(None);
    };
    let directory_name = preview
        .working_directory
        .as_deref()
        .and_then(|directory| Path::new(directory).file_name())
        .map(|name| name.to_string_lossy().into_owned());
    Ok(Some(ImportableSessionSummary {
        source_id: S::SOURCE_ID.to_owned(),
        source_display_name: S::DISPLAY_NAME.to_owned(),
        external_session_id,
        locator: path.to_string_lossy().into_owned(),
        title: preview
            .title
            .or(preview.generated_title)
            .map(|title| short_title(&title))
            .or(preview.first_prompt)
            .or(directory_name),
        working_directory: preview.working_directory,
        created_at_ms: preview.created_at_ms,
        updated_at_ms: metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .and_then(|age| u64::try_from(age.as_millis()).ok()),
        // Counting would mean reading every log completely.
        message_count: None,
        status: ImportableSessionStatus::Available,
        warnings: Vec::new(),
    }))
}

fn diagnostic<S: SessionLog>(root: &Path, error: &io::Error) -> ImportableSessionSummary {
    let (status, code, problem) = if error.kind() == io::ErrorKind::NotFound {
        (
            ImportableSessionStatus::Diagnostic,
            "missing_path",
            "does not exist".to_owned(),
        )
    } else {
        (
            ImportableSessionStatus::Unavailable,
            "scan_failed",
            format!("cannot be read: {error}"),
        )
    };
    let message = format!(
        "{} sessions directory {} {problem}",
        S::DISPLAY_NAME,
        root.display()
    );
    ImportableSessionSummary {
        source_id: S::SOURCE_ID.to_owned(),
        source_display_name: S::DISPLAY_NAME.to_owned(),
        external_session_id: format!("diagnostic:{}", root.display()),
        locator: root.to_string_lossy().into_owned(),
        title: Some(message.clone()),
        working_directory: None,
        created_at_ms: None,
        updated_at_ms: None,
        message_count: None,
        status,
        warnings: vec![ImportWarning::new(code, message)],
    }
}

/// The first line of a text that says something, cut to a title's length.
fn short_title(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let mut title = line.chars().take(TITLE_MAX_CHARS).collect::<String>();
    if line.chars().nth(TITLE_MAX_CHARS).is_some() {
        title.push('…');
    }
    title
}
