//! Delivering durable triage requests to the intake session.
//!
//! A submitting client records the item and its request together
//! ([`record_for_triage`]), then tries to deliver it at once ([`deliver`]). A request that
//! attempt leaves to be retried stays queued in the store, and the daemon's dispatcher
//! ([`crate::worker`]) delivers it later, with backoff, across restarts and after the
//! submitting application is gone.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use bcode_client::BcodeClient;
use bcode_feedback_models::contract::client as endpoints;
use bcode_feedback_models::{
    FeedbackId, FeedbackItem, GetFeedbackRequest, IncompatibleIntake, IntakePolicy,
    LeaseTriageRequest, RecordForTriageRequest, RequestTriageRequest, TriageFailedRequest,
    TriageLease, TriageStartedRequest, bounded_note,
};
use bcode_session_models::SessionId;

use crate::intake::{
    SubmitFailure, ensure_intake_session, replace_intake_session, submit_generation,
};
use crate::{FeedbackClientError, IntakeReceipt, call};

/// How long a dispatcher holds an item while delivering it. Long enough to create the intake
/// session and submit one turn; a dispatcher that dies mid-delivery frees the item after it.
pub const DELIVERY_LEASE: Duration = Duration::from_mins(2);

/// Claims the intake session for the caller's own tools before the turn starts, so the
/// intake agent can call them. A failed claim does not stop delivery: the item is triaged
/// without those tools.
pub type ClaimIntake<'a> = &'a (
        dyn Fn(SessionId) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>
            + Send
            + Sync
    );

/// One delivery attempt and the item as it stands after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    /// The item, with its triage request's state.
    pub item: FeedbackItem,
    /// The admitted intake turn, when this attempt delivered it.
    pub intake: Option<IntakeReceipt>,
    /// Why this attempt failed, when it did. The item's request says whether it will be
    /// retried or is blocked.
    pub failure: Option<String>,
}

/// Record a new item and its triage decision in one write.
///
/// # Errors
/// [`FeedbackClientError::Invalid`] for an out-of-bounds request, or [`call`]'s errors.
pub async fn record_for_triage(
    client: &BcodeClient,
    request: &RecordForTriageRequest,
) -> Result<FeedbackItem, FeedbackClientError> {
    request
        .validate()
        .map_err(|error| FeedbackClientError::Invalid(error.to_string()))?;
    call::<endpoints::RecordForTriageEndpoint>(client, request).await
}

/// Queue an item for triage, for the first time or again, even if it was already triaged.
///
/// # Errors
/// [`call`]'s errors, including `not_found`.
pub async fn request_triage(
    client: &BcodeClient,
    id: FeedbackId,
) -> Result<FeedbackItem, FeedbackClientError> {
    call::<endpoints::RequestTriageEndpoint>(client, &RequestTriageRequest { id }).await
}

/// Deliver `id` to the intake session now, if it is queued and no other dispatcher holds it.
///
/// `holder` names this dispatcher. A failed attempt is recorded on the item: retried later
/// when transient, otherwise blocked. When the item is not deliverable now (another
/// dispatcher holds it, or it was started, triaged, skipped or blocked), the item is returned
/// as it stands.
///
/// # Errors
/// [`call`]'s errors when the feedback store cannot be reached or rejects a call, such as with
/// `not_found`. Delivery failures are not errors: they are recorded and reported in
/// [`Delivery::failure`].
pub async fn deliver(
    client: &BcodeClient,
    id: FeedbackId,
    holder: &str,
    claim: Option<ClaimIntake<'_>>,
) -> Result<Delivery, FeedbackClientError> {
    let lease: Option<TriageLease> = call::<endpoints::LeaseTriageEndpoint>(
        client,
        &LeaseTriageRequest {
            id,
            holder: holder.to_owned(),
            lease_ms: lease_ms(),
        },
    )
    .await?;
    match lease {
        Some(lease) => deliver_leased(client, &lease, claim).await,
        None => Ok(Delivery {
            item: call::<endpoints::GetEndpoint>(client, &GetFeedbackRequest { id }).await?,
            intake: None,
            failure: None,
        }),
    }
}

/// Deliver a leased item: find or create the intake session, claim it when asked, and submit
/// the leased generation's idempotent turn, then record how that went.
///
/// # Errors
/// [`call`]'s errors when the outcome cannot be recorded. The lease then expires and another
/// attempt resends the same generation, which the intake session deduplicates.
pub async fn deliver_leased(
    client: &BcodeClient,
    lease: &TriageLease,
    claim: Option<ClaimIntake<'_>>,
) -> Result<Delivery, FeedbackClientError> {
    match attempt(client, lease, claim).await {
        Ok(receipt) => {
            let item = call::<endpoints::TriageStartedEndpoint>(
                client,
                &TriageStartedRequest {
                    id: lease.item.id,
                    holder: lease.holder.clone(),
                    generation: lease.generation,
                    session_id: receipt.session_id.to_string(),
                    turn_id: receipt.turn_id.to_string(),
                    session_authority: None,
                },
            )
            .await?;
            Ok(Delivery {
                item,
                intake: Some(receipt),
                failure: None,
            })
        }
        Err(failure) => {
            let reason = bounded_note(&failure.reason);
            let item = call::<endpoints::TriageFailedEndpoint>(
                client,
                &TriageFailedRequest {
                    id: lease.item.id,
                    holder: lease.holder.clone(),
                    generation: lease.generation,
                    reason: reason.clone(),
                    retry: failure.retry,
                },
            )
            .await?;
            Ok(Delivery {
                item,
                intake: None,
                failure: Some(reason),
            })
        }
    }
}

/// A failed delivery attempt.
struct AttemptFailure {
    reason: String,
    retry: bool,
}

/// Why one delivery attempt into a known intake session failed.
enum AttemptError {
    Failed(AttemptFailure),
    /// This Bcode cannot write the intake session.
    Unwritable {
        session_id: String,
        reason: String,
    },
    /// Another Bcode daemon owns the intake session right now.
    OwnedElsewhere {
        session_id: String,
        reason: String,
    },
}

/// Deliver into the intake session, applying the configured policy once when this Bcode
/// cannot write it: replace it with a fresh session, or block the item with the reason.
async fn attempt(
    client: &BcodeClient,
    lease: &TriageLease,
    claim: Option<ClaimIntake<'_>>,
) -> Result<IntakeReceipt, AttemptFailure> {
    let (session_id, reason) = match attempt_once(client, lease, claim, None).await {
        Ok(receipt) => return Ok(receipt),
        Err(AttemptError::Failed(failure)) => return Err(failure),
        Err(AttemptError::OwnedElsewhere { session_id, reason }) => {
            return Err(owned_elsewhere_failure(lease, &session_id, &reason));
        }
        Err(AttemptError::Unwritable { session_id, reason }) => (session_id, reason),
    };
    let policy: IntakePolicy = call::<endpoints::IntakePolicyEndpoint>(client, &())
        .await
        .unwrap_or_default();
    match policy.incompatible_intake {
        IncompatibleIntake::Block => Err(AttemptFailure {
            reason: format!(
                "the intake session needs a newer Bcode to write it ({reason}); a Bcode that \
                 supports it delivers this item, or set incompatible_intake = \"new_session\""
            ),
            retry: false,
        }),
        IncompatibleIntake::NewSession => {
            let fresh = replace_intake_session(client, &session_id)
                .await
                .map_err(|error| AttemptFailure {
                    reason: format!("replacing the unwritable intake session: {error}"),
                    retry: true,
                })?;
            tracing::info!(
                stale = %session_id,
                %fresh,
                "feedback: this Bcode cannot write the intake session; started a new one"
            );
            match attempt_once(client, lease, claim, Some(fresh)).await {
                Ok(receipt) => Ok(receipt),
                Err(AttemptError::Failed(failure)) => Err(failure),
                Err(AttemptError::OwnedElsewhere { session_id, reason }) => {
                    Err(owned_elsewhere_failure(lease, &session_id, &reason))
                }
                Err(AttemptError::Unwritable { reason, .. }) => Err(AttemptFailure {
                    reason: format!("the new intake session cannot be written either: {reason}"),
                    retry: true,
                }),
            }
        }
    }
}

async fn attempt_once(
    client: &BcodeClient,
    lease: &TriageLease,
    claim: Option<ClaimIntake<'_>>,
    session: Option<SessionId>,
) -> Result<IntakeReceipt, AttemptError> {
    let session_id = match session {
        Some(session_id) => session_id,
        None => match ensure_intake_session(client).await {
            Ok(session_id) => session_id,
            Err(FeedbackClientError::IntakeIncompatible {
                session_id,
                message,
            }) => {
                return Err(AttemptError::Unwritable {
                    session_id,
                    reason: message,
                });
            }
            Err(FeedbackClientError::IntakeOwnedElsewhere {
                session_id,
                message,
            }) => {
                return Err(AttemptError::OwnedElsewhere {
                    session_id,
                    reason: message,
                });
            }
            Err(error) => {
                return Err(AttemptError::Failed(AttemptFailure {
                    reason: format!("intake session unavailable: {error}"),
                    retry: true,
                }));
            }
        },
    };
    if let Some(claim) = claim
        && let Err(error) = claim(session_id).await
    {
        tracing::warn!(
            id = %lease.item.id,
            %error,
            "feedback: triaging without the application's tools"
        );
    }
    submit_generation(
        client,
        session_id,
        &lease.item,
        lease.instructions.as_deref(),
        lease.generation,
    )
    .await
    .map_err(|failure| match failure {
        SubmitFailure::Transient(reason) => AttemptError::Failed(AttemptFailure {
            reason,
            retry: true,
        }),
        SubmitFailure::Invalid(reason) | SubmitFailure::Refused(reason) => {
            AttemptError::Failed(AttemptFailure {
                reason,
                retry: false,
            })
        }
        SubmitFailure::Unwritable(reason) => AttemptError::Unwritable {
            session_id: session_id.to_string(),
            reason,
        },
        SubmitFailure::OwnedElsewhere(reason) => AttemptError::OwnedElsewhere {
            session_id: session_id.to_string(),
            reason,
        },
    })
}

/// Failed attempts, counting this one, after which an item whose intake session another daemon
/// owns is blocked rather than retried. Brief contention, such as another daemon observing the
/// session, clears within the first retries; an owner that holds on needs someone to act.
const OWNED_ELSEWHERE_ATTEMPTS: u32 = 3;

/// The failure for an intake session owned by another daemon: retried a few times, then
/// blocked with the steps that free the session, instead of retrying indefinitely.
fn owned_elsewhere_failure(lease: &TriageLease, session_id: &str, reason: &str) -> AttemptFailure {
    let attempts = lease
        .item
        .triage_dispatch
        .as_ref()
        .map_or(0, |dispatch| dispatch.attempts)
        .saturating_add(1);
    let retry = attempts < OWNED_ELSEWHERE_ATTEMPTS;
    let outcome = if retry {
        format!("retrying (attempt {attempts} of {OWNED_ELSEWHERE_ATTEMPTS})")
    } else {
        format!(
            "stopped after {attempts} attempts; run `bcode feedback triage {}` once it is free",
            lease.item.id
        )
    };
    AttemptFailure {
        reason: owned_elsewhere_reason(session_id, reason, &outcome),
        retry,
    }
}

/// Why nothing can be delivered while another daemon owns the intake session, what happens
/// next, and the steps that free it.
pub(crate) fn owned_elsewhere_reason(session_id: &str, reason: &str, outcome: &str) -> String {
    format!(
        "the intake session {session_id} is open in another Bcode daemon, often a different \
         Bcode build sharing this state directory ({reason}); {outcome}. Find its owner with \
         `bcode session diagnose {session_id}` and release it with `bcode session \
         release-owner {session_id}` run from the owner's own Bcode build"
    )
}

/// A dispatcher name starting with `kind`, distinct for each call in this process.
#[must_use]
pub fn holder(kind: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis());
    format!(
        "{kind}-{}-{started}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

fn lease_ms() -> u64 {
    u64::try_from(DELIVERY_LEASE.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use bcode_feedback_models::{
        FeedbackId, FeedbackItem, FeedbackStatus, TriageDispatch, TriageDispatchState, TriageLease,
        TriageState,
    };

    use super::{OWNED_ELSEWHERE_ATTEMPTS, owned_elsewhere_failure};

    fn lease(attempts: u32) -> TriageLease {
        TriageLease {
            item: FeedbackItem {
                id: FeedbackId(23),
                app: "bcode".into(),
                text: "intake stuck".into(),
                facets: Vec::new(),
                created_at_ms: 0,
                updated_at_ms: 0,
                triage_state: TriageState::Pending,
                triage: None,
                status: FeedbackStatus::Open,
                status_change: None,
                links: Vec::new(),
                attachments: Vec::new(),
                triage_dispatch: Some(TriageDispatch {
                    state: TriageDispatchState::Queued,
                    generation: 1,
                    attempts,
                    requested_at_ms: 0,
                    updated_at_ms: 0,
                    next_attempt_at_ms: None,
                    last_error: None,
                    blocked_reason: None,
                    session_id: None,
                    turn_id: None,
                }),
                overrides: bcode_feedback_models::TriageOverrides::default(),
                answers: Vec::new(),
                history: Vec::new(),
                reporter: None,
                fingerprint: None,
                occurrence_summary: None,
                merged_into: None,
                suspected_regression: false,
                occurrences: Vec::new(),
            },
            generation: 1,
            instructions: None,
            holder: "test".into(),
        }
    }

    #[test]
    fn an_intake_session_owned_elsewhere_is_retried_briefly_then_blocked_with_recovery_steps() {
        let session = "5508658a-c4b6-4ef4-a4ae-086d71babd79";
        let first = owned_elsewhere_failure(&lease(0), session, "owned by another daemon");
        assert!(first.retry, "brief contention must be retried");

        let last = owned_elsewhere_failure(
            &lease(OWNED_ELSEWHERE_ATTEMPTS - 1),
            session,
            "owned by another daemon",
        );
        assert!(
            !last.retry,
            "a held intake session must not be retried forever"
        );
        for step in [
            format!("bcode session diagnose {session}"),
            format!("bcode session release-owner {session}"),
            "bcode feedback triage fb-23".to_owned(),
            "owned by another daemon".to_owned(),
        ] {
            assert!(
                last.reason.contains(&step),
                "{step} missing: {}",
                last.reason
            );
        }
    }

    #[test]
    fn ownership_codes_are_told_apart_from_unwritable_ones() {
        for code in ["session_active_elsewhere", "session_database_locked"] {
            assert!(crate::is_owned_elsewhere_session_code(code));
            assert!(!crate::is_unwritable_session_code(code));
        }
        assert!(!crate::is_owned_elsewhere_session_code("session_not_found"));
    }
}
