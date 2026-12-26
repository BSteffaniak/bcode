//! Regions of a page that change on their own while the page is open.
//!
//! A page is updated region by region, so that an update never touches what the user is doing in
//! another one. The composer is the reason: no live region contains it.
//!
//! Region identities name the session, so that a late update for a session the page has left finds
//! nothing to replace.

use super::semantic_dom_id;
use crate::context::{HistoryPosition, PresentationContext};
use bcode_session_models::SessionId;
use bcode_session_view_models::SessionViewSnapshot;
use hyperchad::template::{Containers, container};

use super::components::Moved;

/// One replaceable region of a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageRegion {
    /// Native tasks and continuations of the session.
    Lifecycle,
    /// Connection, catalog and session notices.
    Notices,
    /// Title, active work and queue state.
    Overview,
    /// The newest part of the transcript, which follows the session.
    TranscriptTail,
    /// An older part of the transcript, which only this page shows.
    TranscriptWindow,
    /// Pending interactions and permissions.
    Requests,
    /// Confirmation for resuming a queued message.
    ResumeConfirmation,
    /// The composer. Only its user and a successful send change it.
    Composer,
    /// The identity that the next message is sent with.
    ComposerIdentity,
    /// The composer of a session that an external harness manages.
    NativeComposer,
    /// The request that tells the host this page is still open.
    Liveness,
}

impl PageRegion {
    const fn prefix(self) -> &'static str {
        match self {
            Self::Lifecycle => "live-lifecycle",
            Self::Notices => "live-notices",
            Self::Overview => "live-overview",
            Self::TranscriptTail => "live-transcript",
            Self::TranscriptWindow => "history-window",
            Self::Requests => "live-requests",
            Self::ResumeConfirmation => "resume-confirmation",
            Self::Composer => "composer",
            Self::ComposerIdentity => "composer-identity",
            Self::NativeComposer => "native-composer",
            Self::Liveness => "page-liveness",
        }
    }

    /// The identity of this region in a page that shows `session_id`.
    #[must_use]
    pub fn id(self, session_id: Option<SessionId>) -> String {
        session_id.map_or_else(
            || format!("{}-none", self.prefix()),
            |session_id| format!("{}-{session_id}", self.prefix()),
        )
    }

    /// Wrap `content` as this region.
    #[must_use]
    pub fn wrap(self, session_id: Option<SessionId>, content: Containers) -> Containers {
        container! {
            div id=(self.id(session_id)) { (Moved::new(content)) }
        }
    }
}

/// Identity of the region that reports the outcome of the last action.
pub const ACTION_NOTICE_ID: &str = "action-notice";

/// The transcript region that `snapshot` belongs in.
pub(super) const fn transcript_region(snapshot: &SessionViewSnapshot) -> PageRegion {
    if snapshot.transcript.has_newer_history {
        PageRegion::TranscriptWindow
    } else {
        PageRegion::TranscriptTail
    }
}

/// Ask `target` once after `delay_seconds`. The answer replaces the whole element, so the identity
/// differs each time: an element that is replaced early does not ask any more.
fn ask_later(target: &str, delay_seconds: u32) -> Containers {
    container! {
        div id=(semantic_dom_id("ask", &SessionId::new().to_string())) hx-get=(target) hx-trigger=(format!("load delay:{delay_seconds}s")) hx-swap=this { }
    }
}

/// Render the region that keeps the host watching `session_id` while the page is open.
#[must_use]
pub fn liveness_region(
    session_id: SessionId,
    seen_revision: u64,
    delay_seconds: u32,
    context: &impl PresentationContext,
) -> Containers {
    let request = context
        .liveness_target(session_id, seen_revision)
        .map_or_else(Vec::new, |target| ask_later(&target, delay_seconds));
    PageRegion::Liveness.wrap(Some(session_id), request)
}

/// Render the request that refreshes a history window after `delay_seconds`.
#[must_use]
pub fn history_refresh(
    session_id: SessionId,
    position: HistoryPosition,
    seen_revision: u64,
    delay_seconds: u32,
    context: &impl PresentationContext,
) -> Containers {
    context
        .history_refresh_target(session_id, position, seen_revision)
        .map_or_else(Vec::new, |target| ask_later(&target, delay_seconds))
}
