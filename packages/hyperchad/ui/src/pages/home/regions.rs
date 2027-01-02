//! Regions of a page that change on their own while the page is open.
//!
//! A page is updated region by region, so that an update never touches what the user is doing in
//! another one. The composer is the reason: no live region contains it.
//!
//! Region identities name the session, so that a late update for a session the page has left finds
//! nothing to replace.
//!
//! People also type in the regions of pending requests. Their content therefore has an identity of
//! its own, which names what it shows: an answer for a page that shows something older finds
//! nothing to replace once a newer update has arrived.

use super::{content_hash, semantic_dom_id};
use crate::context::{HistoryPosition, PresentationContext, SeenState, ShownRequests};
use bcode_session_models::SessionId;
use bcode_session_view_models::{
    InteractionViewState, InteractionViewSummary, SessionViewSnapshot,
};
use hyperchad::template::{Containers, container};
use hyperchad::transformer::{Container, Element};
use std::collections::BTreeMap;

use super::components::Moved;
use super::interactions::QUESTION_KIND;

/// One replaceable region of a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageRegion {
    /// Native tasks and continuations of the session.
    Lifecycle,
    /// Connection, catalog and session notices.
    Notices,
    /// Title, active work and queue state.
    Overview,
    /// Model, agent, effort, rename, and compact controls.
    SessionControls,
    /// Background jobs of the session.
    BackgroundJobs,
    /// The question whether to stop a background job.
    StopJobQuestion,
    /// The newest part of the transcript, which follows the session.
    TranscriptTail,
    /// An older part of the transcript, which only this page shows.
    TranscriptWindow,
    /// Pending interactions.
    Interactions,
    /// Pending permissions.
    Permissions,
    /// Confirmation for resuming a queued message.
    ResumeConfirmation,
    /// Confirmation before sending an unrecognized slash command as a normal message.
    SlashConfirmation,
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
            Self::SessionControls => "session-controls",
            Self::BackgroundJobs => "live-background-jobs",
            Self::StopJobQuestion => "stop-job-question",
            Self::TranscriptTail => "live-transcript",
            Self::TranscriptWindow => "history-window",
            Self::Interactions => "live-interactions",
            Self::Permissions => "live-permissions",
            Self::ResumeConfirmation => "resume-confirmation",
            Self::SlashConfirmation => "slash-confirmation",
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

    /// Wrap `content` as this region, and name each of its disclosures.
    #[must_use]
    pub fn wrap(self, session_id: Option<SessionId>, mut content: Containers) -> Containers {
        let id = self.id(session_id);
        name_disclosures(&mut content, &id, &mut BTreeMap::new());
        container! {
            div id=(id) { (Moved::new(content)) }
        }
    }
}

/// Give each `<details>` without an identity one that stays when content is added around it, so
/// that one which the user opened stays open.
///
/// It is named after `scope`, the closest element around it that has an identity, and its summary,
/// or its `data-disclosure` where the summary changes. `earlier` counts those with the same name.
pub(super) fn name_disclosures(
    containers: &mut [Container],
    scope: &str,
    earlier: &mut BTreeMap<String, usize>,
) {
    for container in containers {
        if container.str_id.is_none() && matches!(container.element, Element::Details { .. }) {
            let words = container
                .data
                .get("disclosure")
                .cloned()
                .unwrap_or_else(|| summary_words(&container.children));
            let same = earlier.entry(words.clone()).or_default();
            let name = format!("{scope}/{words}/{same}");
            *same += 1;
            container.str_id = Some(semantic_dom_id("details", &name));
        }
        if let Some(id) = &container.str_id {
            name_disclosures(&mut container.children, id, &mut BTreeMap::new());
        } else {
            name_disclosures(&mut container.children, scope, earlier);
        }
    }
}

/// The text of the summary among the children of a `<details>`.
fn summary_words(children: &[Container]) -> String {
    let mut words = String::new();
    for child in children {
        if matches!(child.element, Element::Summary) {
            push_words(&child.children, &mut words);
        }
    }
    words
}

/// Append the text of `containers` without its numbers, which count what grows.
fn push_words(containers: &[Container], words: &mut String) {
    for container in containers {
        if let Element::Text { value } = &container.element {
            words.extend(
                value
                    .chars()
                    .filter(|character| !character.is_ascii_digit()),
            );
        }
        push_words(&container.children, words);
    }
}

/// A kind of request that waits for the user, shown in a region of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RequestKind {
    /// Questions and other input that tools wait for.
    Interactions,
    /// Permissions that tools wait for.
    Permissions,
}

impl RequestKind {
    /// Every kind, in the order that a page shows them.
    pub const ALL: [Self; 2] = [Self::Interactions, Self::Permissions];

    /// The region that shows these requests.
    #[must_use]
    pub const fn region(self) -> PageRegion {
        match self {
            Self::Interactions => PageRegion::Interactions,
            Self::Permissions => PageRegion::Permissions,
        }
    }

    /// The name of these requests in `shown`.
    #[must_use]
    pub const fn shown_in(self, shown: ShownRequests) -> u64 {
        match self {
            Self::Interactions => shown.interactions,
            Self::Permissions => shown.permissions,
        }
    }

    /// The identity of the region's content where a page shows the requests in `shown`.
    #[must_use]
    pub fn content_id(self, session_id: Option<SessionId>, shown: ShownRequests) -> String {
        format!(
            "{}-{:016x}",
            self.region().id(session_id),
            self.shown_in(shown)
        )
    }
}

impl ShownRequests {
    /// Name the pending requests of `snapshot`.
    ///
    /// The answers to an open question are no part of the name, like the draft of a composer:
    /// giving one must not replace the fields for the others. [`question_updates`] renders what an
    /// answer changes.
    ///
    /// [`question_updates`]: super::question_updates
    #[must_use]
    pub fn of(snapshot: &SessionViewSnapshot) -> Self {
        let interactions = snapshot
            .interactions
            .iter()
            .map(without_answers)
            .collect::<Vec<_>>();
        Self {
            interactions: name_of(&interactions),
            permissions: name_of(&snapshot.permissions),
        }
    }
}

/// What a page shows of `interaction`, except for the answers to an open question.
fn without_answers(interaction: &InteractionViewSummary) -> InteractionViewSummary {
    let mut interaction = interaction.clone();
    if interaction.kind == QUESTION_KIND
        && !interaction.resolved
        && let Some(serde_json::Value::Object(question)) = &mut interaction.snapshot
    {
        question.retain(|name, _| name == "request");
        if interaction.state == InteractionViewState::ValidationError {
            interaction.state = InteractionViewState::Pending;
            interaction.status_detail = None;
        }
    }
    interaction
}

fn name_of(requests: &impl serde::Serialize) -> u64 {
    // These types always serialize. Without a name, pages would only see updates as they happen.
    content_hash(&serde_json::to_vec(requests).unwrap_or_default())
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
    seen: SeenState,
    delay_seconds: u32,
    context: &impl PresentationContext,
) -> Containers {
    let request = context
        .liveness_target(session_id, seen)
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
