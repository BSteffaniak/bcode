//! Targeted pending-input recovery application operations.

use super::{
    Arc, ClientId, ErrorResponse, ServerState, SessionId, apply_turn_model_selection,
    capture_submission_execution_descriptor, live_submission_runtime, resolve_submission_context,
    session_error_response_for_daemon, session_model_selection_with_runtime_context,
    turn_admission_lock, verify_submission_model_target, wake_pending_submission,
};
use bcode_session_models::{
    SubmissionQueueBlocker, SubmissionQueueStatus, SubmissionRecord, SubmissionResumeConfirmation,
    SubmissionStatus, SubmissionTarget,
};

fn rejected(code: &str, message: &str) -> ErrorResponse {
    ErrorResponse::new(code, message)
}

fn session_failure(state: &ServerState, error: &bcode_session::SessionError) -> ErrorResponse {
    session_error_response_for_daemon(&state.daemon_status.instance_id, error)
}

/// Submissions recorded for an execution owner are never recoverable by ordinary callers.
fn validate_execution_owner(record: &SubmissionRecord) -> Result<(), ErrorResponse> {
    let admission = &record.submission.admission;
    if admission.execution.correlation.is_some()
        || admission.origin.as_ref().is_some_and(|origin| {
            origin.producer == "workflow"
                || origin.producer.starts_with("workflow.")
                || origin.producer.starts_with("bcode.workflow")
        })
    {
        return Err(rejected(
            "workflow_authority_required",
            "workflow-owned input requires workflow recovery authority",
        ));
    }
    Ok(())
}

fn validate_pending(record: &SubmissionRecord, expected: u64) -> Result<(), ErrorResponse> {
    validate_execution_owner(record)?;
    if record.receipt.accepted_event_sequence != expected {
        return Err(rejected(
            "stale_submission",
            "submission acceptance changed",
        ));
    }
    if record.submission.admission.execution.correlation.is_some()
        || record
            .submission
            .admission
            .origin
            .as_ref()
            .is_some_and(|origin| origin.producer == "bcode.workflow")
    {
        return Err(rejected(
            "workflow_authority_required",
            "workflow-owned input requires workflow recovery authority",
        ));
    }
    if record.status != SubmissionStatus::Pending {
        return Err(rejected(
            "submission_not_pending",
            "submission is no longer pending",
        ));
    }
    Ok(())
}

async fn exact_record(
    state: &ServerState,
    session_id: SessionId,
    id: bcode_session_models::SubmissionId,
) -> Result<SubmissionRecord, ErrorResponse> {
    state
        .sessions
        .submission(session_id, id)
        .await
        .map_err(|error| session_failure(state, &error))?
        .ok_or_else(|| rejected("submission_not_found", "submission not found"))
}

/// Whether nothing recorded about pending input keeps the dispatcher from running it.
pub fn is_dispatchable(record: &SubmissionRecord) -> bool {
    record.status == SubmissionStatus::Pending
        && matches!(record.submission.target, SubmissionTarget::OwnTurn { .. })
        && record.context_observation.is_none()
        && record.effective_execution_descriptor().is_some()
        && validate_execution_owner(record).is_ok()
}

pub async fn status(
    state: &ServerState,
    session_id: SessionId,
) -> Result<SubmissionQueueStatus, ErrorResponse> {
    let mut observed = state
        .sessions
        .submission_queue_status(session_id)
        .await
        .map_err(|error| session_failure(state, &error))?;
    let Some(record) = observed.oldest.as_ref() else {
        return Ok(observed);
    };
    if validate_execution_owner(record).is_err() {
        observed.blocker = Some(SubmissionQueueBlocker::WorkflowAuthorityRequired);
        return Ok(observed);
    }
    let runtime = state
        .session_runtimes
        .lock()
        .await
        .get(&session_id)
        .cloned();
    let current = if let Some(runtime) = runtime {
        runtime.current_turn.lock().await.clone()
    } else {
        None
    };
    if matches!(record.status, SubmissionStatus::Activated { .. }) {
        observed.blocker = if current
            .as_ref()
            .is_some_and(|turn| turn.turn_id == record.submission.target.turn_id().0)
        {
            None
        } else {
            Some(SubmissionQueueBlocker::InterruptedTurn)
        };
        return Ok(observed);
    }
    if matches!(record.submission.target, SubmissionTarget::Steering { .. }) {
        // Steering whose target ended is carried forward as a follow-up by the runtime
        // (`steering_redirect`), so it never needs an explicit decision.
        observed.blocker = None;
        return Ok(observed);
    }
    // Status reads use canonical bounded observations, never config files or credential materialization.
    observed.blocker = match record
        .context_observation
        .as_ref()
        .map(|observation| observation.issue)
    {
        Some(bcode_session_models::SubmissionContextIssue::Unavailable) => {
            Some(SubmissionQueueBlocker::MissingContext)
        }
        Some(bcode_session_models::SubmissionContextIssue::Incompatible) => {
            Some(SubmissionQueueBlocker::IncompatibleContext)
        }
        None if record.effective_execution_descriptor().is_none() => {
            Some(SubmissionQueueBlocker::MissingContext)
        }
        None => None,
    };
    Ok(observed)
}

/// The turn that started, did not end and is not running.
///
/// # Errors
/// Returns storage errors.
pub async fn interrupted_turn(
    state: &ServerState,
    session_id: SessionId,
) -> Result<Option<String>, super::ServerError> {
    let observed = status(state, session_id)
        .await
        .map_err(|error| super::ServerError::OperationUnauthorized(error.message))?;
    Ok(observed
        .oldest
        .filter(|_| observed.blocker == Some(SubmissionQueueBlocker::InterruptedTurn))
        .map(|record| record.submission.target.turn_id().0.clone()))
}

pub async fn prepare(
    state: &ServerState,
    session_id: SessionId,
    client_id: ClientId,
    id: bcode_session_models::SubmissionId,
    expected: u64,
) -> Result<SubmissionResumeConfirmation, ErrorResponse> {
    Box::pin(prepare_inner(state, session_id, client_id, id, expected)).await
}

// A v2 recipe can name an auth profile or an exact account, but it cannot represent an
// external approval. Check at preparation and again before committing.
async fn require_representable_auth_binding(
    state: &ServerState,
    session_id: SessionId,
) -> Result<(), ErrorResponse> {
    let durable = state
        .sessions
        .current_runtime_selection(session_id)
        .await
        .map_err(|error| session_failure(state, &error))?;
    if durable.external_auth_binding.is_some() {
        return Err(external_binding_unavailable());
    }
    Ok(())
}

fn external_binding_unavailable() -> ErrorResponse {
    rejected(
        "recovery_context_unavailable",
        "submission recovery cannot reproduce an external auth binding",
    )
}

async fn prepare_inner(
    state: &ServerState,
    session_id: SessionId,
    client_id: ClientId,
    id: bcode_session_models::SubmissionId,
    expected: u64,
) -> Result<SubmissionResumeConfirmation, ErrorResponse> {
    let record = exact_record(state, session_id, id.clone()).await?;
    validate_pending(&record, expected)?;
    if matches!(record.submission.target, SubmissionTarget::Steering { .. }) {
        return Err(rejected(
            "steering_target_unavailable",
            "pending steering cannot be redirected to another turn",
        ));
    }
    require_representable_auth_binding(state, session_id).await?;
    let runtime = state
        .client_runtime_context(client_id)
        .await
        .ok_or_else(|| {
            rejected(
                "recovery_context_unavailable",
                "client configuration provenance is unavailable",
            )
        })?;
    if runtime.provider_context.external_auth_binding.is_some() {
        return Err(external_binding_unavailable());
    }
    let config = runtime
        .effective_config_toml
        .as_deref()
        .and_then(|contents| bcode_config::decode_effective_config(contents).ok())
        .ok_or_else(|| {
            rejected(
                "recovery_context_unavailable",
                "client configuration provenance is unavailable",
            )
        })?;
    let mut selection =
        session_model_selection_with_runtime_context(state, session_id, Some(runtime.clone()))
            .await;
    if selection.provider_context.external_auth_binding.is_some() {
        return Err(external_binding_unavailable());
    }
    // An exact account is recorded only under a configuration that authorizes it for the
    // session's current selection; the resumed turn verifies the same thing.
    if selection.provider_context.account_reference.is_some()
        && super::provider_accounts::authorized_turn_config(
            state,
            session_id,
            Some(&runtime),
            &mut selection.clone(),
            u64::MAX,
        )
        .await
        .is_err()
    {
        return Err(rejected(
            "recovery_context_unavailable",
            "client configuration has not authorized the session's account",
        ));
    }
    apply_turn_model_selection(&mut selection, &record.submission.admission.execution);
    let descriptor = capture_submission_execution_descriptor(
        state,
        session_id,
        &selection,
        &config,
        &record.submission.admission.execution,
        runtime.config_launch.as_deref(),
    )
    .await
    .ok_or_else(|| {
        rejected(
            "recovery_context_unavailable",
            "execution configuration has no verified durable source",
        )
    })?;
    let verified = resolve_submission_context(state, session_id, &descriptor)
        .await
        .map_err(|_| {
            rejected(
                "recovery_context_unavailable",
                "confirmed execution configuration cannot be reconstructed",
            )
        })?;
    verify_submission_model_target(state, &descriptor, &verified)
        .await
        .map_err(|_| {
            rejected(
                "recovery_context_unavailable",
                "confirmed provider model is unavailable or changed",
            )
        })?;
    Ok(SubmissionResumeConfirmation {
        version: 1,
        submission_id: id,
        expected_accepted_sequence: expected,
        descriptor,
    })
}

pub async fn resume(
    state: &Arc<ServerState>,
    session_id: SessionId,
    client_id: ClientId,
    confirmation: SubmissionResumeConfirmation,
    operation_id: String,
) -> Result<bcode_session_models::SubmissionRecoveryResult, ErrorResponse> {
    Box::pin(resume_inner(
        state,
        session_id,
        client_id,
        confirmation,
        operation_id,
    ))
    .await
}

async fn resume_inner(
    state: &Arc<ServerState>,
    session_id: SessionId,
    client_id: ClientId,
    confirmation: SubmissionResumeConfirmation,
    operation_id: String,
) -> Result<bcode_session_models::SubmissionRecoveryResult, ErrorResponse> {
    if confirmation.version != 1 {
        return Err(rejected(
            "unsupported_recovery_version",
            "unsupported recovery confirmation version",
        ));
    }
    let record = exact_record(state, session_id, confirmation.submission_id.clone()).await?;
    validate_execution_owner(&record)?;
    if let Some(result) = state
        .sessions
        .check_submission_recovery_retry(
            session_id,
            confirmation.submission_id.clone(),
            confirmation.expected_accepted_sequence,
            operation_id.clone(),
            Some(confirmation.descriptor.clone()),
        )
        .await
        .map_err(|error| session_failure(state, &error))?
    {
        return Ok(result);
    }
    let prepared = Box::pin(prepare(
        state,
        session_id,
        client_id,
        confirmation.submission_id.clone(),
        confirmation.expected_accepted_sequence,
    ))
    .await?;
    if prepared != confirmation {
        return Err(rejected(
            "recovery_context_changed",
            "confirmed execution selection differs from the requesting client",
        ));
    }
    let runtime_context = resolve_submission_context(state, session_id, &confirmation.descriptor)
        .await
        .map_err(|_| {
            rejected(
                "recovery_context_changed",
                "confirmed execution configuration is unavailable or changed",
            )
        })?;
    verify_submission_model_target(state, &confirmation.descriptor, &runtime_context)
        .await
        .map_err(|_| {
            rejected(
                "recovery_context_changed",
                "confirmed provider model is unavailable or changed",
            )
        })?;
    let ownership = state
        .sessions
        .acquire_session_ownership(
            session_id,
            bcode_session::SessionOwnershipKind::QueuedCommand,
        )
        .await
        .map_err(|error| session_failure(state, &error))?;
    let lock = turn_admission_lock(state, session_id).await;
    let guard = lock.lock().await;
    // Looked up under the admission lock, so the runtime cannot retire before authorization
    // makes the submission pending again (see `enqueue_prompt_submission_inner`).
    let handle = live_submission_runtime(state, session_id).await;
    require_representable_auth_binding(state, session_id).await?;
    let result = state
        .sessions
        .authorize_submission_recovery(
            session_id,
            confirmation.submission_id.clone(),
            confirmation.expected_accepted_sequence,
            operation_id,
            confirmation.descriptor,
        )
        .await
        .map_err(|error| session_failure(state, &error))?;
    drop(guard);
    if result.record.status == SubmissionStatus::Pending {
        wake_pending_submission(
            &handle,
            confirmation.submission_id,
            Some(runtime_context),
            ownership,
        )
        .await;
    }
    Ok(result)
}

/// Explicitly end one orphaned interactive turn, without replaying any invocation.
/// False means this is not the exact interrupted queue head; ordinary cancellation may apply.
///
/// # Errors
/// Returns storage, ownership, concurrent-change, and incomplete-evidence errors.
pub async fn end_interrupted_turn(
    state: &Arc<ServerState>,
    session_id: SessionId,
    turn_id: &str,
) -> Result<bool, super::ServerError> {
    let ended = {
        // A recovery that goes on with the turn must not store its open round after its end.
        let lock = super::restart_answers::recovery_lock(state, session_id).await;
        let _serialized = lock.lock().await;
        // A turn that a recovery went on with takes its cancellation itself.
        if super::turn_rounds::goes_on(state, session_id, turn_id) {
            return Ok(false);
        }
        // Nothing can be ended while other work is scheduled, so nothing is stored either.
        if !super::session_operations::has_scheduled_work(state, session_id).await {
            super::turn_rounds::cancel_kept(state, session_id, turn_id).await?;
        }
        end_orphaned_turn(state, session_id, turn_id, Ending::Explicit).await?
    };
    if ended {
        // No actor ran the turn that could have done this. It comes before later input runs.
        Box::pin(super::native_delegation::cancel_turn_dependents(
            state, session_id, turn_id,
        ))
        .await;
        // Wake the actor so the next FIFO item can run.
        let _handle = live_submission_runtime(state, session_id).await;
    }
    Ok(ended)
}

/// Cancel the input that would start `turn_id` while it still waits in the queue, whoever
/// queued it, as a cancellation of the same turn once it runs would. False when nothing of the
/// turn is waiting: it started, ended, or never existed.
///
/// # Errors
/// Returns storage and ownership errors.
pub async fn cancel_queued_turn(
    state: &Arc<ServerState>,
    session_id: SessionId,
    turn_id: &str,
) -> Result<bool, super::ServerError> {
    let _ownership = state
        .sessions
        .acquire_session_ownership(
            session_id,
            bcode_session::SessionOwnershipKind::QueuedCommand,
        )
        .await?;
    // Activation takes the same lock, so what is pending here cannot start meanwhile.
    let lock = turn_admission_lock(state, session_id).await;
    let guard = lock.lock().await;
    let queued = state
        .sessions
        .pending_submissions_for_turn(
            session_id,
            bcode_session_models::TurnId(turn_id.to_owned()),
            None,
            32,
        )
        .await?
        .into_iter()
        .find(|record| matches!(record.submission.target, SubmissionTarget::OwnTurn { .. }));
    let Some(record) = queued else {
        return Ok(false);
    };
    state
        .sessions
        .cancel_submission(session_id, record.receipt.submission_id.clone())
        .await?;
    state
        .compaction_waiters
        .cancel(session_id, &record.receipt.submission_id);
    drop(guard);
    // Wake the actor so the next FIFO item can run.
    let _handle = live_submission_runtime(state, session_id).await;
    Ok(true)
}

/// End the interrupted queue head when it had only been waiting for work to report
/// ([`super::open_work`]): its model had answered and nothing of its own was running, so the
/// daemon that ran it lost nothing. False leaves the turn for its user to decide. Called by the
/// session's own actor, which then looks for its next input.
///
/// # Errors
/// Returns storage, ownership, concurrent-change, and incomplete-evidence errors.
pub async fn end_waiting_turn(
    state: &Arc<ServerState>,
    session_id: SessionId,
    turn_id: &str,
) -> Result<bool, super::ServerError> {
    if super::provider_retry_recovery::is_recovering(state, session_id, turn_id).await?
        || !state
            .sessions
            .interrupted_recovery_work(session_id)
            .await?
            .tools
            .is_empty()
        || !super::open_work::was_only_waiting(state, session_id).await?
    {
        return Ok(false);
    }
    end_orphaned_turn(state, session_id, turn_id, Ending::OnlyWaited).await
}

/// Events read after an activation, at most, to tell whether its turn started.
const UNSTARTED_TAIL_EVENTS: usize = 256;

/// End the interrupted queue head when its daemon stopped between activating it and recording
/// the start of its turn. No work is recorded for such a turn, so recovering abandoned work does
/// not find it, yet it holds back all later input. Its model was never asked and no tool ran, so
/// it ends as interrupted, like a turn lost later; its input is not run again. False leaves
/// everything as it is, also when the turn is just starting in this daemon.
///
/// # Errors
/// Returns storage, ownership, concurrent-change, and incomplete-evidence errors.
pub async fn end_unstarted_turn(
    state: &Arc<ServerState>,
    session_id: SessionId,
) -> Result<bool, super::ServerError> {
    let queue = state.sessions.submission_queue_status(session_id).await?;
    let Some(record) = queue.oldest else {
        return Ok(false);
    };
    // Steering joins a turn, and an execution recovers its own input. Input a workflow step
    // queued is included: the step waits for its turn to end, like any other client.
    if !matches!(record.submission.target, SubmissionTarget::OwnTurn { .. })
        || record.submission.admission.execution.correlation.is_some()
    {
        return Ok(false);
    }
    let generation = state
        .sessions
        .current_session_generation(session_id)
        .await?;
    if !never_started(state, session_id, &record, generation).await? {
        return Ok(false);
    }
    let turn_id = &record.submission.target.turn_id().0;
    end_orphaned_turn(state, session_id, turn_id, Ending::NeverStarted).await
}

/// Whether nothing recorded up to `generation` since the activation of `record` can belong to
/// its turn.
async fn never_started(
    state: &ServerState,
    session_id: SessionId,
    record: &SubmissionRecord,
    generation: u64,
) -> Result<bool, super::ServerError> {
    let SubmissionStatus::Activated {
        conversation_sequence,
        ..
    } = record.status
    else {
        return Ok(false);
    };
    if generation <= conversation_sequence {
        return Ok(true);
    }
    let after = conversation_sequence.saturating_add(1);
    let tail = state
        .sessions
        .session_events_range(session_id, after, generation, UNSTARTED_TAIL_EVENTS)
        .await?;
    let turn_id = &record.submission.target.turn_id().0;
    Ok(tail
        .last()
        .is_some_and(|event| event.sequence == generation)
        && tail
            .iter()
            .all(|event| leaves_turn_unstarted(&event.kind, turn_id)))
}

/// Whether an event after an activation leaves open that the activated turn never started.
/// Anything not listed leaves the turn for its user to decide.
fn leaves_turn_unstarted(kind: &bcode_session_models::SessionEventKind, turn_id: &str) -> bool {
    use bcode_session_models::SessionEventKind;
    match kind {
        SessionEventKind::ClientAttached { .. }
        | SessionEventKind::ClientDetached { .. }
        | SessionEventKind::SubmissionAccepted { .. }
        | SessionEventKind::SubmissionPendingCancelled { .. }
        | SessionEventKind::SubmissionContextObserved { .. }
        | SessionEventKind::SubmissionRecoveryAuthorized { .. }
        | SessionEventKind::SessionRenamed { .. }
        | SessionEventKind::AutomaticTitleUpdated { .. }
        | SessionEventKind::SystemMessage { .. }
        | SessionEventKind::PluginStatusNote { .. }
        | SessionEventKind::DelegationQueueChanged { .. }
        | SessionEventKind::OutcomeLedgerChanged { .. }
        // Recorded for the activated input itself, before its turn starts.
        | SessionEventKind::SkillSuggested { .. }
        // Work and tools of the activated turn record their start first, which is not listed, so
        // these ended earlier ones. Recovery itself records them.
        | SessionEventKind::ToolInvocationResultRecorded { .. } => true,
        SessionEventKind::RuntimeWorkFinished { work_id, .. } => {
            work_id.to_string() != format!("model_{turn_id}")
        }
        SessionEventKind::ModelTurnFinished {
            turn_id: finished, ..
        } => finished != turn_id,
        _ => false,
    }
}

/// Why an orphaned turn is ended, which decides its recorded outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// Its user gave it up: cancelled.
    Explicit,
    /// It had answered and only waited for other work: completed.
    OnlyWaited,
    /// Its daemon stopped before it started: failed as interrupted.
    NeverStarted,
}

impl Ending {
    /// Whether a queue head held up by `blocker` can be ended this way.
    const fn applies_to(self, blocker: Option<SubmissionQueueBlocker>) -> bool {
        match blocker {
            Some(SubmissionQueueBlocker::InterruptedTurn) => true,
            Some(SubmissionQueueBlocker::WorkflowAuthorityRequired) => {
                matches!(self, Self::NeverStarted)
            }
            _ => false,
        }
    }

    /// Put the outcome into the event that ends the turn, which says cancelled.
    fn record_in(self, terminal: &mut bcode_session_models::SessionEventKind) {
        let bcode_session_models::SessionEventKind::ModelTurnFinished {
            turn_id,
            outcome,
            message,
        } = terminal
        else {
            return;
        };
        match self {
            Self::Explicit => {}
            Self::OnlyWaited => {
                *outcome = bcode_session_models::ModelTurnOutcome::Completed;
                *message = None;
            }
            Self::NeverStarted => {
                *outcome = bcode_session_models::ModelTurnOutcome::Error;
                *message = Some(format!(
                    "{}: model turn {turn_id}",
                    bcode_session_models::INTERRUPTED_TURN_MESSAGE
                ));
            }
        }
    }
}

async fn end_orphaned_turn(
    state: &Arc<ServerState>,
    session_id: SessionId,
    turn_id: &str,
    ending: Ending,
) -> Result<bool, super::ServerError> {
    let ended = Box::pin(record_orphaned_end(state, session_id, turn_id, ending)).await?;
    if ended {
        // A skill that ended while the turn was open left its model to it.
        Box::pin(super::skill_models::give_back_interrupted(
            state, session_id,
        ))
        .await;
    }
    Ok(ended)
}

async fn record_orphaned_end(
    state: &Arc<ServerState>,
    session_id: SessionId,
    turn_id: &str,
    ending: Ending,
) -> Result<bool, super::ServerError> {
    use bcode_session_models::SessionEventKind;

    let _ownership = state
        .sessions
        .acquire_session_ownership(
            session_id,
            bcode_session::SessionOwnershipKind::QueuedCommand,
        )
        .await?;
    let lock = turn_admission_lock(state, session_id).await;
    let admission_guard = lock.lock().await;
    let observed = status(state, session_id)
        .await
        .map_err(|error| super::ServerError::OperationUnauthorized(error.message))?;
    let Some(record) = observed.oldest else {
        return Ok(false);
    };
    if !ending.applies_to(observed.blocker) || record.submission.target.turn_id().0 != turn_id {
        return Ok(false);
    }
    if state
        .sessions
        .session_summary(session_id)
        .await?
        .execution
        .is_some()
        || !state
            .runtime_work
            .active_ids_for_session(session_id)
            .await
            .is_empty()
    {
        return Err(super::ServerError::OperationUnauthorized(
            "interrupted turn still has execution ownership; use its authorized controls".into(),
        ));
    }
    if let Some(runtime) = state
        .session_runtimes
        .lock()
        .await
        .get(&session_id)
        .cloned()
        && (runtime.current_turn.lock().await.is_some()
            || runtime.phase.lock().await.has_active_work()
            // Later input may already wait for this turn. Only a turn that started can itself
            // be scheduled to continue.
            || (ending != Ending::NeverStarted
                && runtime
                    .queued_followups
                    .load(std::sync::atomic::Ordering::Acquire)
                    > 0))
    {
        return Err(super::ServerError::OperationUnauthorized(
            "turn execution is live or scheduled; retry after it settles".into(),
        ));
    }
    let generation = state
        .sessions
        .current_session_generation(session_id)
        .await?;
    let terminal = state
        .sessions
        .session_turn_evidence(session_id, turn_id)
        .await?;
    if terminal
        .iter()
        .any(|event| matches!(event.kind, SessionEventKind::ModelTurnFinished { .. }))
    {
        return Ok(false);
    }
    // Looked at again under the locks. The events below are saved only at this generation.
    if ending == Ending::NeverStarted
        && !never_started(state, session_id, &record, generation).await?
    {
        return Ok(false);
    }
    let mut events = interrupted_terminal_events(state, session_id, turn_id, generation).await?;
    if let Some(terminal) = events.last_mut() {
        ending.record_in(terminal);
    }
    let mut expected_generation = generation;
    for kind in events {
        let permission = match &kind {
            SessionEventKind::PermissionResolved { permission_id, .. } => {
                Some(permission_id.clone())
            }
            _ => None,
        };
        let event = state
            .sessions
            .append_event_at_generation(session_id, kind, expected_generation)
            .await?;
        expected_generation = event.sequence;
        super::publish_session_event(state, &event).await;
        if let Some(id) = permission {
            state.recovered_permissions.lock().await.remove(&id);
            state.pending_permissions.lock().await.remove(&id);
        }
    }
    drop(admission_guard);
    Ok(true)
}

const INTERRUPTED_TURN_MESSAGE: &str = "The interrupted turn was explicitly ended without replaying tools. Prior effects may have occurred; inspect them before retrying.";

fn validate_interrupted_work(
    work: &[bcode_session::db::RuntimeWorkProjection],
    turn_id: &str,
) -> Result<(), super::ServerError> {
    let mut owned = std::collections::BTreeSet::from([format!("model_{turn_id}")]);
    for _ in 0..work.len() {
        for item in work {
            if item
                .parent_work_id
                .as_ref()
                .is_some_and(|id| owned.contains(&id.to_string()))
            {
                owned.insert(item.work_id.to_string());
            }
        }
    }
    if work
        .iter()
        .any(|item| !owned.contains(&item.work_id.to_string()))
    {
        return Err(super::ServerError::OperationUnauthorized(
            "unrelated runtime work must settle before interrupted recovery".into(),
        ));
    }
    Ok(())
}

async fn interrupted_terminal_events(
    state: &ServerState,
    session_id: SessionId,
    turn_id: &str,
    generation: u64,
) -> Result<Vec<bcode_session_models::SessionEventKind>, super::ServerError> {
    use bcode_session_models::{ModelTurnOutcome, RuntimeWorkStatus, SessionEventKind};
    let bcode_session::InterruptedRecoveryWork { tools, work } =
        state.sessions.interrupted_recovery_work(session_id).await?;
    if tools.len() > 128 || work.len() > 256 {
        return Err(super::ServerError::OperationUnauthorized(
            "interrupted recovery exceeds its bounded work page".into(),
        ));
    }
    validate_interrupted_work(&work, turn_id)?;
    let message = INTERRUPTED_TURN_MESSAGE;
    let mut events = Vec::new();
    for tool in tools {
        let interval = state
            .sessions
            .session_events_range(session_id, tool.event_seq_start, generation, 1024)
            .await?;
        if interval
            .last()
            .is_none_or(|event| event.sequence != generation)
            || !matches!(interval.first().map(|event| &event.kind),
                Some(SessionEventKind::PositionedToolCallRequested { turn_id: requested_turn, .. }) if requested_turn == turn_id)
        {
            return Err(super::ServerError::OperationUnauthorized(
                "invocation ownership or bounded recovery evidence is unavailable".into(),
            ));
        }
        for event in &interval {
            if let SessionEventKind::PermissionRequested { permission_id, tool_call_id, .. } = &event.kind
                && tool_call_id == &tool.tool_call_id
                && !interval.iter().any(|event| matches!(&event.kind,
                    SessionEventKind::PermissionResolved { permission_id: id, .. } if id == permission_id))
            {
                events.push(SessionEventKind::PermissionResolved { permission_id: permission_id.clone(), approved: false });
            }
        }
        events.push(SessionEventKind::ToolInvocationResultRecorded {
            record: bcode_session_models::ToolInvocationResultRecord {
                invocation_id: tool.tool_call_id,
                model_output: message.into(),
                is_error: true,
                content: vec![bcode_session_models::ToolResultContent::Text {
                    text: message.into(),
                }],
                presentation: None,
                result: Some(bcode_session_models::ToolInvocationResult::Text {
                    text: message.into(),
                }),
            },
        });
    }
    for item in work.into_iter().rev() {
        events.push(SessionEventKind::RuntimeWorkFinished {
            work_id: item.work_id,
            finished_at_ms: Some(super::current_time_ms()),
            status: RuntimeWorkStatus::Cancelled,
            message: Some(message.into()),
        });
    }
    // The terminal event goes last: interruption before it preserves the queue blocker.
    // A retry reobserves only unfinished work, never replays a tool or reopens a terminal turn.
    events.push(SessionEventKind::ModelTurnFinished {
        turn_id: turn_id.into(),
        outcome: ModelTurnOutcome::Cancelled,
        message: Some(message.into()),
    });
    Ok(events)
}

pub async fn cancel(
    state: &Arc<ServerState>,
    session_id: SessionId,
    id: bcode_session_models::SubmissionId,
    expected: u64,
    operation_id: String,
) -> Result<bcode_session_models::SubmissionRecoveryResult, ErrorResponse> {
    let record = exact_record(state, session_id, id.clone()).await?;
    validate_execution_owner(&record)?;
    if let Some(result) = state
        .sessions
        .check_submission_recovery_retry(
            session_id,
            id.clone(),
            expected,
            operation_id.clone(),
            None,
        )
        .await
        .map_err(|error| session_failure(state, &error))?
    {
        return Ok(result);
    }
    validate_pending(&record, expected)?;
    let _ownership = state
        .sessions
        .acquire_session_ownership(
            session_id,
            bcode_session::SessionOwnershipKind::QueuedCommand,
        )
        .await
        .map_err(|error| session_failure(state, &error))?;
    let lock = turn_admission_lock(state, session_id).await;
    let guard = lock.lock().await;
    let result = state
        .sessions
        .cancel_pending_submission(session_id, id.clone(), expected, operation_id)
        .await
        .map_err(|error| session_failure(state, &error))?;
    state.compaction_waiters.cancel(session_id, &id);
    drop(guard);
    // Cancellation only changes this input. Wake the actor so the next FIFO item can run.
    let _handle = live_submission_runtime(state, session_id).await;
    Ok(result)
}

#[cfg(test)]
mod tests {
    /// Recipes record an exact account by reference, so it may be recovered; the account's
    /// own replay is covered with the account routing fixture.
    #[tokio::test]
    async fn restart_admits_recovery_for_a_durable_exact_account() {
        let result = Box::pin(recovery_binding_check(Some("private-account".into()), None)).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn restart_rejects_profile_only_recovery_for_external_approval() {
        let error = Box::pin(recovery_binding_check(None, Some("private-binding".into())))
            .await
            .unwrap_err();
        assert_eq!(error.code, "recovery_context_unavailable");
        assert!(!error.message.contains("private-"));
    }

    async fn recovery_binding_check(
        account_reference: Option<String>,
        external_auth_binding: Option<String>,
    ) -> Result<(), crate::ErrorResponse> {
        let root = tempfile::tempdir().unwrap();
        let sessions = bcode_session::SessionManager::persistent(root.path()).unwrap();
        let session = sessions
            .create_session(None, root.path().to_path_buf())
            .await
            .unwrap()
            .id;
        sessions
            .append_event(
                session,
                bcode_session_models::SessionEventKind::ModelChanged {
                    provider: "test.plugin".into(),
                    model: "model".into(),
                    selection_source: bcode_session_models::ModelSelectionSource::UserExplicit,
                    external_auth_binding,
                    execution_fingerprint: None,
                    account_reference,
                },
            )
            .await
            .unwrap();
        sessions.shutdown_catalog_updates().await;
        drop(sessions);
        let sessions = bcode_session::SessionManager::persistent(root.path()).unwrap();
        let state = crate::tests::test_server_state(sessions);
        let result = super::require_representable_auth_binding(&state, session).await;
        let empty = state.session_model_selections.lock().await.is_empty();
        assert!(empty);
        state.sessions.shutdown_catalog_updates().await;
        drop(state);
        result
    }
}
