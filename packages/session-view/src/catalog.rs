//! What every session list says about a session, and the rules for asking and for starting one.
//!
//! Frontends lay the rows out themselves. Discovery, bounds and ownership stay with the daemon.

use bcode_session_models::{
    SessionActivity, SessionActivityState, SessionCatalogQuery, SessionOriginFilter, SessionSummary,
};
use std::path::{Path, PathBuf};

/// Filter prefix that selects sessions by the application that created them.
const ORIGIN_FILTER_PREFIX: &str = "origin:";

/// The title of `session` with the application or import that it comes from.
#[must_use]
pub fn session_label(session: &SessionSummary) -> String {
    let name = session.display_title();
    let name = session.import.as_ref().map_or_else(
        || name.to_owned(),
        |import| {
            if import.imported_at_ms == 0 {
                format!("[{} import] {name}", import.source_id)
            } else {
                format!("[{}] {name}", import.source_id)
            }
        },
    );
    match &session.origin {
        Some(origin) => format!("[{}] {name}", origin.label()),
        None => name,
    }
}

/// Render the owning state location for a session, when aggregated discovery spans more
/// than one location.
///
/// The primary location is not labeled, because labeling every row would be noise in the
/// common single-location case. Ambiguity is always labeled: a session claimed by more than
/// one location cannot be opened until explicit maintenance resolves the conflict, so the
/// list must say so rather than silently offering one claim.
// Repository policy avoids redundant #[must_use] on Option-returning APIs.
#[allow(clippy::must_use_candidate)]
pub fn session_location_label(session: &SessionSummary) -> Option<String> {
    let location = session.location.as_ref()?;
    if location.ambiguous {
        return Some("(ambiguous location — needs maintenance)".to_owned());
    }
    if location.primary {
        return None;
    }
    Some(format!(
        "({})",
        location
            .profile
            .clone()
            .unwrap_or_else(|| location.location_id.clone())
    ))
}

/// Split filter text into an origin filter (`origin:<app id>`) and free text.
///
/// The remaining words are the catalog text query. An `origin:` token without a value is
/// ignored rather than matching nothing.
#[must_use]
pub fn catalog_query_from_filter(filter: &str) -> SessionCatalogQuery {
    let (origin, text) = split_origin_filter(filter);
    SessionCatalogQuery {
        text: Some(text),
        origin: origin.map(SessionOriginFilter::app),
    }
}

/// The application id and the free text of a filter, see [`catalog_query_from_filter`].
#[must_use]
pub fn split_origin_filter(filter: &str) -> (Option<String>, String) {
    let mut origin = None;
    let mut words = Vec::new();
    for word in filter.split_whitespace() {
        match word.strip_prefix(ORIGIN_FILTER_PREFIX) {
            Some(app_id) if !app_id.is_empty() => origin = Some(app_id.to_ascii_lowercase()),
            Some(_) => {}
            None => words.push(word),
        }
    }
    (origin, words.join(" "))
}

/// What a session does now, in one word for a list. Other states are not worth a mark there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionListState {
    /// It waits for a permission or an answer, whatever else it does.
    Waiting,
    /// It works, or is about to.
    Running,
}

/// The mark of a session with this activity, if it needs one.
// Repository policy avoids redundant #[must_use] on Option-returning APIs.
#[allow(clippy::must_use_candidate)]
pub fn session_list_state(activity: &SessionActivity) -> Option<SessionListState> {
    if activity.states.iter().any(|state| {
        matches!(
            state,
            SessionActivityState::PermissionWait | SessionActivityState::InputWait
        )
    }) {
        return Some(SessionListState::Waiting);
    }
    crate::child_activity::has_active_evidence(activity).then_some(SessionListState::Running)
}

/// The existing directory that `value`, as the user typed it, names for a session.
///
/// A relative path starts at `base`.
///
/// # Errors
///
/// Returns a message for the user when `value` is blank or does not name an accessible directory.
pub fn resolve_session_directory(base: &Path, value: &str) -> Result<PathBuf, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("A working directory is required".to_owned());
    }
    // An absolute path replaces the base.
    let resolved = base.join(value);
    let metadata = std::fs::metadata(&resolved)
        .map_err(|error| format!("Directory is not accessible: {error}"))?;
    if !metadata.is_dir() {
        return Err("Path exists but is not a directory".to_owned());
    }
    std::fs::canonicalize(&resolved)
        .map_err(|error| format!("Directory is not accessible: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_session_models::SessionId;

    fn state(states: &[SessionActivityState]) -> Option<SessionListState> {
        session_list_state(&SessionActivity {
            session_id: SessionId::new(),
            parent_id: None,
            states: states.to_vec(),
            evidence: None,
        })
    }

    #[test]
    fn a_session_that_waits_says_so_even_while_it_runs() {
        use SessionActivityState as State;
        for waiting in [State::PermissionWait, State::InputWait] {
            assert_eq!(
                state(&[State::Running, waiting]),
                Some(SessionListState::Waiting)
            );
        }
        for running in [State::Running, State::Queued] {
            assert_eq!(state(&[running]), Some(SessionListState::Running));
        }
        for quiet in [State::Idle, State::Settled, State::Failed, State::Unknown] {
            assert_eq!(state(&[quiet]), None);
        }
    }

    #[test]
    fn a_session_directory_exists_and_may_be_relative() {
        let root = tempfile::tempdir().expect("temporary directory");
        let child = root.path().join("child");
        std::fs::create_dir(&child).expect("child directory");
        std::fs::write(root.path().join("file"), "").expect("file");
        let child = std::fs::canonicalize(child).expect("canonical child");
        for value in ["child", " child ", &child.to_string_lossy()] {
            assert_eq!(
                resolve_session_directory(root.path(), value).as_ref(),
                Ok(&child)
            );
        }
        for value in ["", "  ", "missing", "file"] {
            assert!(
                resolve_session_directory(root.path(), value).is_err(),
                "{value:?}"
            );
        }
    }
}
