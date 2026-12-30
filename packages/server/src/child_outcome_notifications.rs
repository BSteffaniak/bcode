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
use super::child_outcome_reminders::{self as reminders, Reminder};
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

/// What stands for the turn in the [`outcome_key`] of `request`, so that the parent is told of each
/// request that a turn waits for.
#[must_use]
pub fn asked(turn_id: &str, request: &str) -> String {
    session_notifications::digest(turn_id, request)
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
    super::harness_parent_notices::observed(state, parent, child, &key).await;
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
pub fn root(state: &ServerState) -> Option<std::path::PathBuf> {
    state.sessions.session_store_root()
}

/// Turn `turn_id` of `child`, whose agent is Bcode's own, begins: remember that its parent is to be
/// told how it ends. Sessions that are not delegated children are ignored.
pub async fn turn_begins(state: &ServerState, child: SessionId, turn_id: &str) {
    let summary = state.sessions.session_summary_non_owning(child).await;
    if !summary.is_ok_and(|summary| summary.parent_id.is_some()) {
        return;
    }
    if let Ok(Some((parent, intent))) =
        super::native_delegation::delegation_intent(state, child).await
        && intent.notify_parent
    {
        let producer = intent.producer_plugin_id;
        let reminder = Reminder::new(child, parent, producer, turn_id.to_owned());
        (state.child_outcome_reminders).expect(root(state).as_deref(), reminder, true);
    }
}

/// What became of a notice.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Told {
    /// The parent has it, or needs none.
    Yes,
    /// It has to be tried again.
    No,
    /// It waits until the parent, which works in a harness, can take it, or until the child is
    /// really finished.
    Later,
}

/// Nothing is left to tell about `turn` of `child`, or it is tried again later.
fn finish(state: &ServerState, child: SessionId, turn: &str, told: Told) {
    let reminders = &state.child_outcome_reminders;
    match told {
        Told::Yes => reminders.done(root(state).as_deref(), child, turn),
        Told::No => reminders.again(child, true),
        Told::Later => {}
    }
}

/// Whether a child whose turn ended with `outcome` goes on, because its own children still work. It
/// is told how they end, so its parent is told later. Looks at it again if so.
async fn goes_on_with_children(
    state: &ServerState,
    child: SessionId,
    outcome: ChildOutcome,
) -> bool {
    let goes_on = outcome == ChildOutcome::Settled
        && super::harness_parent_notices::is_not_finished(state, child).await;
    if goes_on {
        state.child_outcome_reminders.again(child, false);
    }
    goes_on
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
    if goes_on_with_children(state, child, outcome).await {
        return;
    }
    let notice = notify(state, child, turn_id, outcome);
    let told = report(child, turn_id, outcome, notice).await;
    finish(state, child, turn_id, told);
}

/// Notify the parent of a delegated child whose current turn started waiting on the user for the answer
/// to `request`.
///
/// Runs detached when the state is shared so the child's interaction is not held up.
pub fn waiting_on_user(state: &ServerState, child: SessionId, request: &str) {
    let Some(shared) = state.shared() else {
        return;
    };
    let request = request.to_owned();
    tokio::spawn(async move {
        let Some(turn) = shared.session_current_turn(child).await else {
            return;
        };
        ask(&shared, child, &turn.turn_id, &request).await;
    });
}

/// Tell the parent of `child` that its turn waits for the answer to `request`.
async fn ask(state: &ServerState, child: SessionId, turn_id: &str, request: &str) {
    let reminders = &state.child_outcome_reminders;
    let requests = [request.to_owned()];
    reminders.asks(child, &requests);
    let outcome = ChildOutcome::WaitingOnUser;
    let notice = notify_about(state, child, turn_id, outcome, Some(request));
    if report(child, turn_id, outcome, notice).await == Told::No {
        reminders.not_asked(child, &requests);
        reminders.again(child, true);
    }
}

/// Log what became of a notice.
async fn report(
    child: SessionId,
    turn_id: &str,
    outcome: ChildOutcome,
    notice: impl Future<Output = Result<Option<Delivery>, String>> + Send,
) -> Told {
    match Box::pin(notice).await {
        Ok(Some(delivery)) => {
            tracing::debug!(%child, turn_id, ?outcome, ?delivery, "child outcome notification");
            if delivery == Delivery::Held {
                return Told::Later;
            }
        }
        Ok(None) => {}
        Err(reason) => {
            tracing::warn!(%child, turn_id, ?outcome, reason, "child outcome notification not delivered");
            return Told::No;
        }
    }
    Told::Yes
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
    notify_about(state, child, turn_id, outcome, None).await
}

/// [`notify`], about the `request` that the child waits for if that is the `outcome`.
async fn notify_about(
    state: &ServerState,
    child: SessionId,
    turn_id: &str,
    outcome: ChildOutcome,
    request: Option<&str>,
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
    let key = request.map_or_else(
        || outcome_key(child, turn_id, outcome),
        |request| outcome_key(child, &asked(turn_id, request), outcome),
    );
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
        && !super::native_delegation::cut_off(state, child).await
    {
        return Ok(None);
    }
    let summary = super::native_delegation::summarize(state, &summary).await;
    tell(state, parent, producer, turn_id, key, outcome, summary).await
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

/// Have `producer` word the `outcome` of a child of the verified `parent`, and deliver that once for
/// `key`.
async fn tell(
    state: &ServerState,
    parent: SessionId,
    producer: String,
    turn_id: &str,
    key: String,
    outcome: ChildOutcome,
    mut child_summary: NativeChildSummary,
) -> Result<Option<Delivery>, String> {
    let child = child_summary.session_id;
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
    if super::harness_wake::is_harnessed(state, parent).await {
        let news = reminders::News {
            key,
            text: notification.text,
            label: notification.display_label,
            ends: outcome != ChildOutcome::WaitingOnUser,
        };
        let held = super::harness_parent_notices::hold(state, parent, child, news).await;
        return Ok(Some(held));
    }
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

/// A message for a managed child on its way, which its parent is to be told the outcome of. The
/// child counts as having it once this is dropped, also when nobody waits for the answer any more.
pub struct Expected {
    state: Arc<ServerState>,
    child: SessionId,
    turn: String,
    earlier: Option<Reminder>,
    refused: bool,
}

/// `parent` is about to give `child`, whose agent works in a harness, the message `submission_id`
/// through the plugin `producer`. `None` when it is not its child.
pub async fn submission_begins(
    state: &Arc<ServerState>,
    parent: SessionId,
    producer: &str,
    child: SessionId,
    submission_id: &str,
) -> Option<Expected> {
    if !matches!(child_of(state, child, parent).await, Ok(Some(_))) {
        return None;
    }
    let turn = submission_id.to_owned();
    let reminder = Reminder::new(child, parent, producer.to_owned(), turn.clone());
    let earlier = (state.child_outcome_reminders).expect(root(state).as_deref(), reminder, false);
    Some(Expected {
        state: Arc::clone(state),
        child,
        turn,
        earlier,
        refused: false,
    })
}

impl Expected {
    /// The child certainly did not get the message.
    pub const fn refused(&mut self) {
        self.refused = true;
    }
}

impl Drop for Expected {
    fn drop(&mut self) {
        let root = root(&self.state);
        let reminders = &self.state.child_outcome_reminders;
        if self.refused {
            reminders.done(root.as_deref(), self.child, &self.turn);
            // What the child got before is still to be told.
            let Some(earlier) = self.earlier.take() else {
                return;
            };
            reminders.expect(root.as_deref(), earlier, true);
        } else {
            reminders.begun(self.child, &self.turn);
        }
        // What it did meanwhile is told now.
        let (state, child) = (Arc::clone(&self.state), self.child);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { after_harness_page(&state, child, false).await });
        }
    }
}

/// Tell the parent of a managed child what the last page of its agent, which is recorded, means: it
/// waits for an answer, or came to rest. With `attended` a client sends the input that is queued.
pub async fn after_harness_page(state: &ServerState, child: SessionId, attended: bool) {
    look(state, child, ManagedDelegationAgent::Here, attended).await;
}

/// Tell the parent of a managed child whose agent is at `place` what is to be told now, or look
/// again later. Each notice is sent once, however often this looks.
async fn look(
    state: &ServerState,
    child: SessionId,
    mut place: ManagedDelegationAgent,
    attended: bool,
) {
    let reminders = &state.child_outcome_reminders;
    let Some(reminder) = reminders.get(child).filter(|_| !reminders.has_ended(child)) else {
        return;
    };
    match place {
        // Whoever has the agent tells it, unless that daemon ends first.
        ManagedDelegationAgent::Elsewhere => return reminders.again(child, false),
        // Whether it waits for its usage limit has to be known first.
        ManagedDelegationAgent::Gone => {
            state.usage_limits.adopt(crate::current_unix_millis());
        }
        ManagedDelegationAgent::Here => {
            let Some(backend) = state.managed_sessions.get() else {
                return;
            };
            if waits_for_answer(backend.as_ref(), child) {
                return tell_questions(state, &reminder).await;
            }
            if backend.native_session_lost(child) {
                place = ManagedDelegationAgent::Gone;
            } else if backend.native_session_busy(child) {
                // The page that ends its work tells it. This is for one that never comes.
                return reminders.again(child, false);
            }
        }
    }
    if (state.usage_limits).goes_on(child, crate::current_unix_millis()) {
        // It goes on by itself, unless somebody cancels that.
        return reminders.again(child, false);
    }
    let list = bcode_session::NativeInputQueueChange::List;
    if attended
        && (state.sessions.native_input_queue(child, list).await).is_ok_and(|held| !held.is_empty())
    {
        return;
    }
    let told = tell_harness_end(state, &reminder, place).await;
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

/// The requests that `child` waits for.
pub async fn requests(state: &ServerState, child: SessionId) -> Vec<String> {
    let pending = super::native_delegation::pending_interactions(state, child).await;
    pending.into_iter().map(|one| one.request_id).collect()
}

/// Tell of the requests of a managed child that its parent was not told of, with one notice.
async fn tell_questions(state: &ServerState, reminder: &Reminder) {
    let (child, reminders) = (reminder.child_id, &state.child_outcome_reminders);
    let requests = requests(state, child).await;
    if requests.is_empty() {
        return reminders.again(child, false);
    }
    let new = reminders.asks(child, &requests);
    let Some(first) = new.first() else {
        return;
    };
    let outcome = ChildOutcome::WaitingOnUser;
    let notice = notify_harness(state, reminder, News::Asks(first));
    if report(child, &reminder.turn, outcome, notice).await == Told::No {
        reminders.not_asked(child, &new);
        reminders.again(child, true);
    }
}

/// Tell how the last turn of a managed child at rest ended.
async fn tell_harness_end(
    state: &ServerState,
    reminder: &Reminder,
    place: ManagedDelegationAgent,
) -> Told {
    let child = reminder.child_id;
    let last = match state.sessions.external_harness_last_turn(child).await {
        Ok(last) => last,
        Err(error) => {
            tracing::warn!(%child, %error, "the end of a child's turn could not be read");
            return Told::No;
        }
    };
    let (outcome, turn) = harness_end(&last, &reminder.turn, place);
    // What its children did brings back one that was cut off, but not one that somebody stopped.
    let ended = match last.over {
        Some(true) => outcome,
        _ => ChildOutcome::Settled,
    };
    if goes_on_with_children(state, child, ended).await {
        return Told::Later;
    }
    let notice = notify_harness(state, reminder, News::Rests(&last, place));
    report(child, turn, outcome, notice).await
}

/// How the last turn of a managed child at rest ended, and the submission that began it.
fn harness_end<'a>(
    last: &'a ExternalHarnessLastTurn,
    expected: &'a str,
    place: ManagedDelegationAgent,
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
        // An agent that is here and rests was not cut off.
        _ if place == ManagedDelegationAgent::Here => (ChildOutcome::Settled, expected),
        _ => (ChildOutcome::Interrupted, expected),
    }
}

/// What the parent of a managed child is told.
#[derive(Clone, Copy)]
enum News<'a> {
    /// It waits for the answer to this request, and maybe to others.
    Asks(&'a str),
    /// It rests, its last turn ended so, and its agent is there.
    Rests(&'a ExternalHarnessLastTurn, ManagedDelegationAgent),
}

/// As [`notify`], for a child whose agent works in a harness.
async fn notify_harness(
    state: &ServerState,
    reminder: &Reminder,
    news: News<'_>,
) -> Result<Option<Delivery>, String> {
    let (child, parent) = (reminder.child_id, reminder.parent_id);
    let Some(session) = child_of(state, child, parent).await? else {
        return Ok(None);
    };
    let (outcome, turn, last) = match news {
        News::Asks(_) => (ChildOutcome::WaitingOnUser, reminder.turn.as_str(), None),
        News::Rests(last, place) => {
            let (outcome, turn) = harness_end(last, &reminder.turn, place);
            (outcome, turn, Some(last))
        }
    };
    let key = match news {
        News::Asks(request) => outcome_key(child, &asked(turn, request), outcome),
        News::Rests(..) => outcome_key(child, turn, outcome),
    };
    let producer = reminder.producer_plugin_id.clone();
    if let Some(delivery) = known(state, parent, &producer, &key).await? {
        return Ok(Some(delivery));
    }
    let end_is_known = last.is_none_or(|last| last.over == Some(true));
    let summary = NativeChildSummary {
        session_id: child,
        title: (session.title()).map(|title| bounded_single_line(title, MAX_TITLE_BYTES)),
        status: match outcome {
            ChildOutcome::Settled if !end_is_known => NativeChildStatus::Unknown,
            ChildOutcome::Settled => NativeChildStatus::Settled,
            ChildOutcome::Failed => NativeChildStatus::Failed,
            ChildOutcome::Interrupted => NativeChildStatus::Interrupted,
            ChildOutcome::WaitingOnUser => NativeChildStatus::NeedsAttention,
        },
        latest_result: (last.filter(|_| end_is_known))
            .and_then(|last| last.ended.as_ref()?.text.clone()),
        latest_result_truncated: false,
        failure: None,
        pending: super::native_delegation::pending_interactions(state, child).await,
        issue: (!end_is_known).then(|| NO_END.to_owned()),
        working_directory: None,
    };
    tell(state, parent, producer, turn, key, outcome, summary).await
}

/// What a page of a managed child's history certainly shows, if it is read to the end afterwards.
pub struct Shown {
    turn: String,
    outcome: ChildOutcome,
    requests: Vec<String>,
}

/// What `child` waits for now, or how its `last` turn ended. To be asked before the page is read:
/// what happens after that is still to be told.
pub async fn shown_by_history(
    state: &ServerState,
    child: SessionId,
    last: &ExternalHarnessLastTurn,
) -> Option<Shown> {
    let backend = state.managed_sessions.get();
    if backend.is_some_and(|backend| waits_for_answer(backend.as_ref(), child)) {
        return Some(Shown {
            turn: state.child_outcome_reminders.get(child)?.turn,
            outcome: ChildOutcome::WaitingOnUser,
            requests: requests(state, child).await,
        });
    }
    if last.over != Some(true) || backend.is_some_and(|backend| backend.native_session_busy(child))
    {
        return None;
    }
    let (outcome, turn) = harness_end(last, "", ManagedDelegationAgent::Here);
    Some(Shown {
        turn: turn.to_owned(),
        outcome,
        requests: Vec::new(),
    })
}

/// `parent` read the history of its managed `child` to the end through `producer`, so it needs no
/// notice of what that has `shown`.
pub async fn harness_result_read(
    state: &ServerState,
    parent: SessionId,
    producer: &str,
    child: SessionId,
    shown: Shown,
) {
    let Shown {
        turn,
        outcome,
        requests,
    } = shown;
    if outcome != ChildOutcome::WaitingOnUser {
        return observed(state, parent, child, producer, &turn, outcome).await;
    }
    state.child_outcome_reminders.asks(child, &requests);
    for request in &requests {
        let turn = asked(&turn, request);
        observed(state, parent, child, producer, &turn, outcome).await;
    }
}

/// Look at every child that has a stored reminder and is not known to this daemon, and at those that
/// are due: their parents could not be told, or another daemon had them. The scan is bounded and
/// replays no history.
async fn look_at_stored(state: &ServerState, now: std::time::Instant) {
    let reminders = &state.child_outcome_reminders;
    let mut children = reminders.due(now);
    if let Some(root) = root(state) {
        let known = reminders.known();
        let stored = tokio::task::spawn_blocking(move || reminders::others(&root, &known)).await;
        for reminder in stored.unwrap_or_default() {
            let child = reminder.child_id;
            if reminders.watch(reminder) {
                children.push(child);
            }
        }
    }
    for child in children {
        if (state.shutdown_requested).load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        look_again(state, child).await;
    }
}

/// Tell the parents that ended daemons did not get to tell. From now on [`look_regularly`] looks too.
pub async fn recover(state: &ServerState) {
    look_at_stored(state, std::time::Instant::now()).await;
    state.child_outcome_reminders.recovered();
}

/// Part of the regular look for what ended daemons left. It does nothing before the turns that go on
/// after a start are known.
pub fn look_regularly(state: &Arc<ServerState>, now: std::time::Instant) {
    if state.child_outcome_reminders.are_recovered() {
        let state = Arc::clone(state);
        tokio::spawn(async move { look_at_stored(&state, now).await });
    }
}

async fn look_again(state: &ServerState, child: SessionId) {
    let reminders = &state.child_outcome_reminders;
    let Some(reminder) = reminders.get(child) else {
        return;
    };
    if reminders.has_news(reminder.parent_id) {
        reminders.again(child, false);
        Box::pin(super::harness_parent_notices::flush(
            state,
            reminder.parent_id,
        ))
        .await;
        if reminders.has_ended(child) {
            return;
        }
    }
    let root = root(state);
    let place = crate::harness_dispatch::agent_place(state, child).await;
    if place != ManagedDelegationAgent::Here
        && let Some(root) = &root
    {
        // The daemon that had the agent may have told it, or given it another message.
        let stored = reminders::stored(root, child);
        if stored.as_ref() != Some(&reminder) {
            reminders.forget(child);
            if let Some(stored) = stored {
                reminders.watch(stored);
                reminders.again(child, false);
            }
            return;
        }
    }
    for session in [child, reminder.parent_id] {
        if matches!(
            state.sessions.session_summary_non_owning(session).await,
            Err(bcode_session::SessionError::NotFound(_))
        ) {
            reminders.done(root.as_deref(), child, &reminder.turn);
            return;
        }
    }
    if matches!(
        state.sessions.session_external_harness_state(child).await,
        Ok(None)
    ) {
        Box::pin(look_at_own(state, &reminder, place)).await;
    } else {
        Box::pin(look(state, child, place, false)).await;
    }
}

/// As [`look`], for a child whose agent is Bcode's own.
async fn look_at_own(state: &ServerState, reminder: &Reminder, place: ManagedDelegationAgent) {
    let (child, reminders) = (reminder.child_id, &state.child_outcome_reminders);
    if place == ManagedDelegationAgent::Elsewhere {
        return reminders.again(child, false);
    }
    if let Some(turn) = state.session_current_turn(child).await {
        // It tells its end itself, and a question when it is asked.
        let requests = requests(state, child).await;
        for request in reminders.asks(child, &requests) {
            ask(state, child, &turn.turn_id, &request).await;
        }
        return;
    }
    let ended = super::native_delegation::ended_turn(state, child, &reminder.turn).await;
    let Some((ended, outcome)) = ended else {
        // One is about to begin, or its history cannot be read now.
        return reminders.again(child, true);
    };
    if goes_on_with_children(state, child, outcome).await {
        return;
    }
    let told = report(
        child,
        &ended,
        outcome,
        notify(state, child, &ended, outcome),
    )
    .await;
    finish(state, child, &reminder.turn, told);
}
