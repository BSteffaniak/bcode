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
//!
//! A managed child, whose agent works in a harness, has no turns of Bcode's own. Its outcomes are
//! told when a recorded page of its agent shows that it waits for an answer or came to rest
//! ([`after_harness_page`]), for what its parent last gave it.
//!
//! Until the parent was told, a reminder says so ([`super::child_outcome_reminders`]), so that the
//! next daemon tells what one that ended did not ([`recover`]).

use super::ServerState;
use super::child_outcome_reminders::{self as reminders, Kind, Reminder};
use super::harness_dispatch::ManagedSessionBackend;
use super::session_notifications::{self, Delivery, SessionNotification};
use bcode_harness_models::HarnessTerminalDisposition;
use bcode_plugin::PluginInvocationScope;
use bcode_plugin_sdk::ServiceCancellation;
use bcode_plugin_sdk::child_outcome::{
    ChildOutcome, ComposeRequest, ComposeResponse, MAX_RESULT_PREVIEW_BYTES, contract,
};
use bcode_plugin_sdk::managed_session::ManagedDelegationAgent;
use bcode_session_models::delegation::{
    NativeChildStatus, NativeChildSummary, bounded_single_line,
};
use bcode_session_models::external_harness::ExternalHarnessLastTurn;
use bcode_session_models::{ModelTurnOutcome, SessionActivityState, SessionId, SessionSummary};
use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

/// Deadline for the delegating plugin to word a notification.
const COMPOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// Most observed outcomes remembered; the oldest are forgotten first.
const MAX_OBSERVED: usize = 4096;
/// Most of a child's title that a summary carries.
const MAX_TITLE_BYTES: usize = 256;
/// What is said of a managed child at rest whose last turn has no recorded end.
const NO_END: &str = "the end of its turn is not recorded, so what it did may have taken effect; look at that with harness.result before its work is started again";

/// Child outcomes parents already saw in a `harness.wait` or `harness.result` answer, so their
/// notifications are not delivered as well.
///
/// Daemon memory is enough. A notification delivered before the parent observed the outcome is a
/// durable submission, and withdrawing it cancels it durably. A restart can lose a suppression
/// only between the parent's look and the end of the child's report, or for a prompt that the
/// restarted daemon registers again: the parent may then be told once what it saw.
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

/// The store root that keeps the reminders of what is still to be told.
fn root(state: &ServerState) -> Option<std::path::PathBuf> {
    state.sessions.session_store_root()
}

/// Whether `parent` can be told: the agent of a harness takes no notifications yet.
async fn takes_notices(state: &ServerState, parent: SessionId) -> bool {
    matches!(
        state.sessions.session_external_harness_state(parent).await,
        Ok(None)
    )
}

/// Notify the parent of a delegated child whose turn `turn_id` settled with `outcome`, after
/// the settlement was persisted. Sessions that are not delegated children are ignored.
pub async fn after_settlement(
    state: &ServerState,
    child: SessionId,
    turn_id: &str,
    outcome: ModelTurnOutcome,
) {
    let outcome = settled_outcome(outcome);
    let notice = notify(state, child, turn_id, outcome);
    report(child, turn_id, outcome, notice).await;
}

/// Nothing is left to tell about `turn` of `child`, or the next daemon tries again.
fn finish(state: &ServerState, child: SessionId, turn: &str, told: bool) {
    if told {
        (state.child_outcome_reminders).done(root(state).as_deref(), child, turn);
    } else {
        state.child_outcome_reminders.leave(child, turn);
    }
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
        let outcome = ChildOutcome::WaitingOnUser;
        let notice = notify(&shared, child, &turn.turn_id, outcome);
        report(child, &turn.turn_id, outcome, notice).await;
    });
}

/// Log what became of a notice. `false` when it has to be tried again.
async fn report(
    child: SessionId,
    turn_id: &str,
    outcome: ChildOutcome,
    notice: impl Future<Output = Result<Option<Delivery>, String>> + Send,
) -> bool {
    match Box::pin(notice).await {
        Ok(Some(delivery)) => {
            tracing::debug!(%child, turn_id, ?outcome, ?delivery, "child outcome notification");
        }
        Ok(None) => {}
        Err(reason) => {
            tracing::warn!(%child, turn_id, ?outcome, reason, "child outcome notification not delivered");
            return false;
        }
    }
    true
}

/// Verify the delegation link of a child whose agent is Bcode's own, ask the delegating plugin for
/// wording and deliver it to the parent. `None` means nothing is to be sent.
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
    let Some(summary) = child_of(state, child, parent).await? else {
        return Ok(None);
    };
    let producer = intent.producer_plugin_id;
    let key = outcome_key(child, turn_id, outcome);
    if let Some(delivery) = known(state, parent, &producer, &key).await? {
        return Ok(Some(delivery));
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
    let summary = super::native_delegation::summarize(state, &summary).await;
    tell(state, parent, producer, turn_id, outcome, summary).await
}

/// `child`, if `parent` is its canonical parent.
async fn child_of(
    state: &ServerState,
    child: SessionId,
    parent: SessionId,
) -> Result<Option<SessionSummary>, String> {
    let summary = state
        .sessions
        .session_summary_non_owning(child)
        .await
        .map_err(|_| "child session could not be read")?;
    Ok((summary.parent_id == Some(parent)).then_some(summary))
}

/// What became of the notice `key` before, if `parent` needs no other.
async fn known(
    state: &ServerState,
    parent: SessionId,
    producer: &str,
    key: &str,
) -> Result<Option<Delivery>, String> {
    if session_notifications::already_delivered(state, parent, producer, key).await? {
        return Ok(Some(Delivery::AlreadyDelivered));
    }
    // The parent already saw this outcome in a wait or result answer.
    let observed = state.observed_child_outcomes.contains(parent, key);
    Ok(observed.then_some(Delivery::Observed))
}

/// Have `producer` word the `outcome` of a child of the verified `parent`, and deliver that.
async fn tell(
    state: &ServerState,
    parent: SessionId,
    producer: String,
    turn_id: &str,
    outcome: ChildOutcome,
    mut child_summary: NativeChildSummary,
) -> Result<Option<Delivery>, String> {
    let child = child_summary.session_id;
    let key = outcome_key(child, turn_id, outcome);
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

/// A message for a managed child on its way, which its parent is to be told the outcome of.
pub struct Expected {
    child: SessionId,
    turn: String,
    earlier: Option<Reminder>,
}

/// `parent` is about to give `child`, whose agent works in a harness, the message `submission_id`
/// through the plugin `producer`. `None` when that parent cannot be told.
pub async fn submission_begins(
    state: &ServerState,
    parent: SessionId,
    producer: &str,
    child: SessionId,
    submission_id: &str,
) -> Option<Expected> {
    if !takes_notices(state, parent).await
        || !matches!(child_of(state, child, parent).await, Ok(Some(_)))
    {
        return None;
    }
    let turn = submission_id.to_owned();
    let reminder = Reminder::new(
        child,
        parent,
        producer.to_owned(),
        Kind::Harness,
        turn.clone(),
    );
    let earlier = (state.child_outcome_reminders).expect(root(state).as_deref(), reminder, false);
    Some(Expected {
        child,
        turn,
        earlier,
    })
}

impl Expected {
    /// Whether the child has the message, as far as is known. What it did meanwhile is told now.
    pub fn given(self, state: &Arc<ServerState>, given: bool) {
        let root = root(state);
        let reminders = &state.child_outcome_reminders;
        if given {
            reminders.begun(self.child, &self.turn);
        } else {
            reminders.done(root.as_deref(), self.child, &self.turn);
            // What the child got before is still to be told.
            let Some(earlier) = self.earlier else {
                return;
            };
            reminders.expect(root.as_deref(), earlier, true);
        }
        let (state, child) = (Arc::clone(state), self.child);
        tokio::spawn(async move { after_harness_page(&state, child, false).await });
    }
}

/// Tell the parent of a managed child what the last page of its agent, which is recorded, means: it
/// waits for an answer, or came to rest. With `attended` a client sends the input that is queued.
pub async fn after_harness_page(state: &ServerState, child: SessionId, attended: bool) {
    let Some(reminder) = state.child_outcome_reminders.get(child) else {
        return;
    };
    let Some(backend) = state.managed_sessions.get() else {
        return;
    };
    if waits_for_answer(backend.as_ref(), child) {
        if state.child_outcome_reminders.begins_to_wait(child) {
            let outcome = ChildOutcome::WaitingOnUser;
            let notice = notify_harness(state, &reminder, None);
            report(child, &reminder.turn, outcome, notice).await;
        }
        return;
    }
    if backend.native_session_busy(child) || goes_on(state, child, attended).await {
        return;
    }
    let told = tell_harness_end(state, &reminder).await;
    finish(state, child, &reminder.turn, told);
}

fn waits_for_answer(backend: &dyn ManagedSessionBackend, child: SessionId) -> bool {
    backend.native_session_states(child).iter().any(|state| {
        matches!(
            state,
            SessionActivityState::PermissionWait | SessionActivityState::InputWait
        )
    })
}

/// Whether the agent of a managed child gets more input by itself.
async fn goes_on(state: &ServerState, child: SessionId, attended: bool) -> bool {
    if (state.usage_limits.waiting(child)).is_some_and(|wait| wait.continues_at_ms.is_some()) {
        return true;
    }
    let list = bcode_session::NativeInputQueueChange::List;
    attended
        && (state.sessions.native_input_queue(child, list).await).is_ok_and(|held| !held.is_empty())
}

/// Tell how the last turn of a managed child at rest ended. `false` to try again later.
async fn tell_harness_end(state: &ServerState, reminder: &Reminder) -> bool {
    let child = reminder.child_id;
    let Ok(last) = state.sessions.external_harness_last_turn(child).await else {
        tracing::warn!(%child, "the end of a child's turn could not be read");
        return false;
    };
    let (outcome, turn) = harness_outcome(&last, &reminder.turn);
    let turn = turn.to_owned();
    let notice = notify_harness(state, reminder, Some(last));
    report(child, &turn, outcome, notice).await
}

/// How the last turn of a managed child at rest ended, and the submission that began it.
fn harness_outcome<'a>(
    last: &'a ExternalHarnessLastTurn,
    expected: &'a str,
) -> (ChildOutcome, &'a str) {
    match &last.ended {
        Some(end) if last.over == Some(true) => (
            match end.disposition {
                HarnessTerminalDisposition::Completed => ChildOutcome::Settled,
                HarnessTerminalDisposition::Interrupted => ChildOutcome::Interrupted,
                HarnessTerminalDisposition::Failed => ChildOutcome::Failed,
            },
            &end.submission_id,
        ),
        _ => (ChildOutcome::Interrupted, expected),
    }
}

/// As [`notify`], for a child whose agent works in a harness: how its `last` turn ended, or without
/// one that it waits for an answer.
async fn notify_harness(
    state: &ServerState,
    reminder: &Reminder,
    last: Option<ExternalHarnessLastTurn>,
) -> Result<Option<Delivery>, String> {
    let (child, parent) = (reminder.child_id, reminder.parent_id);
    let Some(session) = child_of(state, child, parent).await? else {
        return Ok(None);
    };
    if !reminder.notify_parent {
        return Ok(None);
    }
    let (outcome, turn) = last.as_ref().map_or(
        (ChildOutcome::WaitingOnUser, reminder.turn.as_str()),
        |last| harness_outcome(last, &reminder.turn),
    );
    let producer = reminder.producer_plugin_id.clone();
    let key = outcome_key(child, turn, outcome);
    if let Some(delivery) = known(state, parent, &producer, &key).await? {
        return Ok(Some(delivery));
    }
    let is_over = last.as_ref().is_none_or(|last| last.over == Some(true));
    let summary = NativeChildSummary {
        session_id: child,
        title: (session.title()).map(|title| bounded_single_line(title, MAX_TITLE_BYTES)),
        status: match outcome {
            ChildOutcome::Settled => NativeChildStatus::Settled,
            ChildOutcome::Failed => NativeChildStatus::Failed,
            ChildOutcome::Interrupted => NativeChildStatus::Interrupted,
            ChildOutcome::WaitingOnUser => NativeChildStatus::NeedsAttention,
        },
        latest_result: (last.as_ref().filter(|_| is_over))
            .and_then(|last| last.ended.as_ref()?.text.clone()),
        latest_result_truncated: false,
        failure: None,
        pending: super::native_delegation::pending_interactions(state, child).await,
        issue: (!is_over).then(|| NO_END.to_owned()),
        working_directory: None,
    };
    tell(state, parent, producer, turn, outcome, summary).await
}

/// `parent` read the history of its managed `child` to the end through `producer`, so it needs no
/// notice of what that says.
pub async fn harness_result_read(
    state: &ServerState,
    parent: SessionId,
    producer: &str,
    child: SessionId,
    last: &ExternalHarnessLastTurn,
) {
    let backend = state.managed_sessions.get();
    if backend.is_some_and(|backend| waits_for_answer(backend.as_ref(), child)) {
        if let Some(reminder) = state.child_outcome_reminders.get(child) {
            let (turn, outcome) = (reminder.turn, ChildOutcome::WaitingOnUser);
            observed(state, parent, child, producer, &turn, outcome).await;
        }
    } else if last.over == Some(true)
        && !backend.is_some_and(|backend| backend.native_session_busy(child))
    {
        let (outcome, turn) = harness_outcome(last, "");
        observed(state, parent, child, producer, turn, outcome).await;
    }
}

/// Tell the parents that daemons before this one did not get to tell. The scan is bounded and
/// replays no history.
pub async fn recover(state: &ServerState) {
    let Some(root) = root(state) else {
        return;
    };
    let children = tokio::task::spawn_blocking(move || reminders::children(&root)).await;
    for child in children.unwrap_or_default() {
        if (state.shutdown_requested).load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        take_over(state, child).await;
    }
}

/// Tell the parent of `child` what an ended daemon was to tell, unless its turn goes on.
pub async fn take_over(state: &ServerState, child: SessionId) {
    let Some(root) = root(state) else {
        return;
    };
    let Some(reminder) = reminders::stored(&root, child) else {
        return;
    };
    if state.child_outcome_reminders.get(child).is_some() {
        return;
    }
    let read = |session| state.sessions.session_summary_non_owning(session);
    for session in [child, reminder.parent_id] {
        if matches!(
            read(session).await,
            Err(bcode_session::SessionError::NotFound(_))
        ) {
            (state.child_outcome_reminders).done(Some(&root), child, &reminder.turn);
            return;
        }
    }
    match crate::harness_dispatch::agent_place(state, child).await {
        // Whoever has the agent tells it.
        ManagedDelegationAgent::Elsewhere => return,
        ManagedDelegationAgent::Gone => {
            // Whether it waits for its usage limit has to be known first.
            state.usage_limits.adopt(crate::current_unix_millis());
            if goes_on(state, child, false).await {
                (state.child_outcome_reminders).expect(Some(&root), reminder, true);
                return;
            }
        }
        ManagedDelegationAgent::Here => {
            (state.child_outcome_reminders).expect(Some(&root), reminder, true);
            after_harness_page(state, child, false).await;
            return;
        }
    }
    if tell_harness_end(state, &reminder).await {
        (state.child_outcome_reminders).done(Some(&root), child, &reminder.turn);
    }
}
