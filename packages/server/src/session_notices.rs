//! Notes that tell a session of a problem with its configuration.
//!
//! A note stays in the session's history but never reaches model context. A problem that lasts is
//! told once, not at every turn. What was told is remembered in memory only, so a session may be
//! told again after the daemon restarts.

use std::collections::BTreeMap;
use std::sync::Mutex;

use bcode_session_models::SessionId;

use crate::ServerState;

/// Identity of a note in session history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct NoticeKind {
    pub source_id: &'static str,
    pub note_id: &'static str,
}

/// The note about the permission configuration.
const PERMISSIONS: NoticeKind = NoticeKind {
    source_id: "bcode.permissions",
    note_id: "permissions-load",
};
/// Most notes that are remembered before the memory is reset.
const MAX_REMEMBERED: usize = 1024;

/// The last notice of each kind per session.
static SHOWN: Mutex<BTreeMap<(SessionId, NoticeKind), String>> = Mutex::new(BTreeMap::new());

/// Show the session a notice that it has not just seen.
pub async fn show(
    state: &ServerState,
    session_id: SessionId,
    kind: NoticeKind,
    notice: Option<String>,
) {
    if let Some(text) = first((session_id, kind), notice)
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
        tracing::warn!(%error, note_id = kind.note_id, "session notice was not recorded");
    }
}

/// Tell the session that its permission configuration cannot be read, as the policy's answer
/// about a call says.
pub async fn show_permission_problem(
    state: &ServerState,
    session_id: SessionId,
    problem: Option<&str>,
) {
    let notice = problem.map(|problem| {
        let mut problem = problem
            .chars()
            .map(|character| {
                if character.is_control() {
                    '?'
                } else {
                    character
                }
            })
            .take(2_000)
            .collect::<String>();
        if let Some(first) = problem.get_mut(..1) {
            first.make_ascii_uppercase();
        }
        format!(
            "{problem}. Until it is corrected, the rules that can be read stay in force, and \
             everything else that changes something asks first. When a whole file cannot be read, \
             or the entry is about reading, external directories or tools, reading asks too."
        )
    });
    show(state, session_id, PERMISSIONS, notice).await;
}

/// The notice when it differs from the one of its kind that this session last saw. Without a
/// problem that one is forgotten, so that a later problem is shown again.
fn first(key: (SessionId, NoticeKind), notice: Option<String>) -> Option<String> {
    let mut shown = SHOWN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(notice) = notice else {
        shown.remove(&key);
        return None;
    };
    if shown.get(&key) == Some(&notice) {
        return None;
    }
    if shown.len() >= MAX_REMEMBERED {
        shown.clear();
    }
    shown.insert(key, notice.clone());
    drop(shown);
    Some(notice)
}
