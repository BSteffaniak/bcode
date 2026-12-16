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
    FollowUpSubmission, TriggerInput, accept_follow_up_submission,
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

/// Whether `record` is steering still waiting for its target turn.
fn is_pending_steering(record: &SubmissionRecord) -> bool {
    record.status == SubmissionStatus::Pending
        && matches!(
            record.submission.target,
            bcode_session_models::SubmissionTarget::Steering { .. }
        )
}

/// Re-accept stranded steering as a follow-up, then cancel the steering.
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
    if !is_pending_steering(record)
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
    let mut admission = record.submission.admission.clone();
    admission.activity = None;
    Box::pin(accept_follow_up_submission(
        state,
        session_id,
        FollowUpSubmission {
            submission_id: redirect_id(&record.submission.id),
            text: record.submission.text.clone(),
            admission,
            redirected_from: Some(record.submission.id.clone()),
        },
        &TriggerInput {
            client_id: record.submission.client_id,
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
