//! The user-scoped instructions file, for Bcode's own agents and for managed harnesses.
//!
//! `AGENTS.md` in the Bcode configuration directory holds facts about the user's own environment
//! that apply in every repository, such as intentionally configured global Git hooks. It is
//! loaded with bounded, fail-closed reads, labeled as user instructions, and appended to the
//! stable part of the system prompt so provider prompt caches stay valid while the file is
//! unchanged. The file is the user's own, so it may be a symlink to anywhere (such as a
//! home-manager link into the Nix store). Managed harnesses do not use that system prompt; they
//! receive the same file in the context Bcode gives them ([`for_harness`]).
//!
//! When the file exists but cannot be loaded, the daemon logs a warning and the session shows a
//! one-line presentation-only note. The note is excluded from model context and never enters the
//! system prompt, and each session sees it once per distinct failure.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use bcode_project_instructions::{
    DEFAULT_MAX_INSTRUCTION_BYTES, ProjectInstructionError, USER_INSTRUCTIONS_FILE_NAME,
    load_user_instructions,
};
use bcode_session_models::SessionId;

use crate::ServerState;

/// Heading and framing for the user instructions block.
const USER_INSTRUCTIONS_PREAMBLE: &str = "User instructions:\n\nThe following instructions come from the user's own Bcode instructions file (AGENTS.md in the Bcode configuration directory). They describe the user's personal environment and preferences and apply in every repository. Behavior they describe is intended by the user. Follow them alongside repository instructions: repository instructions take precedence for repository-specific conventions, while user instructions describe the user's environment and personal preferences.";
/// Source of the load-failure note in session history.
const NOTICE_SOURCE_ID: &str = "bcode.user-instructions";
/// Identifier of the load-failure note in session history.
const NOTICE_ID: &str = "user-instructions-load";
/// The load-failure note of the user instructions file.
const NOTICE: NoticeKind = NoticeKind {
    source_id: NOTICE_SOURCE_ID,
    note_id: NOTICE_ID,
};
/// Room kept for the marker that says how much was left out.
const MAX_MARKER_CHARS: usize = 80;
/// Most sessions whose last notice is remembered before the memory is reset.
const MAX_REMEMBERED_SESSIONS: usize = 1024;

/// Last notice of each kind shown per session, so a failure is reported once, not every turn.
static NOTIFIED: Mutex<BTreeMap<(SessionId, NoticeKind), String>> = Mutex::new(BTreeMap::new());

/// Identity of a note in session history about instructions that were left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct NoticeKind {
    pub source_id: &'static str,
    pub note_id: &'static str,
}

/// The Bcode configuration directory holding the user instructions file.
///
/// Tests never read the developer's real configuration directory.
pub fn config_dir() -> Option<PathBuf> {
    if cfg!(test) {
        None
    } else {
        Some(bcode_config::default_config_dir())
    }
}

/// Append the user instructions block to the stable system prompt, and when the file exists but
/// cannot be loaded, show the session a note about it (only when `notify`).
pub async fn apply(
    state: &ServerState,
    session_id: SessionId,
    stable: String,
    config: &bcode_config::SystemPromptConfig,
    config_dir: Option<&Path>,
    notify: bool,
) -> String {
    let (stable, notice) = append(stable, config, config_dir);
    if notify {
        show_notice(state, session_id, NOTICE, notice).await;
    }
    stable
}

/// The user instructions block for a managed harness in at most `max_chars` characters and
/// `max_bytes` bytes. A longer file is shortened with a visible marker. The session is told when
/// the file could not be loaded or did not fit.
pub async fn for_harness(
    state: &ServerState,
    session_id: SessionId,
    config_dir: &Path,
    max_chars: usize,
    max_bytes: usize,
) -> Option<String> {
    let (section, notice) = match read(config_dir) {
        Ok(None) => (None, None),
        Ok(Some(content)) => harness_section(&content, max_chars, max_bytes),
        Err(notice) => (None, Some(notice)),
    };
    show_notice(state, session_id, NOTICE, notice).await;
    section
}

/// The block for `content` within both limits, and what to tell the user when some of it was
/// left out.
fn harness_section(
    content: &str,
    max_chars: usize,
    max_bytes: usize,
) -> (Option<String>, Option<String>) {
    if content.is_empty() {
        return (None, None);
    }
    let whole = format!("{USER_INSTRUCTIONS_PREAMBLE}\n\n{content}");
    if whole.chars().count() <= max_chars && whole.len() <= max_bytes {
        return (Some(whole), None);
    }
    let around = USER_INSTRUCTIONS_PREAMBLE.len() + 2 + MAX_MARKER_CHARS;
    let mut bytes = max_bytes.saturating_sub(around);
    let kept = content
        .chars()
        .take(max_chars.saturating_sub(around))
        .take_while(|character| {
            let fits = character.len_utf8() <= bytes;
            bytes = bytes.saturating_sub(character.len_utf8());
            fits
        })
        .count();
    let total = content.chars().count();
    let notice = format!(
        "Only {kept} of the {total} characters of your user instructions fit in this agent's context. Raise harness.context.max_chars to give it more."
    );
    let section = (kept > 0).then(|| {
        format!(
            "{USER_INSTRUCTIONS_PREAMBLE}\n\n{}",
            truncate(content, kept)
        )
    });
    (section, Some(notice))
}

/// Show the session a notice it has not just seen.
pub async fn show_notice(
    state: &ServerState,
    session_id: SessionId,
    kind: NoticeKind,
    notice: Option<String>,
) {
    if let Some(text) = first_notice((session_id, kind), notice)
        && let Err(error) = crate::session_operations::append_presentation_note(
            state,
            session_id,
            kind.source_id.to_owned(),
            kind.note_id.to_owned(),
            text,
            bcode_command::CommandTextFormat::PlainText,
        )
        .await
    {
        tracing::warn!(%error, "instructions notice was not recorded");
    }
}

/// The notice to show when it differs from the one of its kind that this session last saw; a
/// successful load forgets it so a later failure is reported again.
fn first_notice(shown: (SessionId, NoticeKind), notice: Option<String>) -> Option<String> {
    let mut notified = NOTIFIED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(notice) = notice else {
        notified.remove(&shown);
        return None;
    };
    if notified.get(&shown) == Some(&notice) {
        return None;
    }
    if notified.len() >= MAX_REMEMBERED_SESSIONS {
        notified.clear();
    }
    notified.insert(shown, notice.clone());
    drop(notified);
    Some(notice)
}

/// Append the user instructions block to the stable system prompt when enabled and present,
/// returning the load-failure notice when the file exists but cannot be loaded.
fn append(
    mut stable: String,
    config: &bcode_config::SystemPromptConfig,
    config_dir: Option<&Path>,
) -> (String, Option<String>) {
    let (section, notice) = section(config, config_dir);
    if let Some(section) = section {
        if !stable.is_empty() {
            stable.push_str("\n\n");
        }
        stable.push_str(&section);
    }
    (stable, notice)
}

/// The formatted user instructions block, or `None` when disabled, absent, or unreadable, and
/// the failure notice in the unreadable case.
fn section(
    config: &bcode_config::SystemPromptConfig,
    config_dir: Option<&Path>,
) -> (Option<String>, Option<String>) {
    if !config.sections.user_instructions {
        return (None, None);
    }
    let Some(config_dir) = config_dir else {
        return (None, None);
    };
    let content = match read(config_dir) {
        Ok(Some(content)) => content,
        Ok(None) => return (None, None),
        Err(notice) => return (None, Some(notice)),
    };
    let content = match config.user_instructions_max_chars {
        Some(max) => truncate(&content, max.get()),
        None => content,
    };
    (
        Some(format!("{USER_INSTRUCTIONS_PREAMBLE}\n\n{content}")),
        None,
    )
}

/// The file's trimmed text, nothing when there is no file, or the notice for one that cannot be
/// loaded.
fn read(config_dir: &Path) -> Result<Option<String>, String> {
    match load_user_instructions(config_dir, DEFAULT_MAX_INSTRUCTION_BYTES) {
        Ok(file) => Ok(file.map(|file| file.content.trim().to_owned())),
        Err(error) => {
            tracing::warn!(%error, "user instructions file was not loaded");
            Err(failure_notice(config_dir, &error))
        }
    }
}

/// One secret-safe line naming the file and why it was left out. I/O failures report only
/// their kind.
fn failure_notice(config_dir: &Path, error: &ProjectInstructionError) -> String {
    let path = config_dir.join(USER_INSTRUCTIONS_FILE_NAME);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let shown = home
        .as_deref()
        .and_then(|home| path.strip_prefix(home).ok())
        .map_or_else(
            || path.display().to_string(),
            |relative| format!("~/{}", relative.display()),
        );
    format!(
        "User instructions at {} were not loaded: {}.",
        printable(&shown),
        failure_reason(error)
    )
}

/// Why an instruction file was left out, without its content.
pub fn failure_reason(error: &ProjectInstructionError) -> String {
    match error {
        ProjectInstructionError::Oversized { limit, .. } => {
            format!("it is larger than {limit} bytes")
        }
        ProjectInstructionError::InvalidEncoding(_) => "it is not valid UTF-8".to_owned(),
        ProjectInstructionError::AmbiguousPath => "it is not a regular file".to_owned(),
        ProjectInstructionError::SymlinkEscape(_) => "it is a symbolic link".to_owned(),
        ProjectInstructionError::Io { source, .. } => {
            format!("it could not be read ({})", source.kind())
        }
        ProjectInstructionError::OutsideRepository => "it lies outside the repository".to_owned(),
    }
}

/// `path` on one line, with control characters replaced.
pub fn printable(path: &str) -> String {
    path.chars()
        .map(|character| {
            if character.is_control() {
                '?'
            } else {
                character
            }
        })
        .collect()
}

fn truncate(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_owned();
    }
    let mut truncated = text.chars().take(max_chars).collect::<String>();
    let _ = write!(
        truncated,
        "\n[User instructions truncated: omitted {} characters]",
        total - max_chars
    );
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_session_models::SessionEventKind;
    use std::fs;

    fn config() -> bcode_config::SystemPromptConfig {
        bcode_config::SystemPromptConfig::default()
    }

    fn stable(config: &bcode_config::SystemPromptConfig, dir: Option<&Path>) -> String {
        append("Base".to_owned(), config, dir).0
    }

    #[test]
    fn present_instructions_are_labeled_and_appended_to_the_stable_prompt() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(USER_INSTRUCTIONS_FILE_NAME),
            "My post-commit hook re-dates commits on purpose.\n",
        )
        .unwrap();
        let (prompt, notice) = append("Base".to_owned(), &config(), Some(dir.path()));
        assert_eq!(
            prompt,
            format!(
                "Base\n\n{USER_INSTRUCTIONS_PREAMBLE}\n\nMy post-commit hook re-dates commits on purpose."
            )
        );
        assert!(prompt.contains("repository instructions take precedence"));
        assert_eq!(notice, None);
        // Unchanged content yields an identical stable prompt.
        assert_eq!(prompt, stable(&config(), Some(dir.path())));
    }

    #[test]
    fn absent_disabled_or_unconfigured_instructions_leave_the_prompt_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            append("Base".to_owned(), &config(), Some(dir.path())),
            ("Base".to_owned(), None)
        );
        assert_eq!(
            append("Base".to_owned(), &config(), None),
            ("Base".to_owned(), None)
        );
        fs::write(dir.path().join(USER_INSTRUCTIONS_FILE_NAME), "facts").unwrap();
        let mut disabled = config();
        disabled.sections.user_instructions = false;
        assert_eq!(
            append("Base".to_owned(), &disabled, Some(dir.path())),
            ("Base".to_owned(), None)
        );
        // Disabled loading never reports a failing file either.
        fs::write(dir.path().join(USER_INSTRUCTIONS_FILE_NAME), [0xff]).unwrap();
        assert_eq!(
            append("Base".to_owned(), &disabled, Some(dir.path())),
            ("Base".to_owned(), None)
        );
    }

    #[test]
    fn configured_limit_truncates_with_a_visible_marker() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(USER_INSTRUCTIONS_FILE_NAME),
            "日本語のテキスト",
        )
        .unwrap();
        let mut limited = config();
        limited.user_instructions_max_chars = std::num::NonZeroUsize::new(3);
        let prompt = append(String::new(), &limited, Some(dir.path())).0;
        assert!(
            prompt.ends_with("\n\n日本語\n[User instructions truncated: omitted 5 characters]"),
            "{prompt}"
        );
    }

    #[test]
    fn failing_files_are_left_out_of_the_prompt_with_a_one_line_notice() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(USER_INSTRUCTIONS_FILE_NAME);
        let oversized = usize::try_from(DEFAULT_MAX_INSTRUCTION_BYTES).unwrap() + 1;
        fs::write(&path, "x".repeat(oversized)).unwrap();
        let (prompt, notice) = append("Base".to_owned(), &config(), Some(dir.path()));
        assert_eq!(prompt, "Base");
        assert_eq!(
            notice.unwrap(),
            format!(
                "User instructions at {} were not loaded: it is larger than {DEFAULT_MAX_INSTRUCTION_BYTES} bytes.",
                path.display()
            )
        );
        fs::write(&path, [0xff, 0xfe]).unwrap();
        let (prompt, notice) = append("Base".to_owned(), &config(), Some(dir.path()));
        assert_eq!(prompt, "Base");
        assert!(notice.unwrap().ends_with(": it is not valid UTF-8."));
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        let notice = append("Base".to_owned(), &config(), Some(dir.path()))
            .1
            .unwrap();
        assert!(notice.ends_with(": it is not a regular file."), "{notice}");
        assert!(!notice.contains('\n'));
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_outside_the_config_directory_are_followed() {
        let dir = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        fs::write(store.path().join("agents"), "from the store").unwrap();
        std::os::unix::fs::symlink(
            store.path().join("agents"),
            dir.path().join(USER_INSTRUCTIONS_FILE_NAME),
        )
        .unwrap();
        assert!(stable(&config(), Some(dir.path())).ends_with("\n\nfrom the store"));
    }

    #[test]
    fn a_harness_gets_the_whole_file_or_as_much_as_fits() {
        let content = "日本語".repeat(400);
        let (whole, notice) = harness_section(&content, 16_000, 65_536);
        assert_eq!(
            whole,
            Some(format!("{USER_INSTRUCTIONS_PREAMBLE}\n\n{content}"))
        );
        assert_eq!(notice, None);
        for (chars, bytes) in [(1_200, 65_536), (16_000, 2_000)] {
            let (part, notice) = harness_section(&content, chars, bytes);
            let part = part.expect("some of it fits");
            assert!(part.chars().count() <= chars && part.len() <= bytes);
            assert!(part.contains("\n[User instructions truncated: omitted "));
            assert!(notice.expect("the user is told").starts_with("Only "));
        }
        let (none, notice) = harness_section(&content, 100, 65_536);
        assert_eq!(none, None);
        assert!(
            notice
                .expect("the user is told")
                .starts_with("Only 0 of the 1200 ")
        );
        assert_eq!(harness_section("", 100, 100), (None, None));
    }

    fn notes(history: &[bcode_session_models::SessionEvent]) -> Vec<String> {
        history
            .iter()
            .filter_map(|event| match &event.kind {
                SessionEventKind::PluginStatusNote {
                    plugin_id,
                    note_id,
                    text,
                    ..
                } if plugin_id == NOTICE_SOURCE_ID && note_id == NOTICE_ID => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_failing_file_is_reported_to_the_session_once_per_distinct_failure() {
        let root = tempfile::tempdir().unwrap();
        let sessions = crate::SessionManager::default();
        let session = sessions
            .create_session(None, root.path().to_path_buf())
            .await
            .unwrap();
        let state = crate::tests::test_server_state(sessions);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(USER_INSTRUCTIONS_FILE_NAME);
        fs::write(&path, [0xff]).unwrap();
        let config = config();
        let turn = |notify| {
            apply(
                &state,
                session.id,
                "Base".to_owned(),
                &config,
                Some(dir.path()),
                notify,
            )
        };
        // Projection-only preparation never records notes.
        assert_eq!(turn(false).await, "Base");
        assert_eq!(turn(true).await, "Base");
        assert_eq!(turn(true).await, "Base");
        fs::write(
            &path,
            "x".repeat(usize::try_from(DEFAULT_MAX_INSTRUCTION_BYTES).unwrap() + 1),
        )
        .unwrap();
        assert_eq!(turn(true).await, "Base");
        fs::write(&path, "fixed").unwrap();
        let fixed = turn(true).await;
        fs::write(&path, [0xff]).unwrap();
        assert_eq!(turn(true).await, "Base");
        let history = state.sessions.session_history(session.id).await.unwrap();
        drop(state);
        let recorded = notes(&history);
        assert!(fixed.ends_with("\n\nfixed"));
        assert_eq!(recorded.len(), 3, "{recorded:?}");
        assert!(recorded[0].ends_with(": it is not valid UTF-8."));
        assert!(recorded[1].contains(": it is larger than "));
        assert!(recorded[2].ends_with(": it is not valid UTF-8."));
        // The note never reaches model context.
        assert!(
            history
                .iter()
                .filter(|event| matches!(event.kind, SessionEventKind::PluginStatusNote { .. }))
                .all(|event| crate::non_tool_session_event_to_model_message(event).is_none())
        );
    }
}
