//! Child-outcome producer of session notifications.
//!
//! When a delegated child's turn settles, fails, is interrupted, or starts waiting on the user,
//! the host verifies the child's canonical delegation link and asks the plugin that delegated
//! the child (the producer retained in its delegation intent) to word a notification through
//! [`bcode_plugin_sdk::child_outcome`]. The notification goes to the verified parent only,
//! never to a session named by a plugin, and at most once per child turn and outcome.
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
    ChildOutcome, ComposeRequest, ComposeResponse, INTERFACE_ID, MAX_RESULT_PREVIEW_BYTES,
    OP_COMPOSE,
};
use bcode_session_models::delegation::bounded_single_line;
use bcode_session_models::{ModelTurnOutcome, SessionId};
use std::time::Duration;

/// Deadline for the delegating plugin to word a notification.
const COMPOSE_TIMEOUT: Duration = Duration::from_secs(5);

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
    let key = format!("child:{child}:{turn_id}:{}", outcome.as_str());
    if session_notifications::already_delivered(state, parent, &producer, &key).await? {
        return Ok(Some(Delivery::AlreadyDelivered));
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
    let request = ComposeRequest {
        parent_session_id: parent,
        child_turn_id: turn_id.to_owned(),
        outcome,
        child: child_summary,
    };
    let response: ComposeResponse = state
        .plugins
        .invoke_service_json_scoped_cancellable(
            &producer,
            INTERFACE_ID,
            OP_COMPOSE,
            &request,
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
    session_notifications::deliver(
        state,
        parent,
        SessionNotification {
            producer,
            idempotency_key: key,
            text: notification.text,
            display_label: notification.display_label,
        },
    )
    .await
    .map(Some)
}
