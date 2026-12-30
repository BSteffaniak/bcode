//! Delivery of steering whose target turn ended before activating it.
//!
//! Steering targets one exact turn and activates only at that turn's safe boundaries. When the
//! turn ends first (it failed, hit a limit, or the daemon stopped), the input is still owed to
//! the conversation: it is re-accepted as a follow-up turn linked to the steering through
//! [`bcode_session_models::PromptSubmission::redirected_from`], and the steering is then
//! cancelled. Every origin is treated the same; a turn cancelled by its owner cancels its
//! steering instead, because whoever cancelled it decides what runs next.

use super::ServerState;
use super::settled_turn_observers::{
    FollowUpSubmission, TriggerInput, accept_follow_up_submission, follow_up_admission,
};
use bcode_session_models::{SessionId, SubmissionId, SubmissionRecord, SubmissionStatus};
use sha2::Digest;

/// Suffix of the follow-up identity that carries forward stranded steering.
const REDIRECT_SUFFIX: &str = ":follow-up";
/// Largest submission identity the session store accepts.
const MAX_SUBMISSION_ID_BYTES: usize = 256;

/// The follow-up identity that carries forward the steering identified by `id`.
///
/// Deterministic, so a repeated redirect is idempotent; hashed when the suffixed identity would
/// exceed the store's bound.
#[must_use]
pub fn redirect_id(id: &SubmissionId) -> SubmissionId {
    if id.0.len() + REDIRECT_SUFFIX.len() <= MAX_SUBMISSION_ID_BYTES {
        return SubmissionId(format!("{}{REDIRECT_SUFFIX}", id.0));
    }
    let digest = sha2::Sha256::digest(id.0.as_bytes());
    let hex = digest.iter().take(16).fold(String::new(), |mut hex, byte| {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
        hex
    });
    SubmissionId(format!("redirect:{hex}{REDIRECT_SUFFIX}"))
}

/// Whether `record` is a session notification, which runs with the settings that its session has.
fn is_notification(record: &SubmissionRecord) -> bool {
    let prefix = super::session_notifications::SUBMISSION_PREFIX;
    record.submission.id.0.starts_with(prefix) && record.submission.admission.origin.is_some()
}

/// Re-accept a pending notification with the settings of the session's latest turn when the session
/// went on with another model than the one the notification was accepted with, so that it cannot
/// run as it is. Whether that was done.
pub async fn redirect_outdated(
    state: &ServerState,
    session_id: SessionId,
    record: &SubmissionRecord,
) -> bool {
    if !is_notification(record) {
        return false;
    }
    let accepted = &record.submission.admission.execution;
    let redirected = match super::session_notifications::latest_turn_source(state, session_id).await
    {
        Ok(Some(source))
            if source.execution.provider_plugin_id != accepted.provider_plugin_id
                || source.execution.model_id != accepted.model_id
                || source.execution.reasoning != accepted.reasoning =>
        {
            Box::pin(redirect_stranded(state, session_id, record, false)).await
        }
        Ok(_) => Ok(false),
        Err(reason) => Err(reason),
    };
    redirected.unwrap_or_else(|reason| {
        tracing::warn!(%session_id, reason, "a notification for another model could not be carried forward");
        false
    })
}

/// Re-accept stranded steering as a follow-up, then cancel the steering. The same goes for a
/// notification that [`redirect_outdated`] finds. A notification gets the settings of the latest turn.
///
/// The caller establishes that the steering's target turn ended without activating it.
/// Returns whether `record` was redirected; `false` leaves it untouched (it is not pending
/// steering, or its request-only context lived only in a previous daemon's memory). Safe to
/// repeat: the follow-up identity derives from the steering identity. `admission_locked` says
/// the caller holds the session's turn admission lock.
///
/// # Errors
/// Returns a bounded reason when acceptance or cancellation fails.
pub async fn redirect_stranded(
    state: &ServerState,
    session_id: SessionId,
    record: &SubmissionRecord,
    admission_locked: bool,
) -> Result<bool, String> {
    let notification = is_notification(record);
    let steers = matches!(
        record.submission.target,
        bcode_session_models::SubmissionTarget::Steering { .. }
    );
    if record.status != SubmissionStatus::Pending
        || !(steers || notification)
        || record
            .submission
            .admission
            .context
            .request_only_handle
            .is_some()
    {
        return Ok(false);
    }
    let source = super::session_notifications::latest_turn_source(state, session_id)
        .await?
        .unwrap_or_else(|| TriggerInput {
            client_id: record.submission.client_id,
            execution: record.submission.admission.execution.clone(),
            submission_id: None,
        });
    let mut admission = match &record.submission.admission.origin {
        Some(origin) if notification => follow_up_admission(origin.clone(), &source.execution),
        _ => record.submission.admission.clone(),
    };
    admission.activity = None;
    let client_id = if notification {
        source.client_id
    } else {
        record.submission.client_id
    };
    Box::pin(accept_follow_up_submission(
        state,
        session_id,
        FollowUpSubmission {
            submission_id: redirect_id(&record.submission.id),
            text: record.submission.text.clone(),
            admission,
            // The history knows that only of steering.
            redirected_from: steers.then(|| record.submission.id.clone()),
        },
        &TriggerInput {
            client_id,
            ..source
        },
        admission_locked,
    ))
    .await?;
    state
        .sessions
        .cancel_submission(session_id, record.receipt.submission_id.clone())
        .await
        .map_err(|_| "stranded steering was not cancelled")?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirect_identity_is_stable_and_bounded() {
        let short = SubmissionId("user-steer".into());
        assert_eq!(redirect_id(&short), redirect_id(&short));
        assert_eq!(redirect_id(&short).0, "user-steer:follow-up");
        let long = SubmissionId("x".repeat(MAX_SUBMISSION_ID_BYTES));
        let redirected = redirect_id(&long);
        assert!(redirected.0.len() <= MAX_SUBMISSION_ID_BYTES);
        assert_eq!(redirected, redirect_id(&long));
        assert_ne!(
            redirected,
            redirect_id(&SubmissionId("y".repeat(MAX_SUBMISSION_ID_BYTES)))
        );
    }
}
