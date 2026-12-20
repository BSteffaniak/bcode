//! Child-outcome producer of session notifications.
//!
//! When a delegated child's turn settles, fails, is interrupted, or starts waiting on the user,
//! the host verifies the child's canonical delegation link and asks the plugin that delegated
//! the child (the producer retained in its delegation intent) to word a notification through
//! [`bcode_plugin_sdk::child_outcome`]. The notification goes to the verified parent only,
//! never to a session named by a plugin, and at most once per child turn and outcome. An outcome
//! the parent already saw in a `harness.wait` or `harness.result` answer is not delivered, and
//! is withdrawn when it is still pending ([`observed`]).
//!
//! Detection is host-owned because neither trigger fits the settled-turn observer contract: an
//! interrupted turn's observers are cancelled before they may request application work, and
//! waiting on the user is not a settlement. Whether to notify and the wording stay with the
//! delegating plugin.

use super::ServerState;
use super::session_notifications::{self, Delivery, SessionNotification};
use bcode_plugin::PluginInvocationScope;
use bcode_plugin_sdk::ServiceCancellation;
use bcode_plugin_sdk::child_outcome::{
    ChildOutcome, ComposeRequest, ComposeResponse, MAX_RESULT_PREVIEW_BYTES, contract,
};
use bcode_session_models::delegation::bounded_single_line;
use bcode_session_models::{ModelTurnOutcome, SessionId};
use std::collections::{BTreeSet, VecDeque};
use std::sync::Mutex as StdMutex;
use std::time::Duration;

/// Deadline for the delegating plugin to word a notification.
const COMPOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// Most observed outcomes remembered; the oldest are forgotten first.
const MAX_OBSERVED: usize = 4096;

/// Child outcomes parents already saw in a `harness.wait` or `harness.result` answer, so their
/// notifications are not delivered as well.
///
/// Daemon memory is enough. A notification is produced only by the daemon that persisted the
/// child's settlement (or registered its prompt), right after doing so; a restarted daemon does
/// not produce it again. A notification delivered before the parent observed the outcome is a
/// durable submission, and withdrawing it cancels it durably. So a restart can at most lose a
/// suppression whose notification would never have been produced, except for a prompt a restarted
/// daemon registers again, which may then be reported once more.
#[derive(Debug, Default)]
pub struct ObservedOutcomes {
    inner: StdMutex<Observed>,
}

/// Observed `(parent, key)` pairs and their insertion order, for forgetting the oldest.
#[derive(Debug, Default)]
struct Observed {
    keys: BTreeSet<(SessionId, String)>,
    order: VecDeque<(SessionId, String)>,
}

impl ObservedOutcomes {
    fn lock(&self) -> std::sync::MutexGuard<'_, Observed> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn insert(&self, parent: SessionId, key: String) {
        let mut observed = self.lock();
        if observed.keys.insert((parent, key.clone())) {
            observed.order.push_back((parent, key));
            while observed.order.len() > MAX_OBSERVED {
                if let Some(oldest) = observed.order.pop_front() {
                    observed.keys.remove(&oldest);
                }
            }
        }
        drop(observed);
    }

    fn contains(&self, parent: SessionId, key: &str) -> bool {
        self.lock().keys.contains(&(parent, key.to_owned()))
    }
}

/// Idempotency key of the notification reporting `child`'s `outcome` of turn `turn_id`.
fn outcome_key(child: SessionId, turn_id: &str, outcome: ChildOutcome) -> String {
    format!("child:{child}:{turn_id}:{}", outcome.as_str())
}

/// The verified `parent` saw `child`'s `outcome` of turn `turn_id` in a wait or result answer:
/// its notification, from the delegating `producer`, is not delivered, and is withdrawn when it
/// is already pending.
pub async fn observed(
    state: &ServerState,
    parent: SessionId,
    child: SessionId,
    producer: &str,
    turn_id: &str,
    outcome: ChildOutcome,
) {
    let key = outcome_key(child, turn_id, outcome);
    // Recorded before withdrawing: a delivery racing with this either sees the record
    // afterwards and withdraws itself, or completed before and is withdrawn here.
    state.observed_child_outcomes.insert(parent, key.clone());
    match session_notifications::withdraw(state, parent, producer, &key).await {
        Ok(true) => {
            tracing::debug!(%parent, %child, turn_id, ?outcome, "observed child outcome notification withdrawn");
        }
        Ok(false) => {}
        Err(reason) => {
            tracing::warn!(%parent, %child, turn_id, ?outcome, reason, "observed child outcome notification not withdrawn");
        }
    }
}

/// The child outcome a settled turn reports.
#[must_use]
pub const fn settled_outcome(outcome: ModelTurnOutcome) -> ChildOutcome {
    match outcome {
        ModelTurnOutcome::Completed => ChildOutcome::Settled,
        ModelTurnOutcome::Cancelled => ChildOutcome::Interrupted,
        ModelTurnOutcome::Error
        | ModelTurnOutcome::IdleTimeout
        | ModelTurnOutcome::ToolRoundLimitReached
        | ModelTurnOutcome::ProviderUnavailable => ChildOutcome::Failed,
    }
}

/// Notify the parent of a delegated child whose turn `turn_id` settled with `outcome`, after
/// the settlement was persisted. Sessions that are not delegated children are ignored.
pub async fn after_settlement(
    state: &ServerState,
    child: SessionId,
    turn_id: &str,
    outcome: ModelTurnOutcome,
) {
    report(state, child, turn_id, settled_outcome(outcome)).await;
}

/// Notify the parent of a delegated child whose current turn started waiting on the user.
///
/// Runs detached when the state is shared so the child's interaction is not held up.
pub fn waiting_on_user(state: &ServerState, child: SessionId) {
    let Some(shared) = state.shared() else {
        return;
    };
    tokio::spawn(async move {
        let Some(turn) = shared.session_current_turn(child).await else {
            return;
        };
        report(&shared, child, &turn.turn_id, ChildOutcome::WaitingOnUser).await;
    });
}

async fn report(state: &ServerState, child: SessionId, turn_id: &str, outcome: ChildOutcome) {
    match Box::pin(notify(state, child, turn_id, outcome)).await {
        Ok(Some(delivery)) => {
            tracing::debug!(%child, turn_id, ?outcome, ?delivery, "child outcome notification");
        }
        Ok(None) => {}
        Err(reason) => {
            tracing::warn!(%child, turn_id, ?outcome, reason, "child outcome notification not delivered");
        }
    }
}

/// Verify the delegation link, ask the delegating plugin for wording and deliver it to the
/// parent. `None` means nothing is to be sent.
///
/// # Errors
/// Returns a bounded reason when verification reads, the plugin, or delivery fail.
pub async fn notify(
    state: &ServerState,
    child: SessionId,
    turn_id: &str,
    outcome: ChildOutcome,
) -> Result<Option<Delivery>, String> {
    let Some((parent, intent)) = super::native_delegation::delegation_intent(state, child)
        .await
        .map_err(|_| "delegation link could not be read")?
    else {
        return Ok(None);
    };
    if !intent.notify_parent {
        return Ok(None);
    }
    // The retained intent and the canonical parent link must agree.
    let summary = state
        .sessions
        .session_summary_non_owning(child)
        .await
        .map_err(|_| "child session could not be read")?;
    if summary.parent_id != Some(parent) {
        return Ok(None);
    }
    let producer = intent.producer_plugin_id;
    let key = outcome_key(child, turn_id, outcome);
    if session_notifications::already_delivered(state, parent, &producer, &key).await? {
        return Ok(Some(Delivery::AlreadyDelivered));
    }
    // The parent already saw this outcome in a wait or result answer.
    if state.observed_child_outcomes.contains(parent, &key) {
        return Ok(Some(Delivery::Observed));
    }
    // "Settled" means idle: when the child already has more input, its next turn reports.
    if outcome != ChildOutcome::WaitingOnUser
        && state
            .sessions
            .pending_submissions(child, None, 1)
            .await
            .map_or(true, |pending| !pending.is_empty())
    {
        return Ok(None);
    }
    let mut child_summary = super::native_delegation::summarize(state, &summary).await;
    if let Some(result) = &child_summary.latest_result
        && result.len() > MAX_RESULT_PREVIEW_BYTES
    {
        child_summary.latest_result = Some(bounded_single_line(result, MAX_RESULT_PREVIEW_BYTES));
        child_summary.latest_result_truncated = true;
    }
    // A child whose turn ended no longer occupies a lane, even before its runtime is idle.
    let excluding = if outcome == ChildOutcome::WaitingOnUser {
        parent
    } else {
        child
    };
    let request = ComposeRequest {
        parent_session_id: parent.into(),
        child_turn_id: turn_id.to_owned(),
        outcome,
        child: child_summary.into(),
        lanes: super::outcome_ledger::lane_facts(state, parent, excluding)
            .await
            .map(Into::into),
    };
    let response: ComposeResponse = state
        .plugins
        .invoke_endpoint_scoped_cancellable::<contract::client::ComposeEndpoint>(
            &producer,
            &contract::client::ComposeRequest { request },
            PluginInvocationScope::session(parent.to_string()),
            COMPOSE_TIMEOUT,
            &ServiceCancellation::default(),
        )
        .await
        .map_err(|_| "the delegating plugin did not word the notification")?;
    if !response.is_bounded() {
        return Err("the notification exceeds its bounds".into());
    }
    let Some(notification) = response.notification else {
        return Ok(None);
    };
    let delivery = session_notifications::deliver(
        state,
        parent,
        SessionNotification {
            producer: producer.clone(),
            idempotency_key: key.clone(),
            text: notification.text,
            display_label: notification.display_label,
        },
    )
    .await?;
    // Observed while it was composed or delivered: withdraw it before a turn sees it.
    if delivery != Delivery::AlreadyDelivered
        && state.observed_child_outcomes.contains(parent, &key)
        && session_notifications::withdraw(state, parent, &producer, &key).await?
    {
        return Ok(Some(Delivery::Observed));
    }
    Ok(Some(delivery))
}
