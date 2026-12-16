//! Host delivery of session notifications.
//!
//! A session notification is a short, bounded, model-visible message the host delivers to a
//! session on behalf of a producer (for example a delegated child's outcome). Producers own
//! whether to notify and the wording; this module owns delivery:
//!
//! * **Steering.** When the target has an active model turn that can take steering, the
//!   notification is accepted as a `Steer` submission targeting that turn. The runtime
//!   activates it at the next round boundary, never between a tool call and its result, and
//!   pending steering at `EndTurn` keeps the turn running.
//! * **Follow-up.** Otherwise it is accepted as a follow-up turn of its own, using the agent,
//!   tools, model and execution recipe of the session's latest turn.
//! * **Stranded steering.** A notification accepted as steering whose target turn ended
//!   without activating it (the turn failed, or the daemon stopped) is re-accepted as a
//!   follow-up ([`reaccept_stranded`]). Steering from users keeps its existing behavior.
//! * **Framing.** The text is a user-role message whose turn origin names the producer; it is
//!   never a system message, which providers hoist into the cached system prefix.
//! * **Idempotency.** The submission identity derives from the producer and its idempotency
//!   key, so recovery and daemon handoff never deliver one notification twice.

use super::ServerState;
use super::settled_turn_observers::{TriggerInput, accept_follow_up};
use bcode_session_models::{
    SessionEventKind, SessionHistoryDirection, SessionHistoryQuery, SessionId, SubmissionId,
    SubmissionRecord, SubmissionTarget, TurnAdmissionMetadata, TurnId, TurnOrigin,
};
use sha2::Digest;

/// Prefix of every notification submission identity.
pub const SUBMISSION_PREFIX: &str = "notification:";
/// Suffix of the follow-up that replaces stranded notification steering.
const FOLLOW_UP_SUFFIX: &str = ":follow-up";
/// Largest notification text, in bytes.
pub const MAX_TEXT_BYTES: usize = 8192;
/// Largest idempotency key, in bytes.
pub const MAX_KEY_BYTES: usize = 256;
/// Largest display label, in bytes.
pub const MAX_LABEL_BYTES: usize = 64;
/// Bound on the history read for the latest turn's execution context.
const HISTORY_PAGE: usize = 64;
const MAX_HISTORY_PAGES: usize = 4;

/// One notification for a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionNotification {
    /// Producer the notification is attributed to (a plugin identity), set by the host.
    pub producer: String,
    /// Producer-scoped identity of the reported fact; one key is delivered at most once.
    pub idempotency_key: String,
    /// Model-visible text.
    pub text: String,
    /// Presentation label recorded in the turn origin.
    pub display_label: String,
}

impl SessionNotification {
    fn validate(&self) -> Result<(), &'static str> {
        let text = |value: &str, limit: usize| !value.trim().is_empty() && value.len() <= limit;
        if !text(&self.producer, 256)
            || !text(&self.idempotency_key, MAX_KEY_BYTES)
            || !text(&self.text, MAX_TEXT_BYTES)
            || !text(&self.display_label, MAX_LABEL_BYTES)
        {
            return Err("notification is empty or exceeds its bounds");
        }
        Ok(())
    }
}

/// How a notification was delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// Accepted as steering of the target's active turn.
    Steered,
    /// Accepted as a follow-up turn of its own.
    FollowUp,
    /// A notification with the same producer and key was already accepted.
    AlreadyDelivered,
    /// Not delivered, or withdrawn before activation, because the target already saw what it
    /// reports (a child outcome returned by `harness.wait` or `harness.result`).
    Observed,
}

/// The submission identity of a notification from `producer` with `key`.
#[must_use]
pub fn submission_id(producer: &str, key: &str) -> SubmissionId {
    let mut digest = sha2::Sha256::new();
    digest.update(producer.as_bytes());
    digest.update([0]);
    digest.update(key.as_bytes());
    let digest = digest.finalize();
    let hex = digest.iter().take(16).fold(String::new(), |mut hex, byte| {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
        hex
    });
    SubmissionId(format!("{SUBMISSION_PREFIX}{hex}"))
}

fn follow_up_id(id: &SubmissionId) -> SubmissionId {
    SubmissionId(format!("{}{FOLLOW_UP_SUFFIX}", id.0))
}

/// Whether `record` is notification steering (never user input).
fn is_notification_steering(record: &SubmissionRecord) -> bool {
    record.submission.id.0.starts_with(SUBMISSION_PREFIX)
        && !record.submission.id.0.ends_with(FOLLOW_UP_SUFFIX)
        && record.submission.admission.origin.is_some()
        && matches!(record.submission.target, SubmissionTarget::Steering { .. })
        && matches!(
            record.status,
            bcode_session_models::SubmissionStatus::Pending
        )
}

/// Whether a notification from `producer` with `key` was already accepted by `target`.
///
/// # Errors
/// Returns a bounded reason when the submission store cannot be read.
pub async fn already_delivered(
    state: &ServerState,
    target: SessionId,
    producer: &str,
    key: &str,
) -> Result<bool, String> {
    recorded(state, target, &submission_id(producer, key)).await
}

async fn recorded(
    state: &ServerState,
    target: SessionId,
    id: &SubmissionId,
) -> Result<bool, String> {
    for candidate in [id.clone(), follow_up_id(id)] {
        if state
            .sessions
            .submission(target, candidate)
            .await
            .map_err(|_| "notification submissions could not be read")?
            .is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Withdraw a pending notification from `producer` with `key`, including the follow-up that
/// replaced stranded steering, because `target` already saw what it reports. Cancellation is
/// durable, and a cancelled notification still counts as delivered, so neither recovery nor a
/// later daemon delivers it again. An activated notification is left alone.
///
/// Returns whether a pending notification was cancelled.
///
/// # Errors
/// Returns a bounded reason when the submission store cannot be read or cancellation fails.
pub async fn withdraw(
    state: &ServerState,
    target: SessionId,
    producer: &str,
    key: &str,
) -> Result<bool, String> {
    let id = submission_id(producer, key);
    let mut withdrawn = false;
    for candidate in [id.clone(), follow_up_id(&id)] {
        let pending = |record: Option<&SubmissionRecord>| {
            record.is_some_and(|record| {
                matches!(
                    record.status,
                    bcode_session_models::SubmissionStatus::Pending
                )
            })
        };
        let read = |candidate: SubmissionId| async move {
            state
                .sessions
                .submission(target, candidate)
                .await
                .map_err(|_| "notification submissions could not be read")
        };
        if !pending(read(candidate.clone()).await?.as_ref()) {
            continue;
        }
        // Activation holds the admission lock, so a notification still pending under it is
        // cancelled before any turn sees it.
        let lock = super::turn_admission_lock(state, target).await;
        let guard = lock.lock().await;
        if pending(read(candidate.clone()).await?.as_ref()) {
            state
                .sessions
                .cancel_submission(target, candidate)
                .await
                .map_err(|_| "the notification could not be withdrawn")?;
            withdrawn = true;
        }
        drop(guard);
    }
    Ok(withdrawn)
}

/// Deliver `notification` to `target`: steer its active turn when it accepts steering,
/// otherwise queue a follow-up turn. The caller has authorized `target`.
///
/// # Errors
/// Returns a bounded reason when the notification is malformed, the target has no turn whose
/// execution context a follow-up could reuse, or acceptance fails.
pub async fn deliver(
    state: &ServerState,
    target: SessionId,
    notification: SessionNotification,
) -> Result<Delivery, String> {
    notification.validate()?;
    let id = submission_id(&notification.producer, &notification.idempotency_key);
    if recorded(state, target, &id).await? {
        return Ok(Delivery::AlreadyDelivered);
    }
    let origin = TurnOrigin {
        producer: notification.producer,
        correlation_id: Some(notification.idempotency_key),
        display_label: Some(notification.display_label),
    };
    if let Some(delivery) = Box::pin(steer(state, target, &id, &notification.text, &origin)).await?
    {
        return Ok(delivery);
    }
    let source = latest_turn_source(state, target)
        .await?
        .ok_or("the session has no turn whose execution context a notification could reuse")?;
    Box::pin(accept_follow_up(
        state,
        target,
        id,
        notification.text,
        origin,
        &source,
        false,
    ))
    .await?;
    Ok(Delivery::FollowUp)
}

/// The active turn's identity, client and execution when it can take notification steering.
async fn steerable(
    handle: &super::SessionRuntimeHandle,
) -> Option<(
    String,
    bcode_session_models::ClientId,
    bcode_session_models::TurnExecutionOptions,
)> {
    if *handle.phase.lock().await == super::SessionRuntimePhase::FinishingTurn {
        return None;
    }
    let turn = handle.current_turn.lock().await.clone()?;
    if turn.kind != super::RuntimeOperationKind::ModelTurn || turn.cancel_state.is_cancelled() {
        return None;
    }
    // The same exclusions as user steering: workflow-owned, request-only and structured-output
    // turns are not steered.
    let execution = turn.execution.filter(|execution| {
        execution.correlation.is_none()
            && execution.request_context_id.is_none()
            && execution.structured_output.is_none()
    })?;
    Some((turn.turn_id, turn.client_id, execution))
}

/// Accept the notification as steering of the target's active turn. `None` means the target
/// has no turn that can take it.
async fn steer(
    state: &ServerState,
    target: SessionId,
    id: &SubmissionId,
    text: &str,
    origin: &TurnOrigin,
) -> Result<Option<Delivery>, String> {
    let handle = state
        .session_runtimes
        .lock_for(target)
        .await
        .get(&target)
        .cloned();
    let Some(handle) = handle else {
        return Ok(None);
    };
    let Some((turn_id, client_id, execution)) = steerable(&handle).await else {
        return Ok(None);
    };
    let mut admission = TurnAdmissionMetadata {
        origin: Some(origin.clone()),
        execution,
        ..TurnAdmissionMetadata::default()
    };
    super::prepare_submission_admission(state, target, &mut admission)
        .await
        .map_err(|_| "notification admission rejected")?;
    // Activation and terminal arbitration hold the admission lock, so the turn cannot end
    // without seeing this steering once it is accepted under the lock.
    let lock = super::turn_admission_lock(state, target).await;
    let guard = lock.lock().await;
    if steerable(&handle).await.map(|(current, ..)| current) != Some(turn_id.clone()) {
        return Ok(None);
    }
    if recorded(state, target, id).await? {
        return Ok(Some(Delivery::AlreadyDelivered));
    }
    let record = state
        .sessions
        .accept_submission(
            target,
            bcode_session_models::PromptSubmission {
                id: id.clone(),
                client_id,
                text: text.to_owned(),
                admission,
                requested_placement: bcode_session_models::SubmissionPlacement::Steer,
                target: SubmissionTarget::Steering {
                    turn_id: TurnId(turn_id),
                },
                execution_descriptor: None,
            },
        )
        .await
        .map_err(|_| "notification steering was not accepted")?;
    drop(guard);
    super::publish_submission_acceptance(state, target, &record.receipt)
        .await
        .map_err(|_| "notification acceptance was not published")?;
    Ok(Some(Delivery::Steered))
}

/// Re-accept notification steering whose target turn ended before activating it as a
/// follow-up, then cancel the stranded steering. Other submissions are left alone.
///
/// Returns whether `record` was re-accepted. Safe to repeat: the follow-up identity derives
/// from the steering identity. `admission_locked` says the caller holds the session's turn
/// admission lock.
///
/// # Errors
/// Returns a bounded reason when acceptance or cancellation fails.
pub async fn reaccept_stranded(
    state: &ServerState,
    session_id: SessionId,
    record: &SubmissionRecord,
    admission_locked: bool,
) -> Result<bool, String> {
    if !is_notification_steering(record) {
        return Ok(false);
    }
    let Some(origin) = record.submission.admission.origin.clone() else {
        return Ok(false);
    };
    let source = latest_turn_source(state, session_id)
        .await?
        .unwrap_or_else(|| TriggerInput {
            client_id: record.submission.client_id,
            execution: record.submission.admission.execution.clone(),
            submission_id: None,
        });
    Box::pin(accept_follow_up(
        state,
        session_id,
        follow_up_id(&record.submission.id),
        record.submission.text.clone(),
        origin,
        &source,
        admission_locked,
    ))
    .await?;
    state
        .sessions
        .cancel_submission(session_id, record.receipt.submission_id.clone())
        .await
        .map_err(|_| "stranded notification steering was not cancelled")?;
    Ok(true)
}

/// The latest conversational input of `session_id`, read from a bounded history tail.
async fn latest_turn_source(
    state: &ServerState,
    session_id: SessionId,
) -> Result<Option<TriggerInput>, String> {
    let mut cursor = None;
    for _ in 0..MAX_HISTORY_PAGES {
        let page = state
            .sessions
            .session_history_page(
                session_id,
                SessionHistoryQuery {
                    cursor,
                    limit: HISTORY_PAGE,
                    direction: SessionHistoryDirection::Backward,
                },
            )
            .await
            .map_err(|_| "session history could not be read")?;
        let mut events = page.events;
        events.sort_by_key(|event| std::cmp::Reverse(event.sequence));
        for event in events {
            match event.kind {
                SessionEventKind::UserMessage {
                    client_id,
                    admission,
                    ..
                } => {
                    return Ok(Some(TriggerInput {
                        client_id,
                        execution: admission.execution,
                        submission_id: None,
                    }));
                }
                SessionEventKind::SubmissionActivated {
                    client_id,
                    admission,
                    submission_id,
                    ..
                } => {
                    return Ok(Some(TriggerInput {
                        client_id,
                        execution: admission.execution,
                        submission_id: Some(submission_id),
                    }));
                }
                _ => {}
            }
        }
        if !page.has_more {
            break;
        }
        cursor = page.next_cursor;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identities_are_stable_per_producer_and_key() {
        let id = submission_id("bcode.harness", "child:a:turn:settled");
        assert!(id.0.starts_with(SUBMISSION_PREFIX));
        assert_eq!(id, submission_id("bcode.harness", "child:a:turn:settled"));
        assert_ne!(id, submission_id("bcode.harness", "child:a:turn:failed"));
        assert_ne!(id, submission_id("bcode.other", "child:a:turn:settled"));
        assert!(follow_up_id(&id).0.ends_with(FOLLOW_UP_SUFFIX));
    }

    #[test]
    fn notifications_are_bounded() {
        let notification = SessionNotification {
            producer: "bcode.harness".into(),
            idempotency_key: "key".into(),
            text: "update".into(),
            display_label: "Update".into(),
        };
        assert!(notification.validate().is_ok());
        assert!(
            SessionNotification {
                text: "x".repeat(MAX_TEXT_BYTES + 1),
                ..notification.clone()
            }
            .validate()
            .is_err()
        );
        assert!(
            SessionNotification {
                idempotency_key: " ".into(),
                ..notification
            }
            .validate()
            .is_err()
        );
    }
}
