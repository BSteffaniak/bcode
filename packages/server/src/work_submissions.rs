//! Skill invocations and compactions that wait their turn in the session's queue.
//!
//! Such work is a durable submission like a message: it is accepted before the caller is told
//! that it is queued, takes its place by acceptance order, and can be cancelled until it starts.
//! Its start is recorded before it has any effect, so it runs at most once. Work that a lost
//! daemon had started is recorded as interrupted and the user is told; it is never run again.
//!
//! What the work adds to the conversation is recorded in the events it always had: a skill's own
//! user message and turn, a compaction's own boundary.

use super::{
    ActivityCounter, ActivityMutex, Arc, CancelCommand, ClientId, ClientRuntimeContext,
    CompactionError, FollowupQueue, MessageQueueStatus, Mutex, Ordering, RuntimeCurrentTurn,
    ServerError, ServerState, SessionId, SessionRuntimePhase, SessionTurnPermit, SteeringCommand,
    admission_execution_descriptor, admission_model_selection, append_system_event,
    execution_turn_id, live_submission_runtime, mpsc, oneshot, prepare_submission_admission,
    process_compact_session_command, process_skill_invocation_command, publish_session_event,
    publish_submission_acceptance, session_model_selection_with_runtime_context, submission_target,
    turn_admission_lock, usize_to_u32_saturating, wake_pending_submission,
};
use bcode_session_models::{
    PromptSubmission, SessionEvent, SessionEventKind, SubmissionId, SubmissionPlacement,
    SubmissionRecord, SubmissionWork, TurnAdmissionMetadata, TurnExecutionOptions,
    WorkSubmissionOutcome,
};
use std::collections::BTreeMap;

/// Events read after a skill's start to find its message and the start of its turn.
const SKILL_START_EVENTS: usize = 64;

/// Receives the result of one compaction.
pub type CompactionResponse = oneshot::Sender<Result<String, CompactionError>>;

/// Requesters waiting in this daemon for the result of a queued compaction.
#[derive(Debug, Default)]
pub struct CompactionWaiters(
    std::sync::Mutex<BTreeMap<(SessionId, SubmissionId), CompactionResponse>>,
);

impl CompactionWaiters {
    fn entries(
        &self,
    ) -> std::sync::MutexGuard<'_, BTreeMap<(SessionId, SubmissionId), CompactionResponse>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn insert(&self, session_id: SessionId, id: SubmissionId, response: CompactionResponse) {
        self.entries().insert((session_id, id), response);
    }

    fn take(&self, session_id: SessionId, id: &SubmissionId) -> Option<CompactionResponse> {
        self.entries().remove(&(session_id, id.clone()))
    }

    /// Answer the requester of a compaction that was cancelled before it started.
    pub fn cancel(&self, session_id: SessionId, id: &SubmissionId) {
        if let Some(response) = self.take(session_id, id) {
            let _sent = response.send(Err(CompactionError::Cancelled));
        }
    }

    /// Release every requester of a session whose queue is no longer served here.
    pub fn forget_session(&self, session_id: SessionId) {
        self.entries()
            .retain(|(session, _), _| *session != session_id);
    }

    /// Release every requester: the daemon stops.
    pub fn forget_all(&self) {
        self.entries().clear();
    }
}

/// The turn each session's actor has taken up, by the identity it was listed with while it
/// waited. It is known here from its activation on, before it is registered as the current turn.
/// Work runs a turn with an identity of its own, so a cancellation by the listed one is matched
/// here.
#[derive(Debug, Default)]
pub struct RunningWork(std::sync::Mutex<BTreeMap<SessionId, String>>);

impl RunningWork {
    fn entries(&self) -> std::sync::MutexGuard<'_, BTreeMap<SessionId, String>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The session's actor took up `turn_id`. The caller holds the admission lock, under which the
    /// message of that turn was activated.
    pub fn start(&self, session_id: SessionId, turn_id: String) {
        self.entries().insert(session_id, turn_id);
    }

    /// The turn the session's actor has taken up.
    pub fn turn(&self, session_id: SessionId) -> Option<String> {
        self.entries().get(&session_id).cloned()
    }

    /// Whether the session runs what was listed with `turn_id`.
    pub fn targets(&self, session_id: SessionId, turn_id: &str) -> bool {
        self.entries()
            .get(&session_id)
            .is_some_and(|target| target == turn_id)
    }

    /// What the session ran is over.
    pub fn end(&self, session_id: SessionId) {
        self.entries().remove(&session_id);
    }
}

/// Work an actor started and whose end is not recorded yet, with how it ended; `None` when it
/// could not be run at all.
pub type UnrecordedWork = BTreeMap<SubmissionId, Option<WorkSubmissionOutcome>>;

/// Durably accept `work` at the end of the session's queue.
///
/// `text` is what the user sees in the queue. `response` receives the result of a compaction.
///
/// # Errors
/// Rejects invalid execution options and returns ownership and storage errors; nothing is queued
/// then.
#[allow(clippy::too_many_arguments)]
pub async fn enqueue(
    state: &Arc<ServerState>,
    session_id: SessionId,
    client_id: ClientId,
    runtime_context: Option<ClientRuntimeContext>,
    text: String,
    work: SubmissionWork,
    execution: TurnExecutionOptions,
    response: Option<CompactionResponse>,
) -> Result<MessageQueueStatus, ServerError> {
    let _admission = state
        .shutdown_admission
        .admit()
        .map_err(|_| ServerError::OperationUnauthorized("daemon is not admitting work".into()))?;
    let mut admission = TurnAdmissionMetadata {
        execution,
        ..TurnAdmissionMetadata::default()
    };
    // A compaction runs no agent turn, so nothing about one has to be settled or available.
    if matches!(work, SubmissionWork::Skill { .. }) {
        prepare_submission_admission(state, session_id, &mut admission).await?;
    }
    let ownership = state
        .sessions
        .acquire_session_ownership(
            session_id,
            bcode_session::SessionOwnershipKind::QueuedCommand,
        )
        .await?;
    let selection = Box::pin(admission_model_selection(
        state,
        session_id,
        runtime_context.clone(),
        &admission.execution,
    ))
    .await;
    let execution_descriptor = Box::pin(admission_execution_descriptor(
        state,
        session_id,
        &selection,
        runtime_context.as_ref(),
        &admission,
    ))
    .await?;
    let id = SubmissionId(uuid::Uuid::new_v4().to_string());
    let lock = turn_admission_lock(state, session_id).await;
    let guard = lock.lock().await;
    // Looked up under the admission lock, so the runtime cannot retire before the acceptance is
    // durable (see `enqueue_prompt_submission_inner`).
    let handle = live_submission_runtime(state, session_id).await;
    let waiting = handle.queued_followups.load(Ordering::Acquire);
    let queued = waiting > 0 || handle.phase.lock().await.has_active_work();
    let record = state
        .sessions
        .accept_submission(
            session_id,
            PromptSubmission {
                target: submission_target(session_id, &id, None, None),
                id: id.clone(),
                client_id,
                text,
                admission,
                requested_placement: SubmissionPlacement::FollowUp,
                execution_descriptor: execution_descriptor.map(Box::new),
                redirected_from: None,
                steering_refusal: None,
                work: Some(Box::new(work)),
            },
        )
        .await?;
    if let Some(response) = response {
        state
            .compaction_waiters
            .insert(session_id, id.clone(), response);
    }
    drop(guard);
    // The work is accepted: a failure to announce it must not be reported as a refusal.
    if let Err(error) = publish_submission_acceptance(state, session_id, &record.receipt).await {
        tracing::warn!(%session_id, %error, "queued work acceptance was not published");
    }
    wake_pending_submission(&handle, id, runtime_context, ownership).await;
    Ok(MessageQueueStatus {
        queued,
        queue_position: queued.then(|| usize_to_u32_saturating(waiting.saturating_add(1))),
        disposition: if queued {
            bcode_ipc::MessageAcceptanceDisposition::QueuedTurn
        } else {
            bcode_ipc::MessageAcceptanceDisposition::StartedTurn
        },
    })
}

/// Take up work whose start `event` just recorded; `None` when `event` starts no work, or the
/// work cannot be read back and so not run. The caller holds the admission lock.
pub async fn begin(
    state: &ServerState,
    session_id: SessionId,
    event: &SessionEvent,
    unrecorded: &mut UnrecordedWork,
) -> Option<PromptSubmission> {
    let SessionEventKind::WorkSubmissionChanged { submission_id, .. } = &event.kind else {
        return None;
    };
    unrecorded.insert(submission_id.clone(), None);
    match state
        .sessions
        .submission(session_id, submission_id.clone())
        .await
    {
        Ok(Some(record)) => {
            state
                .running_work
                .start(session_id, record.submission.target.turn_id().0.clone());
            Some(record.submission)
        }
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(%session_id, %error, "started work could not be read");
            None
        }
    }
}

/// Take note of work whose start failed with `error`: the start may have been recorded all the same.
///
/// Not so when another daemon owns the session. Then nothing was written here, and if the work is
/// started, that daemon started it.
pub fn start_failed(
    unrecorded: &mut UnrecordedWork,
    id: SubmissionId,
    error: &bcode_session::SessionError,
) {
    use bcode_session::{SessionError, db::SessionDbError, lease::SessionLeaseError};
    if !matches!(
        error,
        SessionError::Lease(SessionLeaseError::OwnedByOtherDaemon { .. })
            | SessionError::Db(SessionDbError::Lease(
                SessionLeaseError::OwnedByOtherDaemon { .. }
            ))
    ) {
        unrecorded.insert(id, None);
    }
}

/// Run work whose start was just recorded, and return how it ended.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    state: &Arc<ServerState>,
    permit: &mut SessionTurnPermit,
    phase: &Arc<ActivityMutex<SessionRuntimePhase>>,
    followup_commands: &mut FollowupQueue,
    steering_commands: &mut mpsc::Receiver<SteeringCommand>,
    cancel_commands: &mut mpsc::Receiver<CancelCommand>,
    queued_followups: &ActivityCounter,
    current_turn: &Arc<Mutex<Option<RuntimeCurrentTurn>>>,
    submission: PromptSubmission,
    runtime_context: Option<ClientRuntimeContext>,
) -> WorkSubmissionOutcome {
    let session_id = permit.session_id();
    // After a restart nothing else has given the session its configuration, and so its skills.
    if runtime_context.is_some() {
        state
            .set_session_config_from_runtime_context(session_id, runtime_context.as_ref())
            .await;
    }
    let succeeded = match submission.work.as_deref() {
        Some(SubmissionWork::Skill {
            skill_id,
            arguments,
            source,
        }) => {
            Box::pin(process_skill_invocation_command(
                state,
                permit,
                Arc::clone(phase),
                followup_commands,
                steering_commands,
                cancel_commands,
                queued_followups,
                Arc::clone(current_turn),
                submission.client_id,
                runtime_context,
                skill_id.clone(),
                arguments.clone(),
                source.clone(),
                submission.text,
                submission.admission.execution,
            ))
            .await
        }
        Some(SubmissionWork::Compaction) => {
            let selection =
                session_model_selection_with_runtime_context(state, session_id, runtime_context)
                    .await;
            let result = Box::pin(process_compact_session_command(
                state,
                session_id,
                Arc::clone(phase),
                followup_commands,
                steering_commands,
                cancel_commands,
                queued_followups,
                Arc::clone(current_turn),
                submission.client_id,
                selection,
            ))
            .await;
            let succeeded = result.is_ok();
            report_compaction(state, session_id, &submission.id, result).await;
            succeeded
        }
        None => false,
    };
    if succeeded {
        WorkSubmissionOutcome::Ended
    } else {
        WorkSubmissionOutcome::Failed
    }
}

/// Answer the requester of a compaction, or tell the session when nobody waits for the answer
/// any more and the compaction did not happen.
async fn report_compaction(
    state: &ServerState,
    session_id: SessionId,
    id: &SubmissionId,
    result: Result<String, CompactionError>,
) {
    let result = match state.compaction_waiters.take(session_id, id) {
        Some(response) => match response.send(result) {
            Ok(()) => return,
            Err(result) => result,
        },
        None => result,
    };
    let message = match super::session_operations::compact_result(result) {
        Ok(super::session_operations::CompactResult::Compacted(_)) => return,
        Ok(super::session_operations::CompactResult::Noop(message)) => message,
        Err(error) => {
            super::session_application::compaction_failure_for_daemon(
                Some(&state.daemon_status.instance_id),
                error,
            )
            .message
        }
    };
    append_system_event(
        state,
        session_id,
        format!("The queued /compact did not compact the context: {message}"),
    )
    .await;
}

async fn finish(
    state: &ServerState,
    session_id: SessionId,
    id: &SubmissionId,
    outcome: WorkSubmissionOutcome,
) -> Result<(), bcode_session::SessionError> {
    let event = state
        .sessions
        .finish_work_submission(session_id, id.clone(), outcome)
        .await?;
    publish_session_event(state, &event).await;
    Ok(())
}

/// [`settle_started`], keeping `unrecorded` for another attempt while it fails. Returns whether
/// all of it is settled.
pub async fn settle(
    state: &ServerState,
    session_id: SessionId,
    unrecorded: &mut UnrecordedWork,
) -> bool {
    match settle_started(state, session_id, unrecorded).await {
        Ok(()) => {
            unrecorded.clear();
            true
        }
        Err(error) => {
            tracing::debug!(%session_id, %error, "started queued work not settled yet");
            false
        }
    }
}

/// Record the end of work that is started but not running, and tell the user what did not happen.
///
/// Only the session's own actor calls this, between two items. `unrecorded` is the work it
/// started itself; whatever else is recorded as started was run by a daemon that is gone.
/// Storage ownership keeps an observer from ending the work of another live daemon.
///
/// # Errors
/// Returns storage and ownership errors; the work stays recorded as started, for another attempt.
pub async fn settle_started(
    state: &ServerState,
    session_id: SessionId,
    unrecorded: &UnrecordedWork,
) -> Result<(), bcode_session::SessionError> {
    for record in state.sessions.started_work_submissions(session_id).await? {
        let id = &record.receipt.submission_id;
        let (outcome, notice) = match unrecorded.get(id) {
            Some(Some(outcome)) => (*outcome, None),
            Some(None) => (WorkSubmissionOutcome::Failed, Some("could not be started")),
            None if compaction_is_recorded(state, session_id, &record).await? => {
                (WorkSubmissionOutcome::Ended, None)
            }
            // The turn of a skill reports its own end.
            None if skill_turn_began(state, session_id, &record).await? => {
                (WorkSubmissionOutcome::Interrupted, None)
            }
            None => (
                WorkSubmissionOutcome::Interrupted,
                Some("was interrupted when the daemon running it stopped"),
            ),
        };
        finish(state, session_id, id, outcome).await?;
        let Some(notice) = notice else {
            continue;
        };
        if let Some(response) = state.compaction_waiters.take(session_id, id)
            && response.send(Err(CompactionError::NotStarted)).is_ok()
        {
            continue;
        }
        append_system_event(
            state,
            session_id,
            format!(
                "{} {notice}. It is not run again; repeat it if you still want it.",
                record.submission.text
            ),
        )
        .await;
    }
    Ok(())
}

/// Whether started work is a compaction whose boundary was recorded: the daemon was lost after the
/// context was compacted and before the end of the work was recorded.
async fn compaction_is_recorded(
    state: &ServerState,
    session_id: SessionId,
    record: &SubmissionRecord,
) -> Result<bool, bcode_session::SessionError> {
    let (
        Some(SubmissionWork::Compaction),
        bcode_session_models::SubmissionStatus::Activated {
            conversation_sequence: started,
            ..
        },
    ) = (record.submission.work.as_deref(), &record.status)
    else {
        return Ok(false);
    };
    for boundary in ["context_compacted", "provider_context_compacted"] {
        let latest = state
            .sessions
            .latest_event_of_type(session_id, boundary)
            .await?;
        if latest.is_some_and(|event| event.sequence > *started) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether started work is a skill that got as far as its own turn.
///
/// Its message alone does not tell: the daemon may have been lost before the turn began, and
/// then nothing else reports that the skill was not run.
async fn skill_turn_began(
    state: &ServerState,
    session_id: SessionId,
    record: &SubmissionRecord,
) -> Result<bool, bcode_session::SessionError> {
    let (
        Some(SubmissionWork::Skill { .. }),
        bcode_session_models::SubmissionStatus::Activated {
            conversation_sequence,
            ..
        },
    ) = (record.submission.work.as_deref(), &record.status)
    else {
        return Ok(false);
    };
    let tail = state
        .sessions
        .current_session_generation(session_id)
        .await?;
    let events = state
        .sessions
        .session_events_range(session_id, *conversation_sequence, tail, SKILL_START_EVENTS)
        .await?;
    let Some(turn_id) = events
        .iter()
        .find(|event| {
            matches!(&event.kind, SessionEventKind::UserMessage { client_id, text, .. }
                if *client_id == record.submission.client_id && *text == record.submission.text)
        })
        .map(execution_turn_id)
    else {
        return Ok(false);
    };
    Ok(events.iter().any(|event| match &event.kind {
        SessionEventKind::ModelTurnStarted { turn_id: started }
        | SessionEventKind::ModelTurnFinished {
            turn_id: started, ..
        } => *started == turn_id,
        // Recorded just before the turn itself; recovery ends a turn that has it.
        SessionEventKind::RuntimeWorkStarted { work_id, .. } => {
            work_id.to_string() == format!("model_{turn_id}")
        }
        _ => false,
    }))
}
