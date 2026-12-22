//! What keeps a turn open after its model stops.
//!
//! A reply without tool calls says the model has nothing more to do *right now*; it does not say
//! the work is finished. Before a turn ends, the host looks at what is still open:
//!
//! * **Live work** of the session (active delegated children, dispatchable queued tasks, and
//!   background jobs that hold the turn). The turn sleeps without calling the model. A steering
//!   message or a notification reporting an outcome wakes it; both already reach a live turn as
//!   steering, so the model sees exactly the new information.
//! * **Unanswered background interactions**, such as a question to the user. The turn sleeps on
//!   them too, for as long as the person takes. Items that may not depend on the answer are
//!   mentioned to the model once before it does.
//! * **Open items** of the session's outcome ledger, when nothing is live. The same turn
//!   continues with a request-local host note naming them. No user message is invented.
//! * **Nothing.** The turn ends. A turn that finished a larger job is first asked once to have the
//!   result checked by a child that did not do the work ([`REVIEWED_ITEMS`]).
//!
//! Live work belongs to the session, not to the turn. When independent input is queued behind a
//! sleeping turn, the turn ends so that input runs, and that turn sleeps on the same work.
//!
//! Every continuation is bounded: sleeping costs no model calls, a turn that keeps stopping
//! without closing an item or starting work pauses visibly ([`MAX_STALLED_STOPS`]), and one turn
//! continues at most [`MAX_CONTINUATIONS`] times.

use super::{RuntimeCommandContext, ServerState, TurnCancelState};
use bcode_session_models::outcome_ledger::{OutcomeLedger, OutcomeState};
use bcode_session_models::{
    SessionEvent, SessionEventKind, SessionId, SubmissionTarget, TurnId, WorkId,
};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::time::Duration;
use tokio::time::Instant;

/// Consecutive stops without progress after which the turn pauses instead of continuing.
const MAX_STALLED_STOPS: u32 = 3;
/// Most host continuations of one turn.
const MAX_CONTINUATIONS: u32 = 64;
/// How often a sleeping turn looks for changes nobody announced.
const POLL: Duration = Duration::from_secs(1);
/// Pause after an announced change, so a burst is examined once.
const DEBOUNCE: Duration = Duration::from_millis(200);
/// How long the outcome of work that just ended may take to reach the turn.
const DELIVERY_GRACE: Duration = Duration::from_secs(8);
/// How long queued tasks count as live while no child runs.
const DISPATCH_GRACE: Duration = Duration::from_mins(1);
/// Prefix of the runtime work id of a model turn.
const MODEL_WORK: &str = "model_";
/// How the status of a sleeping turn starts.
const WAITING_FOR: &str = "waiting for ";
/// Silence after which the model is told once that its work still runs; doubles each time.
const FIRST_SILENCE: Duration = Duration::from_mins(30);
/// How far back the end of an interrupted turn is examined.
const RECOVERY_TAIL: u64 = 255;
const RECOVERY_TAIL_EVENTS: usize = 256;
/// Most children counted.
const CHILDREN_BOUND: u32 = 64;
/// Delivered items from which a job is checked by someone else before its turn ends.
const REVIEWED_ITEMS: usize = 3;
/// Most items named in one note.
const MAX_NAMED_ITEMS: usize = 16;

/// Live work of a session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Live {
    children: usize,
    jobs: usize,
    queued: usize,
    /// Interactions waiting for a person.
    questions: usize,
}

impl Live {
    const fn running(self) -> bool {
        self.children > 0 || self.jobs > 0
    }

    /// Whether something will still report, by itself or through a person.
    const fn reports(self) -> bool {
        self.running() || self.questions > 0
    }

    fn describe(self) -> String {
        let mut parts = Vec::new();
        for (count, one, many) in [
            (self.children, "delegated child", "delegated children"),
            (self.jobs, "background job", "background jobs"),
            (self.queued, "queued task", "queued tasks"),
            (self.questions, "answer", "answers"),
        ] {
            if count > 0 {
                parts.push(format!("{count} {}", if count == 1 { one } else { many }));
            }
        }
        parts.join(", ")
    }
}

/// What the ledger says when the model stops.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// Nothing open.
    Finished,
    /// Continue with this host note.
    Continue(String),
    /// Work is open, but the turn stopped making progress; the text says so to the user.
    Paused(String),
}

/// Continuation state of one turn.
#[derive(Debug)]
pub struct TurnHold {
    stalled_stops: u32,
    continuations: u32,
    /// Open item identities at the last stop.
    open: Option<BTreeSet<String>>,
    /// Blocked items whose reason the model was already asked to check.
    challenged: BTreeSet<String>,
    silence: Duration,
    /// Whether the model was told to go on with what an unanswered question leaves open.
    told_beside_question: bool,
    /// Items that were delivered before this turn.
    delivered_before: BTreeSet<String>,
    /// Whether the check of a finished larger job was asked for.
    review_asked: bool,
}

impl Default for TurnHold {
    fn default() -> Self {
        Self {
            stalled_stops: 0,
            continuations: 0,
            open: None,
            challenged: BTreeSet::new(),
            silence: FIRST_SILENCE,
            told_beside_question: false,
            delivered_before: BTreeSet::new(),
            review_asked: false,
        }
    }
}

impl TurnHold {
    /// The state of a turn that starts now.
    pub async fn starting(state: &ServerState, session_id: SessionId) -> Self {
        Self::after(load_ledger(state, session_id).await.as_ref())
    }

    fn after(ledger: Option<&OutcomeLedger>) -> Self {
        Self {
            delivered_before: delivered(ledger).map(ToOwned::to_owned).collect(),
            ..Self::default()
        }
    }

    /// The request to have a larger job checked, once, when this turn finished it.
    fn review(&mut self, ledger: Option<&OutcomeLedger>) -> Option<String> {
        if self.review_asked
            || delivered(ledger).count() < REVIEWED_ITEMS
            || delivered(ledger).all(|id| self.delivered_before.contains(id))
        {
            return None;
        }
        self.review_asked = true;
        self.continuations += 1;
        Some("Host status: every recorded outcome is delivered. Before you finish, have the result checked by someone who did not do the work: delegate to one fresh child, give it the user's original request in the user's words and where the result is, and ask it to look for anything missing, broken, untested or only partly done. Do not tell it your conclusion. Record each real gap it finds as a new item and fix it. Skip this only if such a check of the final state was already done, or if you cannot delegate; then check it yourself against the original request. Afterwards tell the user the result.".to_owned())
    }

    /// Work was started or reported since the last stop.
    const fn progressed(&mut self) {
        self.stalled_stops = 0;
    }

    /// The one note about work beside an unanswered question, before the turn sleeps on it.
    fn beside_question(&mut self, ledger: Option<&OutcomeLedger>) -> Option<String> {
        if self.told_beside_question {
            return None;
        }
        let open = ledger?
            .items
            .iter()
            .filter(|item| item.state.is_actionable())
            .take(MAX_NAMED_ITEMS)
            .collect::<Vec<_>>();
        if open.is_empty() {
            return None;
        }
        self.told_beside_question = true;
        let mut note = "Host status: you stopped while your question is unanswered, and these outcome ledger items are still open:".to_owned();
        for item in open {
            let _ = write!(note, "\n- {}: {}", item.id, item.text);
        }
        note.push_str("\nContinue with everything that does not depend on the answer. If it all does, just say so briefly: the turn then waits for the answer, which reaches you by itself.");
        Some(note)
    }

    /// Decide from the ledger while nothing is live.
    fn judge(&mut self, ledger: Option<&OutcomeLedger>) -> Verdict {
        let items = ledger.map_or(&[][..], |ledger| ledger.items.as_slice());
        let open = items
            .iter()
            .filter(|item| item.state.is_actionable())
            .collect::<Vec<_>>();
        let blocked = items
            .iter()
            .filter(|item| {
                item.state == OutcomeState::Blocked && !self.challenged.contains(&item.id)
            })
            .collect::<Vec<_>>();
        if open.is_empty() && blocked.is_empty() {
            return self
                .review(ledger)
                .map_or(Verdict::Finished, Verdict::Continue);
        }
        let ids = open
            .iter()
            .map(|item| item.id.clone())
            .collect::<BTreeSet<_>>();
        // Only closing an item counts. Rewording one, or moving it between open states, does not.
        if self
            .open
            .as_ref()
            .is_some_and(|before| !before.is_subset(&ids))
            || !blocked.is_empty()
        {
            self.progressed();
        }
        self.open = Some(ids);
        self.stalled_stops += 1;
        self.continuations += 1;
        if self.stalled_stops > MAX_STALLED_STOPS || self.continuations > MAX_CONTINUATIONS {
            let mut text =
                "Paused with unfinished work, because the turn stopped making progress:".to_owned();
            for item in open.iter().take(MAX_NAMED_ITEMS) {
                let _ = write!(text, "\n- {}: {}", item.id, item.text);
            }
            text.push_str("\nSend a message to continue.");
            return Verdict::Paused(text);
        }
        let mut note = String::new();
        if !open.is_empty() {
            note.push_str(
                "Host status: you stopped, but these outcome ledger items are still open and nothing is running for them:",
            );
            for item in open.iter().take(MAX_NAMED_ITEMS) {
                let _ = write!(
                    note,
                    "\n- {} ({}): {}",
                    item.id,
                    item.state.as_str(),
                    item.text
                );
            }
            if open.len() > MAX_NAMED_ITEMS {
                let _ = write!(note, "\n- and {} more", open.len() - MAX_NAMED_ITEMS);
            }
            note.push_str(
                "\nThe turn continues until each is closed. Work on them now, or delegate them. Mark an item delivered only when it is done without caveats; record anything left over as its own item. Remove an item that is not yours to finish. If the user asked you to stop or changed their mind, update or remove the items accordingly.",
            );
        }
        if !blocked.is_empty() {
            if !note.is_empty() {
                note.push_str("\n\n");
            }
            note.push_str("Host status: these items are recorded as blocked:");
            for item in blocked.iter().take(MAX_NAMED_ITEMS) {
                let _ = write!(
                    note,
                    "\n- {}: {} (reason: {})",
                    item.id,
                    item.text,
                    item.reason.as_deref().unwrap_or("none given")
                );
            }
            note.push_str(
                "\nCheck each reason once. An item is blocked only when it needs something that only the user or an outside party can provide. A failing build, a missing upstream change you can make, a busy machine or a hard problem is work: reopen the item and solve it, delegating if that helps. Otherwise leave it blocked and tell the user exactly what you need.",
            );
            self.challenged
                .extend(blocked.iter().map(|item| item.id.clone()));
        }
        Verdict::Continue(note)
    }
}

fn delivered(ledger: Option<&OutcomeLedger>) -> impl Iterator<Item = &str> {
    ledger
        .into_iter()
        .flat_map(|ledger| &ledger.items)
        .filter(|item| item.state == OutcomeState::Delivered)
        .map(|item| item.id.as_str())
}

/// What happens to a turn whose model stopped.
#[derive(Debug, PartialEq, Eq)]
pub enum Stop {
    /// Nothing is open, and the turn no longer accepts steering.
    End,
    /// New input was activated; call the model.
    Input,
    /// Call the model with this request-local host note.
    Note(String),
    /// The turn was cancelled.
    Cancelled,
}

/// Whether input of `target`'s live turn waits for its next round. With `from_user`, host
/// notifications do not count.
pub async fn steering_pending(
    state: &ServerState,
    session_id: SessionId,
    turn_id: &str,
    from_user: bool,
) -> bool {
    state
        .sessions
        .pending_submissions_for_turn(session_id, TurnId(turn_id.to_owned()), None, 32)
        .await
        .is_ok_and(|records| {
            records.iter().any(|record| {
                matches!(record.submission.target, SubmissionTarget::Steering { .. })
                    && !(from_user && record.submission.admission.origin.is_some())
            })
        })
}

/// Whether a message from the user waits for `session_id`'s live turn, so a tool that only waits
/// should answer early.
pub async fn user_input_waiting(state: &ServerState, session_id: SessionId) -> bool {
    match state.session_current_turn(session_id).await {
        Some(turn) => steering_pending(state, session_id, &turn.turn_id, true).await,
        None => false,
    }
}

/// Whether independent input is queued behind the live turn.
async fn independent_input_queued(state: &ServerState, session_id: SessionId) -> bool {
    state
        .sessions
        .pending_submissions(session_id, None, 32)
        .await
        .is_ok_and(|records| {
            records.iter().any(|record| {
                matches!(record.submission.target, SubmissionTarget::OwnTurn { .. })
                    && record.context_observation.is_none()
            })
        })
}

/// Live work of `session_id`, or `None` when it cannot be read.
async fn live(state: &ServerState, session_id: SessionId) -> Option<Live> {
    let children =
        super::native_delegation::active_child_ids(state, session_id, session_id, CHILDREN_BOUND)
            .await
            .ok()?
            .len();
    let queue = super::delegation_queue::load(state, session_id)
        .await
        .ok()?;
    let queued = queue.filter(|queue| !queue.paused).map_or(0, |queue| {
        queue
            .tasks
            .iter()
            .filter(|task| {
                task.state == bcode_session_models::delegation_queue::DelegationTaskState::Queued
            })
            .count()
    });
    Some(Live {
        children,
        jobs: state.background_jobs.holding_turn(session_id),
        queued,
        questions: super::background_interactions::open_background_interactions(
            state, session_id, None,
        )
        .await
        .len(),
    })
}

/// Settle what happens after the model of the current turn stopped, sleeping while live work
/// may still report.
///
/// # Errors
/// Returns the session error when steering cannot be activated or closed.
pub async fn after_model_stop(
    state: &ServerState,
    session_id: SessionId,
    context: &mut RuntimeCommandContext<'_>,
    cancel_state: &TurnCancelState,
    hold: &mut TurnHold,
) -> Result<Stop, bcode_session::SessionError> {
    let Some(turn_id) = steerable_turn(context).await else {
        return end(state, session_id, context).await;
    };
    let mut changes = state.activity_changes.subscribe();
    let started = Instant::now();
    let mut read_at = started;
    let mut last_live: Option<Live> = None;
    let mut ended_at: Option<Instant> = None;
    loop {
        super::service_runtime_priority_commands(state, session_id, context).await;
        if cancel_state.is_cancelled() {
            return Ok(Stop::Cancelled);
        }
        if steering_pending(state, session_id, &turn_id, false).await
            && super::activate_pending_steering(state, session_id, context, false).await?
        {
            hold.progressed();
            hold.silence = FIRST_SILENCE;
            hold.told_beside_question = false;
            wake(state, session_id, &turn_id, last_live).await;
            return Ok(Stop::Input);
        }
        if independent_input_queued(state, session_id).await {
            return end(state, session_id, context).await;
        }
        let current = match last_live {
            // Any session's activity announces a change; read this one's work at a steady pace.
            Some(known) if known.reports() && read_at.elapsed() < POLL => known,
            _ => {
                read_at = Instant::now();
                // Unreadable state is not idle state: a sleeping turn keeps sleeping.
                live(state, session_id)
                    .await
                    .unwrap_or_else(|| last_live.unwrap_or_default())
            }
        };
        if current.reports() || (current.queued > 0 && started.elapsed() < DISPATCH_GRACE) {
            if !current.running()
                && current.questions > 0
                && let Some(note) =
                    hold.beside_question(load_ledger(state, session_id).await.as_ref())
            {
                wake(state, session_id, &turn_id, last_live).await;
                return Ok(Stop::Note(note));
            }
            if last_live != Some(current) {
                let waiting = format!("{WAITING_FOR}{}", current.describe());
                show(state, session_id, &turn_id, waiting).await;
            }
            last_live = Some(current);
            ended_at = None;
            // A person may take any time to answer; only work can be stuck.
            if current.running() && started.elapsed() >= hold.silence {
                hold.silence = hold.silence.saturating_mul(2);
                wake(state, session_id, &turn_id, last_live).await;
                return Ok(Stop::Note(format!(
                    "Host status: you stopped and nothing was reported for {} minutes, while this is still running: {}. If that is expected, just say so briefly and the turn goes back to sleep until something is reported. If it looks stuck, inspect it, and stop or replace it.",
                    started.elapsed().as_secs() / 60,
                    current.describe()
                )));
            }
        } else if last_live.is_some()
            && ended_at.get_or_insert_with(Instant::now).elapsed() < DELIVERY_GRACE
        {
            // The outcome is delivered as steering shortly after the work ends.
        } else {
            let ledger = load_ledger(state, session_id).await;
            return match hold.judge(ledger.as_ref()) {
                Verdict::Finished => end(state, session_id, context).await,
                Verdict::Continue(note) => {
                    wake(state, session_id, &turn_id, last_live).await;
                    Ok(Stop::Note(note))
                }
                Verdict::Paused(text) => {
                    super::append_system_event(state, session_id, text).await;
                    end(state, session_id, context).await
                }
            };
        }
        next_change(state, session_id, context, cancel_state, &mut changes).await;
    }
}

async fn load_ledger(state: &ServerState, session_id: SessionId) -> Option<OutcomeLedger> {
    super::outcome_ledger::load(state, session_id)
        .await
        .ok()
        .flatten()
}

/// The live turn, when notifications can steer it. Only such turns can be woken, so only they
/// may sleep.
async fn steerable_turn(context: &RuntimeCommandContext<'_>) -> Option<String> {
    let current = context.current_turn.lock().await;
    let turn = current.as_ref()?;
    let execution = turn.execution.as_ref()?;
    let steerable = execution.correlation.is_none()
        && execution.request_context_id.is_none()
        && execution.structured_output.is_none();
    let turn_id = steerable.then(|| turn.turn_id.clone());
    drop(current);
    turn_id
}

/// Wait until something may have changed for the sleeping turn, serving its commands.
async fn next_change(
    state: &ServerState,
    session_id: SessionId,
    context: &mut RuntimeCommandContext<'_>,
    cancel_state: &TurnCancelState,
    changes: &mut tokio::sync::broadcast::Receiver<Option<SessionId>>,
) {
    tokio::select! {
        () = cancel_state.cancelled() => {}
        command = context.cancel_commands.recv() => {
            if let Some(command) = command {
                super::process_cancel_turn_command(
                    state,
                    session_id,
                    context.followup_commands,
                    context.queued_followups,
                    command,
                )
                .await;
            }
        }
        command = context.steering_commands.recv() => {
            if let Some(command) = command {
                super::process_steering_message_command(state, session_id, command).await;
            }
        }
        _ = changes.recv() => {
            tokio::time::sleep(DEBOUNCE).await;
            *changes = changes.resubscribe();
        }
        () = tokio::time::sleep(POLL) => {}
    }
}

/// Show attached clients what the turn is doing; an empty message shows its ordinary activity.
async fn show(state: &ServerState, session_id: SessionId, turn_id: &str, message: String) {
    let kind = SessionEventKind::RuntimeWorkProgress {
        work_id: WorkId::new(format!("{MODEL_WORK}{turn_id}")),
        message,
        progress_at_ms: Some(super::current_time_ms()),
        completed_units: None,
        total_units: None,
    };
    match state.sessions.append_event(session_id, kind).await {
        Ok(event) => super::publish_session_event(state, &event).await,
        Err(error) => tracing::debug!(%session_id, %error, "waiting status not recorded"),
    }
}

/// Clear the waiting status of a turn that slept.
async fn wake(state: &ServerState, session_id: SessionId, turn_id: &str, slept_on: Option<Live>) {
    if slept_on.is_some() {
        show(state, session_id, turn_id, String::new()).await;
    }
}

/// Whether the session's interrupted turn had no work of its own left: its model had stopped, so
/// it was only waiting. Ending such a turn loses nothing, and what it waited for reports to the
/// session. Anything unrecognized counts as unfinished.
///
/// # Errors
/// Returns the session error when the end of the history cannot be read.
pub async fn was_only_waiting(
    state: &ServerState,
    session_id: SessionId,
) -> Result<bool, bcode_session::SessionError> {
    let end = state
        .sessions
        .current_session_generation(session_id)
        .await?;
    let tail = state
        .sessions
        .session_events_range(
            session_id,
            end.saturating_sub(RECOVERY_TAIL),
            end,
            RECOVERY_TAIL_EVENTS,
        )
        .await?;
    Ok(stopped_at_tail(&tail))
}

/// The turn's last words are an answer, and its host then recorded that it waits for work. An
/// answer alone proves nothing: a crash may have come between it and the tool call it announced.
fn stopped_at_tail(tail: &[SessionEvent]) -> bool {
    let mut waiting = None;
    for event in tail.iter().rev() {
        match &event.kind {
            SessionEventKind::RuntimeWorkProgress {
                work_id, message, ..
            } if work_id.0.starts_with(MODEL_WORK) => {
                // Only the latest status counts; an empty one says the model was woken.
                waiting.get_or_insert_with(|| message.starts_with(WAITING_FOR));
            }
            // Recorded around a waiting turn without changing what its model was doing.
            SessionEventKind::RuntimeWorkProgress { .. }
            | SessionEventKind::RuntimeWorkFinished { .. }
            | SessionEventKind::TraceEvent { .. }
            | SessionEventKind::ModelUsage { .. }
            | SessionEventKind::SystemMessage { .. }
            | SessionEventKind::PluginStatusNote { .. }
            | SessionEventKind::ClientAttached { .. }
            | SessionEventKind::ClientDetached { .. }
            | SessionEventKind::SubmissionAccepted { .. }
            | SessionEventKind::SubmissionContextObserved { .. }
            | SessionEventKind::SessionRenamed { .. }
            | SessionEventKind::AutomaticTitleUpdated { .. }
            | SessionEventKind::DelegationQueueChanged { .. }
            | SessionEventKind::OutcomeLedgerChanged { .. }
            | SessionEventKind::AssistantReasoningActivity { .. }
            | SessionEventKind::PositionedAssistantReasoningActivity { .. } => {}
            SessionEventKind::AssistantMessage { .. }
            | SessionEventKind::AssistantResponseSegment { .. }
            | SessionEventKind::PositionedAssistantResponseSegment { .. } => {
                return waiting == Some(true);
            }
            _ => return false,
        }
    }
    false
}

/// Close steering and end the turn, unless input arrived first.
async fn end(
    state: &ServerState,
    session_id: SessionId,
    context: &RuntimeCommandContext<'_>,
) -> Result<Stop, bcode_session::SessionError> {
    Ok(
        if super::activate_pending_steering(state, session_id, context, true).await? {
            Stop::Input
        } else {
            Stop::End
        },
    )
}

#[cfg(test)]
#[path = "open_work_tests.rs"]
mod tests;
