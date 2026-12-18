//! Bounded replacement of a settled incompatible or provider-failed operation, under the
//! current compaction owner.
use super::{
    COMPACTION_TRACE_OWNER, CompactionCompletion, CompactionError, CompactionPlanningPolicy,
    CompactionProgressRequirement, CompactionRecoveryReason, CompactionTraceKind,
    RuntimeCommandContext, ServerState, SessionEventKind, SessionId, SessionModelSelection,
    TurnCancelState, append_context_compaction_trace, checkpoint, compaction_trace_owner,
    prepare_compaction_recovery_with_policy, restart_session_context_with_policy,
};
use std::{collections::BTreeSet, sync::Mutex};

/// Supersessions an operation chain may have accumulated and still receive an automatic
/// provider-failure replacement. The resolver independently bounds every chain to eight.
pub(super) const MAX_AUTOMATIC_PROVIDER_RECOVERIES: usize = 3;
/// Recent canonical events inspected for a later successful provider request.
const PROVIDER_SUCCESS_EVIDENCE_EVENTS: usize = 64;
/// New allowance for one automatic replacement, matching policy recovery.
const RECOVERY_BUDGET: bcode_session_models::SessionCompactionRestartBudget =
    bcode_session_models::SessionCompactionRestartBudget {
        max_provider_requests: 64,
        timeout_ms: 300_000,
    };
/// Process-local bound on retained attempt markers.
const MAX_ATTEMPT_MARKERS: usize = 4_096;

/// Blocked checkpoints this process already attempted to replace. A failed attempt is not
/// repeated on every tool round; the durable checkpoint generation still fences every attempt.
static ATTEMPTED: Mutex<BTreeSet<(SessionId, u64)>> = Mutex::new(BTreeSet::new());

/// Whether automatic replacement of a blocked operation may ever be attempted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProviderRecovery {
    /// Not a settled provider failure, already attempted here, or the chain cap is spent:
    /// explicit bounded recovery is required.
    Unavailable,
    /// Waiting for a later successful provider request before replacing the operation.
    Awaiting,
    /// A later provider request succeeded; replacement may be attempted now.
    Due,
}

/// Classify a retained blocked operation for automatic provider-failure recovery.
pub(super) async fn provider_recovery(
    state: &ServerState,
    session_id: SessionId,
    blocked: &checkpoint::LocalCheckpoint,
    supersessions: usize,
) -> ProviderRecovery {
    if !blocked.blocked_by_settled_provider_failure()
        || supersessions >= MAX_AUTOMATIC_PROVIDER_RECOVERIES
        || ATTEMPTED.lock().map_or(true, |attempted| {
            attempted.contains(&(session_id, blocked.checkpoint_sequence))
        })
    {
        return ProviderRecovery::Unavailable;
    }
    if later_provider_success(state, session_id, blocked.checkpoint_sequence).await {
        ProviderRecovery::Due
    } else {
        ProviderRecovery::Awaiting
    }
}

/// Bounded, read-only evidence that a non-compaction provider request completed after the
/// blocked checkpoint, i.e. credentials and the provider are available again.
async fn later_provider_success(state: &ServerState, session_id: SessionId, after: u64) -> bool {
    let Ok(page) = state
        .sessions
        .session_history_page(
            session_id,
            bcode_session_models::SessionHistoryQuery {
                cursor: None,
                limit: PROVIDER_SUCCESS_EVIDENCE_EVENTS,
                direction: bcode_session_models::SessionHistoryDirection::Backward,
            },
        )
        .await
    else {
        return false;
    };
    let compaction = format!("{session_id}-compact-");
    page.events.iter().any(|event| {
        event.sequence > after
            && matches!(&event.kind, SessionEventKind::ModelUsage { turn_id, usage }
                if usage.terminal && !turn_id.starts_with(&compaction))
    })
}

fn mark_attempted(session_id: SessionId, checkpoint_sequence: u64) {
    if let Ok(mut attempted) = ATTEMPTED.lock() {
        if attempted.len() >= MAX_ATTEMPT_MARKERS {
            attempted.clear();
        }
        attempted.insert((session_id, checkpoint_sequence));
    }
}

/// Replace one operation blocked by a settled provider failure with a fresh bounded operation.
///
/// The re-admission is recorded as a canonical Started/Finished rejection pair so the replacement
/// is fenced against current history; the existing ownership-fenced compare-and-supersede then
/// preserves the old checkpoint and its spent requests and binds a distinct finite allowance.
#[allow(clippy::too_many_arguments)]
pub(super) async fn recover_provider_failure(
    state: &ServerState,
    session_id: SessionId,
    selection: &SessionModelSelection,
    commands: Option<&mut RuntimeCommandContext<'_>>,
    cancel: &TurnCancelState,
    blocked_checkpoint_sequence: u64,
    progress: Option<CompactionProgressRequirement>,
    planning: CompactionPlanningPolicy,
) -> Result<CompactionCompletion, CompactionError> {
    if cancel.is_cancelled() {
        return Err(CompactionError::Cancelled);
    }
    mark_attempted(session_id, blocked_checkpoint_sequence);
    let owner = compaction_trace_owner(state, session_id).await;
    COMPACTION_TRACE_OWNER
        .scope((session_id, owner), async {
            append_context_compaction_trace(
                state,
                session_id,
                CompactionTraceKind::Started,
                "compaction_started",
                0,
                false,
                Some("re-admitting operation blocked by a settled provider failure".into()),
            )
            .await;
            append_context_compaction_trace(
                state,
                session_id,
                CompactionTraceKind::Finished,
                "compaction_finished",
                0,
                false,
                Some(format!(
                    "context compaction failed: {}",
                    CompactionError::OperationBlocked
                )),
            )
            .await;
        })
        .await;
    let result = Box::pin(replace_provider_failure(
        state, session_id, selection, commands, cancel, progress, planning,
    ))
    .await;
    if let Err(error) = &result {
        let owner = compaction_trace_owner(state, session_id).await;
        COMPACTION_TRACE_OWNER
            .scope(
                (session_id, owner),
                append_context_compaction_trace(
                    state,
                    session_id,
                    CompactionTraceKind::Finished,
                    "compaction_recovery_failed",
                    0,
                    false,
                    Some(format!("context compaction failed: {error}")),
                ),
            )
            .await;
    }
    result
}

async fn replace_provider_failure(
    state: &ServerState,
    session_id: SessionId,
    selection: &SessionModelSelection,
    commands: Option<&mut RuntimeCommandContext<'_>>,
    cancel: &TurnCancelState,
    progress: Option<CompactionProgressRequirement>,
    planning: CompactionPlanningPolicy,
) -> Result<CompactionCompletion, CompactionError> {
    let preparation = prepare_compaction_recovery_with_policy(
        state,
        selection,
        &bcode_session_models::SessionCompactionRecoveryDiscoveryRequest {
            // Settled evidence only: nothing unresolved is abandoned automatically.
            version: 1,
            session_id,
            operation_id: uuid::Uuid::new_v4(),
            budget: RECOVERY_BUDGET,
        },
        planning,
    )
    .await?;
    let request = preparation.restart.ok_or_else(|| {
        preparation.blocker.map_or(
            CompactionError::OperationBlocked,
            CompactionError::RecoveryBlocked,
        )
    })?;
    let blocked = checkpoint::load_archived_checkpoint(state, &request).await?;
    if !blocked.blocked_by_settled_provider_failure() {
        return Err(CompactionError::OperationBlocked);
    }
    Box::pin(restart_session_context_with_policy(
        state,
        &request,
        selection,
        commands,
        cancel,
        Some(planning),
        None,
        progress,
        true,
    ))
    .await
}

/// Why a retained operation is automatically superseded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Supersession {
    /// Its frozen policy is incompatible with the selected operation.
    PolicyChanged,
    /// Its frozen prefix cannot reclaim what the current context needs; a fresh selection
    /// covers more history.
    StaleSelection,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn recover_policy_change(
    state: &ServerState,
    session_id: SessionId,
    selection: &SessionModelSelection,
    commands: Option<&mut RuntimeCommandContext<'_>>,
    cancel: &TurnCancelState,
    first_kept_sequence: Option<u64>,
    progress: Option<CompactionProgressRequirement>,
    planning: CompactionPlanningPolicy,
    reason: Supersession,
) -> Result<CompactionCompletion, CompactionError> {
    let fresh_selection = reason == Supersession::StaleSelection;
    let unavailable = || {
        CompactionError::RecoveryRequired(if fresh_selection {
            CompactionRecoveryReason::StaleSelection
        } else {
            CompactionRecoveryReason::PolicyChanged
        })
    };
    if cancel.is_cancelled() {
        return Err(CompactionError::Cancelled);
    }
    // Explicit manual Compact authorizes fresh summary work while retaining the old charge
    // and abandoning only its missing response. Background recovery still requires settlement.
    let manual = state
        .session_current_turn(session_id)
        .await
        .is_some_and(|turn| {
            turn.kind == super::RuntimeOperationKind::ManualCompaction
                && !turn.cancel_state.is_cancelled()
        });
    let preparation = prepare_compaction_recovery_with_policy(
        state,
        selection,
        &bcode_session_models::SessionCompactionRecoveryDiscoveryRequest {
            version: if manual { 2 } else { 1 },
            session_id,
            operation_id: uuid::Uuid::new_v4(),
            budget: bcode_session_models::SessionCompactionRestartBudget {
                max_provider_requests: 64,
                timeout_ms: 300_000,
            },
        },
        planning,
    )
    .await?;
    let request = preparation.restart.ok_or_else(|| {
        preparation
            .blocker
            .map_or_else(unavailable, CompactionError::RecoveryBlocked)
    })?;
    let checkpoint = checkpoint::load_archived_checkpoint(state, &request).await?;
    if !fresh_selection && !checkpoint.is_original_operation() && !checkpoint.needs_upgrade() {
        return Err(unavailable());
    }
    // The existing compare-and-supersede transaction preserves original bytes and counters,
    // verifies terminal request evidence, and binds the distinct replacement allowance.
    Box::pin(restart_session_context_with_policy(
        state,
        &request,
        selection,
        commands,
        cancel,
        Some(planning),
        first_kept_sequence,
        progress,
        fresh_selection,
    ))
    .await
}
