//! Recovery of queued input that has no runnable execution context.
//!
//! Input is dispatched in acceptance order. An item whose context is missing or no longer
//! replayable stays pending and visible, but it does not hold up the items behind it: the
//! dispatcher passes over it and tries it again with a bounded backoff.
//!
//! A host follow-up (a session notification, an observer follow-up, or steering carried
//! forward) runs by definition with the settings of the session's own latest turn, so its
//! context can be derived again from that turn. The derived recipe is recorded with the same
//! append-only authorization an explicit resume uses; the accepted text, admission, permissions
//! and target never change. Any other input names its own settings, and nothing here guesses
//! them: it needs an explicit resume or cancellation.

use super::settled_turn_observers::{captured_descriptor, follow_up_runtime_context};
use super::{ClientRuntimeContext, FollowupCommand, ServerState, SessionId};
use bcode_session_models::{
    SubmissionExecutionDescriptor, SubmissionId, SubmissionRecord, SubmissionStatus,
    SubmissionTarget,
};
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::time::Instant;

/// Wait before trying an unrunnable item again; it doubles up to [`MAX_RETRY_DELAY`].
const FIRST_RETRY_DELAY: Duration = Duration::from_secs(5);
/// Longest wait between tries of one unrunnable item.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(300);
/// Submissions read per page, and pages read, when looking for the originating turn.
const SOURCE_PAGE: usize = 64;
const MAX_SOURCE_PAGES: usize = 8;
/// Identity prefix of observer follow-ups.
pub const FOLLOW_UP_PREFIX: &str = "follow-up:";

/// When each unrunnable item is next tried. Memory only: a new daemon tries every item again.
#[derive(Debug, Default)]
pub struct StalledSubmissions(std::sync::Mutex<BTreeMap<(SessionId, SubmissionId), Retry>>);

#[derive(Debug, Clone, Copy)]
struct Retry {
    delay: Duration,
    at: Instant,
}

impl StalledSubmissions {
    fn entries(&self) -> std::sync::MutexGuard<'_, BTreeMap<(SessionId, SubmissionId), Retry>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether the item failed recently enough that trying it again must wait.
    #[must_use]
    pub fn waiting(&self, session_id: SessionId, id: &SubmissionId) -> bool {
        self.entries()
            .get(&(session_id, id.clone()))
            .is_some_and(|retry| Instant::now() < retry.at)
    }

    /// Record that the item could not run now.
    pub fn defer(&self, session_id: SessionId, id: &SubmissionId) {
        let mut entries = self.entries();
        let delay = entries
            .get(&(session_id, id.clone()))
            .map_or(FIRST_RETRY_DELAY, |retry| {
                (retry.delay * 2).min(MAX_RETRY_DELAY)
            });
        entries.insert(
            (session_id, id.clone()),
            Retry {
                delay,
                at: Instant::now() + delay,
            },
        );
    }

    /// Forget an item that is about to run.
    pub fn clear(&self, session_id: SessionId, id: &SubmissionId) {
        self.entries().remove(&(session_id, id.clone()));
    }

    /// Forget every item of a session whose queue is empty.
    pub fn clear_session(&self, session_id: SessionId) {
        self.entries()
            .retain(|(session, _), _| *session != session_id);
    }
}

/// Whether the host accepted this input to run with the settings of the session's latest turn.
#[must_use]
pub fn is_host_follow_up(record: &SubmissionRecord) -> bool {
    let submission = &record.submission;
    let admission = &submission.admission;
    if !matches!(submission.target, SubmissionTarget::OwnTurn { .. })
        || admission.execution.correlation.is_some()
        || admission.execution.request_context_id.is_some()
        || admission.context.request_only_handle.is_some()
    {
        return false;
    }
    submission.redirected_from.is_some()
        || (admission.origin.is_some()
            && (submission
                .id
                .0
                .starts_with(super::session_notifications::SUBMISSION_PREFIX)
                || submission.id.0.starts_with(FOLLOW_UP_PREFIX)))
}

/// The session's latest activated submission that started a turn of its own, and the
/// replayable recipe of the turn it stems from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    /// Latest submission that started its own turn. Steering joins a turn; it never starts one.
    pub latest: SubmissionRecord,
    /// Recipe of the latest turn that has one, looking back only past host follow-ups, which
    /// repeat the settings of the turn before them. Input that chose its own settings without a
    /// recipe ends the search: an older recipe would not be what the session last ran with.
    pub descriptor: Option<SubmissionExecutionDescriptor>,
}

/// Find the [`Origin`] of `session_id` with a bounded backward read of its submissions.
///
/// # Errors
/// Returns storage errors.
pub async fn origin(
    state: &ServerState,
    session_id: SessionId,
) -> Result<Option<Origin>, bcode_session::SessionError> {
    let mut before = None;
    let mut latest = None;
    for _ in 0..MAX_SOURCE_PAGES {
        let page = state
            .sessions
            .resolved_submissions(session_id, before, SOURCE_PAGE)
            .await?;
        for record in &page {
            if !matches!(record.status, SubmissionStatus::Activated { .. })
                || !matches!(record.submission.target, SubmissionTarget::OwnTurn { .. })
            {
                continue;
            }
            let latest = latest.get_or_insert_with(|| record.clone());
            let descriptor = record
                .effective_execution_descriptor()
                .filter(|descriptor| descriptor.version == 2);
            if descriptor.is_some() || !is_host_follow_up(record) {
                return Ok(Some(Origin {
                    latest: latest.clone(),
                    descriptor: descriptor.cloned(),
                }));
            }
        }
        if page.len() < SOURCE_PAGE {
            break;
        }
        before = page
            .last()
            .map(|record| record.receipt.accepted_event_sequence);
    }
    Ok(latest.map(|latest| Origin {
        latest,
        descriptor: None,
    }))
}

/// Derive the execution context of a pending host follow-up from the session's latest turn.
///
/// `None` leaves the item pending: it is not a host follow-up, or that turn's settings cannot
/// be reproduced now either.
///
/// # Errors
/// Returns storage and ownership errors.
pub async fn recover_host_follow_up(
    state: &ServerState,
    session_id: SessionId,
    record: &SubmissionRecord,
) -> Result<Option<FollowupCommand>, bcode_session::SessionError> {
    if record.status != SubmissionStatus::Pending || !is_host_follow_up(record) {
        return Ok(None);
    }
    let Some(origin) = origin(state, session_id).await? else {
        return Ok(None);
    };
    if let Some(descriptor) = origin.descriptor
        && let Some(command) = authorize(state, session_id, record, descriptor).await?
    {
        return Ok(Some(command));
    }
    // The latest turn's settings have no replayable recipe, but the client that chose them may
    // still be connected.
    let client_id = origin.latest.submission.client_id;
    let Some(context) = follow_up_runtime_context(state, session_id, client_id).await else {
        return Ok(None);
    };
    if let Some(descriptor) = captured_descriptor(
        state,
        session_id,
        &record.submission.admission,
        Some(&context),
    )
    .await
        && let Some(command) = authorize(state, session_id, record, descriptor).await?
    {
        return Ok(Some(command));
    }
    // Without a recipe the turn verifies that no model was chosen since acceptance, and an item
    // that carries a recipe runs only with that one.
    if record.effective_execution_descriptor().is_some()
        || super::skill_models::changed_since(
            state,
            session_id,
            record.receipt.accepted_event_sequence,
        )
        .await?
    {
        return Ok(None);
    }
    Ok(Some(dispatch(state, session_id, record, context).await?))
}

/// Record `descriptor` as the item's execution context when it can be replayed now and does
/// not contradict what the item was accepted with.
async fn authorize(
    state: &ServerState,
    session_id: SessionId,
    record: &SubmissionRecord,
    descriptor: SubmissionExecutionDescriptor,
) -> Result<Option<FollowupCommand>, bcode_session::SessionError> {
    if record.effective_execution_descriptor() == Some(&descriptor) {
        return Ok(None);
    }
    let Ok(context) = super::resolve_submission_context(state, session_id, &descriptor).await
    else {
        return Ok(None);
    };
    if super::verify_submission_model_target(state, &descriptor, &context)
        .await
        .is_err()
        || super::descriptor_conflicts_with_admission(
            &descriptor,
            context.requested_model_id.as_deref(),
            &record.submission.admission.execution,
        )
    {
        return Ok(None);
    }
    let encoded = serde_json::to_vec(&descriptor)
        .map_err(|error| bcode_session::SessionError::EventSerialization(error.to_string()))?;
    let digest = <sha2::Sha256 as sha2::Digest>::digest(encoded);
    let digest = digest.iter().take(8).fold(String::new(), |mut hex, byte| {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
        hex
    });
    state
        .sessions
        .authorize_submission_recovery(
            session_id,
            record.receipt.submission_id.clone(),
            record.receipt.accepted_event_sequence,
            format!(
                "host-follow-up:{}:{digest}",
                record.receipt.accepted_event_sequence
            ),
            descriptor,
        )
        .await?;
    dispatch(state, session_id, record, context).await.map(Some)
}

async fn dispatch(
    state: &ServerState,
    session_id: SessionId,
    record: &SubmissionRecord,
    context: ClientRuntimeContext,
) -> Result<FollowupCommand, bcode_session::SessionError> {
    let ownership = state
        .sessions
        .acquire_session_ownership(
            session_id,
            bcode_session::SessionOwnershipKind::QueuedCommand,
        )
        .await?;
    Ok(FollowupCommand::ExecuteSubmission {
        submission_id: record.receipt.submission_id.clone(),
        runtime_context: Some(context),
        ownership,
    })
}

/// Choose how to run a pending independent item, or `None` when it cannot run now.
///
/// # Errors
/// Returns storage and ownership errors.
pub async fn recover(
    state: &ServerState,
    session_id: SessionId,
    record: &SubmissionRecord,
) -> Result<Option<FollowupCommand>, bcode_session::SessionError> {
    // Deriving a context is an extra chance to run: failing to must not hold up the queue.
    let derive = || async {
        recover_host_follow_up(state, session_id, record)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%session_id, %error, "host follow-up context recovery deferred");
                None
            })
    };
    let replayable = record.effective_execution_descriptor().is_some();
    if !replayable && let Some(command) = derive().await {
        return Ok(Some(command));
    }
    if let Some(command) = super::recover_pending_submission_hint(state, session_id, record).await?
    {
        return Ok(Some(command));
    }
    if replayable {
        return Ok(derive().await);
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn an_unrunnable_item_is_tried_again_with_a_bounded_backoff() {
        let stalled = StalledSubmissions::default();
        let session = SessionId::new();
        let id = SubmissionId("stuck".into());
        assert!(!stalled.waiting(session, &id));
        stalled.defer(session, &id);
        assert!(stalled.waiting(session, &id));
        tokio::time::advance(FIRST_RETRY_DELAY).await;
        assert!(!stalled.waiting(session, &id));
        for _ in 0..20 {
            stalled.defer(session, &id);
        }
        tokio::time::advance(MAX_RETRY_DELAY).await;
        assert!(!stalled.waiting(session, &id));
        stalled.defer(session, &id);
        stalled.clear(session, &id);
        assert!(!stalled.waiting(session, &id));
    }
}
