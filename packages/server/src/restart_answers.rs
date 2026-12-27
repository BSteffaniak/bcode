//! What the answer to a request does when the daemon that asked it is gone.
//!
//! A tool call that waited for permission, or a tool that waited for the answer to a blocking
//! question, does not survive its daemon. The next daemon shows the request again, and its answer
//! is settled here:
//!
//! * **Permission.** The call never started: every dispatch is recorded before the tool runs, and
//!   nothing was recorded for it. The decision and a "not executed" result are saved, whichever way
//!   the user decided. The original call is not run.
//! * **Question.** Its producer already saved the answer as the result of the original call. Only
//!   the hold on the interrupted turn is released.
//!
//! Once nothing of the turn waits any more, the same submission goes on through the checkpoint that
//! provider retries use ([`super::provider_retry_recovery`]), so the model reads the results and
//! decides what to do next. When the original execution context is not available, the turn ends with
//! a message instead, and queued input runs.
//!
//! The turn of a skill is not the turn of its submission, so it always ends. It does not hold the queue either: a
//! later turn may run while its request still waits. That turn neither decides the request nor is
//! touched by its answer.
//!
//! Every step runs under the session's recovery lock, so an attach in between can neither end the
//! turn nor continue it twice.

use super::provider_retry_recovery::{self, RetryCheckpoint};
use super::{ServerState, durable_interaction, interaction_operations, native_delegation};
use bcode_session::InvocationRecoveryCheckpoint;
use bcode_session_models::{
    ModelTurnOutcome, PermissionSummary, RuntimeWorkStatus, SessionEvent, SessionEventKind,
    SessionId, SessionTracePayload, SubmissionRecord, SubmissionStatus, ToolInvocationResult,
    ToolInvocationResultRecord, ToolResultContent, WorkId,
};
use interaction_operations::PermissionDenial;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

/// Most recent events searched for the position the turn had reached.
const MAX_TAIL_EVENTS: u64 = 1024;
/// Longest a recovery spends on preparing the calls of all restored requests again.
pub const PREPARE_TIMEOUT: Duration = Duration::from_secs(5);
/// How often storage is asked for a turn's progress before the turn is given up.
const CONTINUATION_ATTEMPTS: usize = 5;
const CONTINUATION_RETRY_INTERVAL: Duration = Duration::from_millis(100);

/// What a restored permission request tells the person it asks, before the original reason.
pub fn permission_note(reason: Option<&str>) -> String {
    let note = "The daemon restarted before this call ran. Approving does not run it: the agent is \
                told that it was approved and can ask for it again. Declining tells the agent not \
                to retry it.";
    reason
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .map_or_else(
            || note.to_owned(),
            |reason| format!("{note} Original reason: {reason}"),
        )
}

/// How the call of a restored permission request was decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Somebody approved the call.
    Approved,
    /// The call was declined, or its turn was cancelled.
    Denied(PermissionDenial),
}

impl Decision {
    /// Whether the decision approves the call.
    pub const fn approved(&self) -> bool {
        matches!(self, Self::Approved)
    }

    /// The result the model reads for the call, which never started.
    fn result(&self, tool_name: &str, reason: Option<&str>) -> String {
        match self {
            Self::Approved => format!(
                "Tool `{tool_name}` was not executed: the daemon restarted while the call waited for permission. It was approved since. Call the tool again if it is still needed."
            ),
            Self::Denied(denial) => format!(
                "{}. The tool was not executed; the daemon restarted while the call waited for permission.",
                denial.describe(tool_name, reason)
            ),
        }
    }
}

/// The session's recovery lock. Holding it excludes every other recovery of the session.
pub async fn recovery_lock(
    state: &ServerState,
    session_id: SessionId,
) -> Arc<tokio::sync::Mutex<()>> {
    Arc::clone(
        state
            .runtime_recovery_locks
            .lock()
            .await
            .entry(session_id)
            .or_default(),
    )
}

/// The interrupted turn whose restored permission request still waits, if any. A turn outside the
/// queue comes first, since the queue's own cannot end while other work of the session is open.
pub async fn turn_waiting_for_permission(
    state: &ServerState,
    session_id: SessionId,
) -> Option<String> {
    let turns = state
        .recovered_permissions
        .lock()
        .await
        .values()
        .filter(|checkpoint| checkpoint.session_id() == session_id)
        .filter_map(|checkpoint| requesting_turn(checkpoint.request()).map(str::to_owned))
        .collect::<Vec<_>>();
    if turns.is_empty() {
        return None;
    }
    let head = activated_head(state, session_id).await.ok().flatten();
    let head = head
        .as_ref()
        .map(|(record, _)| record.submission.target.turn_id().0.as_str());
    turns
        .iter()
        .find(|turn| Some(turn.as_str()) != head)
        .or_else(|| turns.first())
        .cloned()
}

/// The turn a positioned tool request belongs to.
fn requesting_turn(request: &SessionEvent) -> Option<&str> {
    match &request.kind {
        SessionEventKind::PositionedToolCallRequested { turn_id, .. } => Some(turn_id),
        _ => None,
    }
}

/// The activated submission at the head of the queue, and the sequence of its activation.
async fn activated_head(
    state: &ServerState,
    session_id: SessionId,
) -> Result<Option<(SubmissionRecord, u64)>, bcode_session::SessionError> {
    let queue = state.sessions.submission_queue_status(session_id).await?;
    Ok(queue.oldest.and_then(|record| match record.status {
        SubmissionStatus::Activated {
            conversation_sequence,
            ..
        } => Some((record, conversation_sequence)),
        _ => None,
    }))
}

/// Cancel an interrupted turn outside the queue that waits for an answer, or did until
/// `question_cancelled`. False when it does not wait.
///
/// # Errors
/// Returns storage errors; what is not settled then keeps waiting.
pub async fn cancel_waiting_turn(
    state: &Arc<ServerState>,
    session_id: SessionId,
    turn_id: &str,
    question_cancelled: bool,
) -> Result<bool, bcode_session::SessionError> {
    let permissions = state
        .recovered_permissions
        .lock()
        .await
        .iter()
        .filter(|(_, checkpoint)| {
            checkpoint.session_id() == session_id
                && requesting_turn(checkpoint.request()) == Some(turn_id)
        })
        .map(|(permission_id, _)| permission_id.clone())
        .collect::<Vec<_>>();
    if permissions.is_empty() && !question_cancelled {
        return Ok(false);
    }
    for permission_id in &permissions {
        // Whoever answered it first has settled it.
        interaction_operations::cancel_pending_permission(state, permission_id).await;
    }
    let ended = {
        let lock = recovery_lock(state, session_id).await;
        let _serialized = lock.lock().await;
        for call in unfinished_calls(state, session_id, turn_id).await? {
            // Such as a second question, which was not shown yet.
            let message = "The turn was cancelled after a daemon restart, before this call reported a result. Its outcome could not be verified.";
            settle_call(state, session_id, &call, message.to_owned()).await?;
        }
        // A request whose decision could not be saved has nothing left to decide.
        for permission_id in &permissions {
            state
                .recovered_permissions
                .lock()
                .await
                .remove(permission_id);
            state.pending_permissions.lock().await.remove(permission_id);
        }
        end_turn(
            state,
            session_id,
            turn_id,
            ModelTurnOutcome::Cancelled,
            None,
        )
        .await
    };
    // No actor ran the turn that could have done this. It comes before later input runs, and also
    // when the end was not stored: the request is gone, so a second cancellation does not get here.
    Box::pin(native_delegation::cancel_turn_dependents(
        state, session_id, turn_id,
    ))
    .await;
    ended?;
    continue_session(state, session_id).await;
    Ok(true)
}

/// The calls of `turn_id` that have no result yet.
async fn unfinished_calls(
    state: &ServerState,
    session_id: SessionId,
    turn_id: &str,
) -> Result<Vec<String>, bcode_session::SessionError> {
    let mut calls = Vec::new();
    for run in state.sessions.active_tool_runs(session_id).await? {
        let request = state
            .sessions
            .session_events_range(session_id, run.event_seq_start, run.event_seq_start, 1)
            .await?
            .pop();
        // Without a turn of its own it counts for every one.
        if request
            .as_ref()
            .and_then(requesting_turn)
            .is_none_or(|owner| owner == turn_id)
        {
            calls.push(run.tool_call_id);
        }
    }
    Ok(calls)
}

/// End a turn an earlier daemon left behind, at once and whatever else the session runs. A turn
/// without open work has ended already.
async fn end_turn(
    state: &ServerState,
    session_id: SessionId,
    turn_id: &str,
    outcome: ModelTurnOutcome,
    message: Option<String>,
) -> Result<(), bcode_session::SessionError> {
    #[cfg(test)]
    storage_faults::take(storage_faults::Step::End, session_id)?;
    let work_id = WorkId::new(format!("model_{turn_id}"));
    let active = state.sessions.active_runtime_work(session_id).await?;
    if !active.iter().any(|work| work.work_id == work_id) {
        return Ok(());
    }
    let status = if outcome == ModelTurnOutcome::Cancelled {
        RuntimeWorkStatus::Cancelled
    } else {
        RuntimeWorkStatus::Failed
    };
    super::append_runtime_work_finished_event(state, session_id, work_id, status, message.clone())
        .await;
    super::append_model_turn_finished_event(
        state,
        session_id,
        turn_id.to_owned(),
        outcome,
        message,
    )
    .await;
    Ok(())
}

/// Save that the call of `checkpoint` was not executed, once its decision is recorded, and
/// prepare its turn to go on if `resume`. The caller holds the session's recovery lock.
pub async fn settle_permission(
    state: &ServerState,
    checkpoint: &InvocationRecoveryCheckpoint,
    decision: &Decision,
    resume: bool,
) -> Result<(), bcode_session::SessionError> {
    let SessionEventKind::PermissionRequested {
        tool_call_id,
        tool_name,
        policy_reason,
        ..
    } = &checkpoint.permission().kind
    else {
        return Ok(());
    };
    let session_id = checkpoint.session_id();
    settle_call(
        state,
        session_id,
        tool_call_id,
        decision.result(tool_name, policy_reason.as_deref()),
    )
    .await?;
    if resume && let Some(turn_id) = requesting_turn(checkpoint.request()) {
        prepare_continuation(state, session_id, turn_id).await?;
    }
    Ok(())
}

/// Save the error `message` as the result of a call that is not run. A call that has a result
/// keeps it.
pub async fn settle_call(
    state: &ServerState,
    session_id: SessionId,
    tool_call_id: &str,
    message: String,
) -> Result<(), bcode_session::SessionError> {
    let event = state
        .sessions
        .append_tool_invocation_result(
            session_id,
            ToolInvocationResultRecord {
                invocation_id: tool_call_id.to_owned(),
                model_output: message.clone(),
                is_error: true,
                content: vec![ToolResultContent::Text {
                    text: message.clone(),
                }],
                presentation: None,
                result: Some(ToolInvocationResult::Text {
                    text: message.clone(),
                }),
            },
        )
        .await?;
    super::publish_session_event(state, &event).await;
    finish_tool_work(
        state,
        session_id,
        tool_call_id,
        RuntimeWorkStatus::Cancelled,
        Some(message),
    )
    .await
}

/// Finish the runtime work an earlier daemon left behind for a call that now has its result.
async fn finish_tool_work(
    state: &ServerState,
    session_id: SessionId,
    tool_call_id: &str,
    status: RuntimeWorkStatus,
    message: Option<String>,
) -> Result<(), bcode_session::SessionError> {
    let work_id = WorkId::new(format!("tool_{tool_call_id}"));
    let active = state.sessions.active_runtime_work(session_id).await?;
    if active.iter().any(|work| work.work_id == work_id) {
        super::append_runtime_work_finished_event(state, session_id, work_id, status, message)
            .await;
    }
    Ok(())
}

/// Release the hold of every recovered question of the session that has its answer, and prepare
/// its turn to go on. The caller holds the session's recovery lock.
pub async fn settle_answered_questions(
    state: &Arc<ServerState>,
    session_id: SessionId,
) -> Result<(), super::ServerError> {
    let questions = state
        .recovered_interaction_owners
        .lock()
        .await
        .range((session_id, String::new())..)
        .take_while(|((session, _), _)| *session == session_id)
        .map(|((_, invocation), owner)| (invocation.clone(), owner.turn_id().to_owned()))
        .collect::<Vec<_>>();
    for (invocation_id, turn_id) in questions {
        let completion = durable_interaction::committed_completion_for_invocation(
            state,
            session_id,
            &invocation_id,
        )
        .await
        .map_err(|error| {
            super::ServerError::OperationUnauthorized(format!(
                "durable interaction recovery unavailable: {error:?}"
            ))
        })?;
        if completion.is_none() {
            continue;
        }
        finish_tool_work(
            state,
            session_id,
            &invocation_id,
            RuntimeWorkStatus::Completed,
            None,
        )
        .await?;
        prepare_continuation(state, session_id, &turn_id).await?;
        let owner = state
            .recovered_interaction_owners
            .lock()
            .await
            .remove(&(session_id, invocation_id));
        if let Some(owner) = owner {
            durable_interaction::SessionDurableInteractionStore::from_recovered(state, &owner)
                .revoke_recovered()
                .await;
        }
    }
    Ok(())
}

/// The pending exchange `exchange_id`, when an earlier daemon's invocation asked it.
pub async fn recovered_question(
    state: &ServerState,
    exchange_id: &str,
) -> Option<super::PendingToolExchange> {
    let pending = state
        .pending_tool_exchanges
        .lock()
        .await
        .get(exchange_id)
        .cloned()?;
    let invocation = (
        pending.summary.session_id,
        pending.summary.request.invocation_id.clone(),
    );
    state
        .recovered_interaction_owners
        .lock()
        .await
        .contains_key(&invocation)
        .then_some(pending)
}

/// Continue the session if `invocation_id` is a recovered question whose answer was just saved.
///
/// The work is not bound to the caller, so a client that disconnects after its answer does not
/// leave the turn behind.
pub async fn question_answered(
    state: &Arc<ServerState>,
    session_id: SessionId,
    invocation_id: &str,
) {
    if state
        .recovered_interaction_owners
        .lock()
        .await
        .contains_key(&(session_id, invocation_id.to_owned()))
    {
        let state = Arc::clone(state);
        let _ = tokio::spawn(async move { continue_session(&state, session_id).await }).await;
    }
}

/// Recover the session again now that one of its waiting requests was answered.
pub async fn continue_session(state: &Arc<ServerState>, session_id: SessionId) {
    super::recover_abandoned_session_runtime_work_best_effort(state, session_id).await;
}

/// [`try_prepare_continuation`], again after a storage error that may pass: nothing else takes up
/// an answered turn before the session is next opened or used.
///
/// # Errors
/// Returns the storage error of the last attempt, which leaves the turn as it is.
async fn prepare_continuation(
    state: &ServerState,
    session_id: SessionId,
    turn_id: &str,
) -> Result<(), bcode_session::SessionError> {
    for _ in 1..CONTINUATION_ATTEMPTS {
        match try_prepare_continuation(state, session_id, turn_id).await {
            Ok(()) => return Ok(()),
            Err(error) => {
                tracing::debug!(%session_id, %error, "an answered turn is prepared again");
            }
        }
        tokio::time::sleep(CONTINUATION_RETRY_INTERVAL).await;
    }
    try_prepare_continuation(state, session_id, turn_id).await
}

/// Save that the turn goes on after its settled calls, once none of its calls waits any more.
///
/// A turn that cannot be continued ends here and says why.
///
/// # Errors
/// Returns storage errors, which leave the turn as it is.
async fn try_prepare_continuation(
    state: &ServerState,
    session_id: SessionId,
    turn_id: &str,
) -> Result<(), bcode_session::SessionError> {
    #[cfg(test)]
    storage_faults::take(storage_faults::Step::Prepare, session_id)?;
    if !unfinished_calls(state, session_id, turn_id)
        .await?
        .is_empty()
    {
        return Ok(());
    }
    match continuation(state, session_id, turn_id).await? {
        Ok(checkpoint) => {
            provider_retry_recovery::persist(state, session_id, turn_id, Some(&checkpoint)).await
        }
        Err(reason) => {
            tracing::warn!(%session_id, turn_id, reason, "an answered turn cannot go on after the restart");
            let message = format!(
                "Your answer was saved, but the turn could not go on after the daemon restart: {reason}. The turn has ended. Send a message to continue."
            );
            // Ended first: a failure is tried again, and the message must not be told each time.
            end_turn(
                state,
                session_id,
                turn_id,
                ModelTurnOutcome::Error,
                Some(message.clone()),
            )
            .await?;
            // Another turn that runs has its own place in the conversation: only the outcome of
            // this one tells why it ended.
            if state.session_current_turn(session_id).await.is_none() {
                super::append_system_event(state, session_id, message).await;
            }
            Ok(())
        }
    }
}

/// The checkpoint from which the turn's next model request is made, or why it cannot be made.
///
/// # Errors
/// Returns storage errors, after which the turn may still be able to go on.
async fn continuation(
    state: &ServerState,
    session_id: SessionId,
    turn_id: &str,
) -> Result<Result<RetryCheckpoint, &'static str>, bcode_session::SessionError> {
    let head = activated_head(state, session_id).await?;
    let Some((record, activation_sequence)) =
        head.filter(|(record, _)| record.submission.target.turn_id().0 == turn_id)
    else {
        return Ok(Err(
            "it was not started by a message, so it has no saved way to continue",
        ));
    };
    if !provider_retry_recovery::can_continue(state, session_id, &record).await? {
        return Ok(Err(
            "its original model and provider configuration is not available",
        ));
    }
    let segment_order = state
        .sessions
        .session_turn_evidence(session_id, turn_id)
        .await?
        .iter()
        .filter_map(|event| match &event.kind {
            SessionEventKind::AssistantResponseSegment { segment_order, .. }
            | SessionEventKind::PositionedAssistantResponseSegment { segment_order, .. } => {
                Some(segment_order.saturating_add(1))
            }
            _ => None,
        })
        .max()
        .unwrap_or_default();
    let generation = state
        .sessions
        .current_session_generation(session_id)
        .await?;
    let start = activation_sequence.max(generation.saturating_sub(MAX_TAIL_EVENTS - 1));
    let events = state
        .sessions
        .session_events_range(
            session_id,
            start,
            generation,
            usize::try_from(MAX_TAIL_EVENTS).unwrap_or(usize::MAX),
        )
        .await?;
    let Some(progress) = TurnProgress::of(&events, turn_id) else {
        return Ok(Err("its progress could not be read"));
    };
    Ok(Ok(RetryCheckpoint::after_tools(
        activation_sequence,
        progress.provider_round,
        progress.completed_tool_rounds,
        segment_order,
        progress.output_position,
    )))
}

/// Where a turn whose tool calls are all settled goes on.
#[derive(Debug, PartialEq, Eq)]
struct TurnProgress {
    provider_round: u32,
    /// Rounds that requested tools, without provider retries. Rounds older than the events are
    /// not counted.
    completed_tool_rounds: u32,
    output_position: u64,
}

impl TurnProgress {
    /// Read the progress of `turn_id` from its most recent events; `None` without a tool request.
    fn of(events: &[SessionEvent], turn_id: &str) -> Option<Self> {
        let mut last_position = None;
        let mut traced_round = None;
        let mut tool_rounds = 0_u32;
        let mut own_calls = BTreeSet::new();
        let mut in_round = false;
        for event in events {
            match &event.kind {
                SessionEventKind::PositionedToolCallRequested {
                    turn_id: owner,
                    output_position,
                    tool_call_id,
                    ..
                } if owner == turn_id => {
                    last_position = last_position.max(Some(output_position.get()));
                    own_calls.insert(tool_call_id);
                    if !in_round {
                        tool_rounds = tool_rounds.saturating_add(1);
                        in_round = true;
                    }
                }
                SessionEventKind::PositionedAssistantResponseSegment {
                    turn_id: owner,
                    output_position,
                    ..
                }
                | SessionEventKind::PositionedAssistantReasoningActivity {
                    turn_id: owner,
                    output_position,
                    ..
                } if owner == turn_id => {
                    last_position = last_position.max(Some(output_position.get()));
                }
                SessionEventKind::ToolInvocationResultRecorded { record }
                    if own_calls.contains(&record.invocation_id) =>
                {
                    in_round = false;
                }
                SessionEventKind::TraceEvent { trace } => {
                    if let SessionTracePayload::ProviderRound {
                        round: Some(round), ..
                    } = &trace.payload
                        && trace
                            .turn_id
                            .as_deref()
                            .and_then(|id| id.strip_prefix(turn_id))
                            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('-'))
                    {
                        traced_round = traced_round.max(Some(*round));
                    }
                }
                _ => {}
            }
        }
        let output_position = last_position?.saturating_add(1);
        // Rounds are recorded unless tracing is off. Positions grow at least as fast, so they
        // still give the next request an identity no earlier one had.
        let provider_round = traced_round.map_or_else(
            || u32::try_from(output_position).unwrap_or(u32::MAX),
            |round| round.saturating_add(1),
        );
        Some(Self {
            provider_round,
            completed_tool_rounds: tool_rounds,
            output_position,
        })
    }
}

/// Offer again what the original request let the user remember.
///
/// The request itself does not record it, so the call is prepared and judged again; it is not
/// run. When that fails or is not done by `until`, the request is answered without a remember
/// choice.
pub async fn restore_remember_choices(
    state: &ServerState,
    checkpoint: &InvocationRecoveryCheckpoint,
    summary: &mut PermissionSummary,
    until: tokio::time::Instant,
) -> Option<super::SkillToolDecisionKey> {
    let SessionEventKind::PositionedToolCallRequested {
        producer_plugin_id: Some(plugin_id),
        working_directory: Some(working_directory),
        ..
    } = &checkpoint.request().kind
    else {
        return None;
    };
    let judged = tokio::time::timeout_at(
        until,
        Box::pin(super::judge_unstarted_call(
            state,
            summary,
            plugin_id,
            working_directory,
        )),
    )
    .await;
    match judged {
        Ok(Ok(judged)) => {
            summary.resources = judged.resources;
            summary.remember_options = judged.remember_options;
            summary.can_remember_policy = judged.skill_decision_key.is_some();
            judged.skill_decision_key
        }
        Ok(Err(reason)) => {
            tracing::debug!(session_id = %summary.session_id, reason, "a restored permission offers no remember choice");
            None
        }
        Err(_) => {
            tracing::debug!(session_id = %summary.session_id, "a restored permission offers no remember choice: preparing its call took too long");
            None
        }
    }
}

/// A test hook that fails the storage of a session while an answered turn is prepared to go on.
#[cfg(test)]
pub mod storage_faults {
    use bcode_session::SessionError;
    use bcode_session_models::SessionId;
    use std::collections::BTreeMap;
    use std::sync::{Mutex, MutexGuard, PoisonError};

    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    pub enum Step {
        /// The turn is prepared to go on.
        Prepare,
        /// The turn that cannot go on is ended.
        End,
        /// The cancellation of a turn is stored.
        Cancel,
    }

    static FAULTS: Mutex<BTreeMap<(Step, SessionId), usize>> = Mutex::new(BTreeMap::new());

    fn faults() -> MutexGuard<'static, BTreeMap<(Step, SessionId), usize>> {
        FAULTS.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Fail the next `count` attempts at `step` for `session_id`.
    pub fn arm(step: Step, session_id: SessionId, count: usize) {
        faults().insert((step, session_id), count);
    }

    /// How many armed faults were not met yet.
    pub fn left(step: Step, session_id: SessionId) -> usize {
        faults()
            .get(&(step, session_id))
            .copied()
            .unwrap_or_default()
    }

    pub fn take(step: Step, session_id: SessionId) -> Result<(), SessionError> {
        match faults().get_mut(&(step, session_id)) {
            Some(count) if *count > 0 => {
                *count -= 1;
                Err(SessionError::EventSerialization("armed fault".into()))
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_session_models::{SessionTraceEvent, SessionTracePhase, TurnOutputPosition};

    #[test]
    fn provider_retries_are_no_tool_rounds() {
        let round = |round| SessionEventKind::TraceEvent {
            trace: Box::new(SessionTraceEvent {
                timestamp_ms: 1,
                turn_id: Some("turn".into()),
                phase: SessionTracePhase::ModelProviderRoundFinished,
                payload: SessionTracePayload::ProviderRound {
                    provider_turn_id: None,
                    provider: "provider".into(),
                    round: Some(round),
                    stop_reason: None,
                    duration_ms: None,
                    error: None,
                },
            }),
        };
        let call = |turn: &str, id: &str, position| SessionEventKind::PositionedToolCallRequested {
            turn_id: turn.into(),
            output_position: TurnOutputPosition::new(position),
            tool_call_id: id.into(),
            producer_plugin_id: None,
            tool_name: "tool".into(),
            arguments_json: "{}".into(),
            working_directory: None,
        };
        let result = |id: &str| SessionEventKind::ToolInvocationResultRecorded {
            record: ToolInvocationResultRecord {
                invocation_id: id.into(),
                model_output: String::new(),
                is_error: false,
                content: Vec::new(),
                presentation: None,
                result: None,
            },
        };
        let session_id = SessionId::new();
        let events = [
            round(0),
            round(1),
            round(2),
            call("turn", "a", 0),
            // Another turn's result does not end the round.
            result("other"),
            call("turn", "b", 1),
            result("a"),
            result("b"),
            round(3),
            call("turn", "c", 2),
            result("c"),
        ]
        .into_iter()
        .zip(1..)
        .map(|(kind, sequence)| SessionEvent {
            schema_version: 1,
            sequence,
            timestamp_ms: 1,
            session_id,
            provenance: None,
            kind,
        })
        .collect::<Vec<_>>();
        assert_eq!(
            TurnProgress::of(&events, "turn"),
            Some(TurnProgress {
                provider_round: 4,
                completed_tool_rounds: 2,
                output_position: 3,
            })
        );
    }
}
