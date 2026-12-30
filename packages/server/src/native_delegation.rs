//! Native Bcode child-session delegation for authenticated tool invocations.
//!
//! A plugin tool invoked in a parent session reaches these operations through the host-owned
//! `native-delegation/v1` service. Authority is bound to the invocation the host is
//! executing, never to the payload: the caller is always the invoking session, and a child is
//! controllable only when its canonical parent is that session and its canonical creation
//! retains a [`SessionDelegationIntent`].
//!
//! * **Same daemon and location.** Children are created and run through the ordinary session
//!   application paths of this daemon; nothing is launched as a subprocess.
//! * **Authorization.** Each child turn is admitted with a permission mode derived from the
//!   retained intent: `inherit` bypasses only while the parent's delegating turn and session
//!   are in bypass (and narrows with the parent), `agent_profile` enforces, `always_ask` asks
//!   before every permission-gated action.
//! * **Interactions.** Child permission requests and questions are routed to the parent's
//!   view. The user can answer all of them, the parent session those that
//!   [`super::delegated_prompts`] lets it.
//! * **Cancellation.** Children delegated with `cancel_with_turn` are interrupted when the
//!   delegating parent turn is cancelled ([`cancel_turn_dependents`]). Others keep running.
//! * **Bounded reads.** Summaries read activity, one creation event and a bounded history tail;
//!   they never replay a child's history.

use std::collections::{BTreeMap, BTreeSet};
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, Instant};

use crate::worktree_locks::DirectoryGuard;
use bcode_plugin_sdk::child_outcome::ChildOutcome;
use bcode_plugin_sdk::{NestedCall, ServiceOutcome};
use bcode_session_models::delegation::{
    MAX_DELEGATION_DETAIL_BYTES, MAX_DELEGATION_FAILURE_BYTES,
    MAX_DELEGATION_INTERACTION_PREVIEW_BYTES, MAX_DELEGATION_INTERACTION_RESOURCES,
    MAX_DELEGATION_PENDING, MAX_DELEGATION_RESULT_PREVIEW_BYTES, NativeAdmissionResponse,
    NativeChildStatus, NativeChildSummary, NativeContextRequest, NativeContextResponse,
    NativeContinueRequest, NativeControlResponse, NativeDelegateRequest, NativeDelegationAgent,
    NativeDelegationLimits, NativeDelegationWorktree, NativeInterruptRequest,
    NativePendingInteraction, NativePendingKind, NativeResultRequest, NativeSummariesResponse,
    NativeWaitRequest, NativeWaitUntil, SESSION_DELEGATION_INTENT_VERSION, SessionDelegationIntent,
    SessionDelegationPermissions, bounded_single_line,
};
use bcode_session_models::delegation_queue::{DelegationQueueTask, DelegationTaskState};
use bcode_session_models::delegation_wire::Operation;
use bcode_session_models::native_delegation_bpdl::native_delegation::{self as contract, client};
use bcode_session_models::{
    ClientId, ExecutionInteractionRoute, ModelTurnOutcome, SessionActivityQuery,
    SessionActivityScope, SessionActivityState, SessionChildCreateRequest, SessionEventKind,
    SessionHistoryDirection, SessionHistoryQuery, SessionId, SessionSpawnRequest, SessionSummary,
    TurnAdmission, TurnAdmissionMetadata, TurnExecutionOptions, TurnOrigin, TurnPermissionMode,
    TurnPriority,
};

use crate::{ServerState, TurnCancelState};

/// Producer recorded on turns admitted by native delegation.
pub const TURN_PRODUCER: &str = "bcode.native-delegation";

const HISTORY_PAGE: usize = 64;
const MAX_HISTORY_PAGES: usize = 4;
const CHILD_PAGE: usize = 128;
const MAX_CHILD_PAGES: usize = 16;
const MAX_CANCEL_SCAN_PAGES: usize = 2;
const MAX_CONTEXT_DEPTH_WALK: u32 = 256;
const WAIT_POLL: Duration = Duration::from_secs(2);
/// Poll interval while a wait follows a queued task, whose queue changes publish no activity.
const WAIT_TASK_POLL: Duration = Duration::from_millis(500);

/// Per-parent in-flight delegation slot reservations.
///
/// Serializes the bounded active-children check and slot insertion per parent so parallel
/// `delegate` calls cannot collectively exceed `max_active_children`, while allowing admitted
/// children to spawn concurrently.
#[derive(Debug, Default)]
pub struct DelegationReservations {
    parent_locks: StdMutex<BTreeMap<SessionId, Weak<tokio::sync::Mutex<()>>>>,
    in_flight: StdMutex<BTreeMap<SessionId, BTreeMap<SessionId, usize>>>,
}

impl DelegationReservations {
    /// Acquire a handle to `parent`'s admission lock without holding it yet.
    fn parent_lock(&self, parent: SessionId) -> ParentLockHandle<'_> {
        let mut locks = self
            .parent_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let lock = locks
            .get(&parent)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                let lock = Arc::new(tokio::sync::Mutex::new(()));
                locks.insert(parent, Arc::downgrade(&lock));
                lock
            });
        drop(locks);
        ParentLockHandle {
            reservations: self,
            parent,
            lock,
        }
    }

    /// Distinct child identities currently reserved in flight for `parent`.
    fn reserved_for(&self, parent: SessionId) -> BTreeSet<SessionId> {
        self.in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&parent)
            .map_or_default(|children| children.keys().copied().collect())
    }

    /// Record an in-flight reservation for `(parent, child)` until the returned guard drops.
    fn reserve(&self, parent: SessionId, child: SessionId) -> DelegationReservationGuard<'_> {
        let mut in_flight = self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let count = in_flight
            .entry(parent)
            .or_default()
            .entry(child)
            .or_insert(0);
        *count = count.saturating_add(1);
        drop(in_flight);
        DelegationReservationGuard {
            reservations: self,
            parent,
            child,
        }
    }

    /// Release one in-flight reservation for `(parent, child)`.
    fn release(&self, parent: SessionId, child: SessionId) {
        let mut in_flight = self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let remove_parent = in_flight.get_mut(&parent).is_some_and(|children| {
            if let Some(count) = children.get_mut(&child) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    children.remove(&child);
                }
            }
            children.is_empty()
        });
        if remove_parent {
            in_flight.remove(&parent);
        }
    }

    #[cfg(test)]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    #[cfg(test)]
    #[must_use]
    pub fn has_parent_lock(&self, parent: SessionId) -> bool {
        self.parent_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&parent)
    }

    #[cfg(test)]
    pub fn reserve_for_test(
        &self,
        parent: SessionId,
        child: SessionId,
    ) -> DelegationReservationGuard<'_> {
        self.reserve(parent, child)
    }

    #[cfg(test)]
    #[must_use]
    pub fn parent_lock_for_test(&self, parent: SessionId) -> ParentLockHandle<'_> {
        self.parent_lock(parent)
    }
}

/// Keeps a parent's admission mutex alive for one check-and-reserve call and prunes dead entries
/// from the lock table on drop.
pub struct ParentLockHandle<'a> {
    reservations: &'a DelegationReservations,
    parent: SessionId,
    lock: Arc<tokio::sync::Mutex<()>>,
}

impl ParentLockHandle<'_> {
    /// Lock `parent`'s admission mutex.
    pub async fn lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.lock.lock().await
    }
}

impl Drop for ParentLockHandle<'_> {
    fn drop(&mut self) {
        let mut locks = self
            .reservations
            .parent_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if Arc::strong_count(&self.lock) == 1
            && locks
                .get(&self.parent)
                .is_some_and(|weak| std::ptr::eq(weak.as_ptr(), Arc::as_ptr(&self.lock)))
        {
            locks.remove(&self.parent);
        }
    }
}

/// RAII guard holding one in-flight delegation slot reservation for `(parent, child)`.
#[must_use = "dropping the reservation guard releases the reserved delegation slot"]
pub struct DelegationReservationGuard<'a> {
    reservations: &'a DelegationReservations,
    parent: SessionId,
    child: SessionId,
}

impl Drop for DelegationReservationGuard<'_> {
    fn drop(&mut self) {
        self.reservations.release(self.parent, self.child);
    }
}

/// A typed operation failure returned to the invoking plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// Fixed failure code.
    pub code: &'static str,
    /// Host-authored detail.
    pub message: String,
}

impl Failure {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// The plugin-facing outcome.
    ///
    /// Messages are host-authored diagnostics (fixed text, typed codes, limits and identities
    /// the caller supplied), never provider, child or external-agent output. They are still
    /// bounded to one line of [`MAX_DELEGATION_DETAIL_BYTES`] here so a plugin may forward them
    /// as a typed detail.
    pub fn outcome(self) -> ServiceOutcome {
        ServiceOutcome::failed(
            self.code,
            bounded_single_line(&self.message, MAX_DELEGATION_DETAIL_BYTES),
        )
    }
}

/// Failure code of a session that does not exist.
const NOT_FOUND: &str = "native_delegation_not_found";

pub fn session_failure(error: &bcode_session::SessionError) -> Failure {
    match error {
        bcode_session::SessionError::NotFound(_) => Failure::new(NOT_FOUND, "session not found"),
        _ => Failure::new(
            "native_delegation_unavailable",
            "session state could not be read",
        ),
    }
}

/// The delegating invocation, bound by the host from the tool call it is executing.
#[derive(Debug, Clone, Copy)]
pub struct Caller<'a> {
    /// Session whose tool invocation is calling.
    pub session_id: SessionId,
    /// Plugin owning the invoked tool.
    pub plugin_id: &'a str,
    /// Tool invocation identity.
    pub invocation_id: &'a str,
    /// The invocation's turn cancellation state.
    pub cancel_state: &'a TurnCancelState,
}

impl<'a> Caller<'a> {
    /// The invocation `invocation_id` of `plugin_id`'s tool in `session_id`.
    #[must_use]
    pub const fn new(
        session_id: SessionId,
        plugin_id: &'a str,
        invocation_id: &'a str,
        cancel_state: &'a TurnCancelState,
    ) -> Self {
        Self {
            session_id,
            plugin_id,
            invocation_id,
            cancel_state,
        }
    }
}

/// Answer one native delegation call of an authenticated invocation.
pub async fn invocation(
    state: &Arc<ServerState>,
    caller: Caller<'_>,
    call: &NestedCall,
) -> ServiceOutcome {
    if caller.cancel_state.is_cancelled() {
        return ServiceOutcome::Cancelled;
    }
    if let Err(failure) =
        crate::session_operations::require_selected_location(state, caller.session_id).await
    {
        return ServiceOutcome::failed(failure.code, failure.message);
    }
    let operation = call.operation.as_str();
    let outcome = match operation {
        _ if operation == contract::OP_DELEGATE.as_str() => {
            serve::<client::DelegateEndpoint, _, _>(call, |input| delegate(state, caller, input))
                .await
        }
        _ if operation == contract::OP_CONTINUE_CHILD.as_str() => {
            serve::<client::ContinueChildEndpoint, _, _>(call, |input| {
                continue_child(state, caller, input)
            })
            .await
        }
        _ if operation == contract::OP_RESULT.as_str() => {
            serve::<client::ResultEndpoint, _, _>(call, |input| result(state, caller, input)).await
        }
        _ if operation == contract::OP_WAIT.as_str() => {
            serve::<client::WaitEndpoint, _, _>(call, |input| wait(state, caller, input)).await
        }
        _ if operation == contract::OP_RESPOND.as_str() => {
            serve::<client::RespondEndpoint, _, _>(call, |input| {
                crate::delegated_prompts::respond(state, caller, input)
            })
            .await
        }
        _ if operation == contract::OP_INTERRUPT.as_str() => {
            serve::<client::InterruptEndpoint, _, _>(call, |input| interrupt(state, caller, input))
                .await
        }
        _ if operation == contract::OP_CONTEXT.as_str() => {
            serve::<client::ContextEndpoint, _, _>(call, |input| context(state, caller, input))
                .await
        }
        _ if operation == contract::OP_ENQUEUE.as_str() => {
            serve::<client::EnqueueEndpoint, _, _>(call, |input| {
                crate::delegation_queue::enqueue(state, caller, input)
            })
            .await
        }
        _ if operation == contract::OP_QUEUE.as_str() => {
            serve::<client::QueueEndpoint, _, _>(call, |input| {
                crate::delegation_queue::queue(state, caller, input)
            })
            .await
        }
        _ if operation == contract::OP_DEQUEUE.as_str() => {
            serve::<client::DequeueEndpoint, _, _>(call, |input| {
                crate::delegation_queue::dequeue(state, caller, input)
            })
            .await
        }
        _ if operation == contract::OP_DISPATCH.as_str() => {
            serve::<client::DispatchEndpoint, _, _>(call, |input| {
                crate::delegation_queue::dispatch(state, caller, input)
            })
            .await
        }
        _ if operation == contract::OP_LEDGER.as_str() => {
            serve::<client::LedgerEndpoint, _, _>(call, |input| {
                crate::outcome_ledger::ledger(state, caller, input)
            })
            .await
        }
        _ => return ServiceOutcome::Unsupported,
    };
    outcome.unwrap_or_else(Failure::outcome)
}

/// Serve one operation `E`: read the domain request `call` carries, run `operation` and answer
/// its domain response.
async fn serve<E, F, Fut>(call: &NestedCall, operation: F) -> Result<ServiceOutcome, Failure>
where
    E: Operation,
    F: FnOnce(E::Asked) -> Fut,
    Fut: Future<Output = Result<E::Answer, Failure>>,
{
    let input = call
        .read::<E>()
        .map(E::asked)
        .ok_or_else(|| Failure::new("native_delegation_invalid_request", "invalid request"))?;
    let answer = operation(input).await?;
    Ok(ServiceOutcome::answer::<E>(&E::response(answer)))
}

/// Delegation calls named by their operation and carrying JSON, as the tests of this crate
/// write them.
#[cfg(test)]
pub mod by_name {
    use super::{Arc, Caller, NestedCall, ServerState, ServiceOutcome, client};
    use bmux_plugin_sdk::TypedServiceEndpoint;
    use futures::future::BoxFuture;
    use serde::{Serialize, de::DeserializeOwned};
    use serde_json::Value;

    /// The JSON form of a [`ServiceOutcome`].
    #[derive(Debug, PartialEq, Eq)]
    pub enum Answer {
        Responded { payload: Value },
        Failed { code: String, message: String },
        Cancelled,
        Unsupported,
    }

    /// Call `operation` with `request`. A request that is not the operation's is sent as a
    /// frame that is not either.
    pub fn invocation<'a>(
        state: &'a Arc<ServerState>,
        caller: Caller<'a>,
        operation: impl Into<String>,
        request: Value,
    ) -> BoxFuture<'a, Answer> {
        let operation = operation.into();
        Box::pin(async move { dispatch(state, caller, &operation, request).await })
    }

    async fn dispatch(
        state: &Arc<ServerState>,
        caller: Caller<'_>,
        operation: &str,
        request: Value,
    ) -> Answer {
        macro_rules! dispatch {
            ($($endpoint:ident)+) => {
                $(if operation == client::$endpoint::OPERATION.as_str() {
                    return ask::<client::$endpoint>(state, caller, request).await;
                })+
            };
        }
        dispatch!(
            DelegateEndpoint ContinueChildEndpoint ResultEndpoint WaitEndpoint RespondEndpoint
            InterruptEndpoint ContextEndpoint EnqueueEndpoint QueueEndpoint DequeueEndpoint
            DispatchEndpoint LedgerEndpoint
        );
        panic!("unknown delegation operation {operation}")
    }

    async fn ask<E>(state: &Arc<ServerState>, caller: Caller<'_>, request: Value) -> Answer
    where
        E: TypedServiceEndpoint<Request: DeserializeOwned, Response: DeserializeOwned + Serialize>,
    {
        let frame = serde_json::json!({ "request": request });
        let call = serde_json::from_value(frame).map_or_else(
            |_| NestedCall {
                interface_id: E::INTERFACE_ID.as_str().to_owned(),
                operation: E::OPERATION.as_str().to_owned(),
                request: Vec::new(),
            },
            |request| NestedCall::new::<E>(&request).unwrap(),
        );
        match Box::pin(super::invocation(state, caller, &call)).await {
            ServiceOutcome::Responded { response } => {
                let response =
                    bcode_plugin_sdk::decode_endpoint_response_payload::<E>(&response).unwrap();
                Answer::Responded {
                    payload: serde_json::to_value(response).unwrap(),
                }
            }
            ServiceOutcome::Failed { code, message } => Answer::Failed { code, message },
            ServiceOutcome::Cancelled => Answer::Cancelled,
            ServiceOutcome::Unsupported => Answer::Unsupported,
        }
    }
}

/// The delegation intent retained in `session_id`'s canonical creation, with its parent.
///
/// Reads only the canonical child creation event.
///
/// # Errors
/// Returns canonical read errors; a session without a retained intent yields `None`.
pub async fn delegation_intent(
    state: &ServerState,
    session_id: SessionId,
) -> Result<Option<(SessionId, SessionDelegationIntent)>, bcode_session::SessionError> {
    let events = state
        .sessions
        .session_events_range(session_id, 1, 1, 1)
        .await?;
    Ok(events.into_iter().find_map(|event| match event.kind {
        SessionEventKind::ChildSessionCreated {
            spawning: Some(spawning),
            ..
        } => spawning
            .delegation
            .map(|intent| (spawning.creation.parent_id, *intent)),
        _ => None,
    }))
}

/// Verify that `child` is a delegated child of the calling session.
pub async fn require_delegated_child(
    state: &ServerState,
    caller: SessionId,
    child: SessionId,
) -> Result<(SessionSummary, SessionDelegationIntent), Failure> {
    let summary = state
        .sessions
        .session_summary_non_owning(child)
        .await
        .map_err(|error| session_failure(&error))?;
    let not_delegated = || {
        Failure::new(
            "native_delegation_not_delegated_child",
            "session is not a delegated child of the calling session",
        )
    };
    if summary.parent_id != Some(caller) {
        return Err(not_delegated());
    }
    match delegation_intent(state, child)
        .await
        .map_err(|error| session_failure(&error))?
    {
        Some((parent, intent)) if parent == caller => Ok((summary, intent)),
        _ => Err(not_delegated()),
    }
}

/// The calling invocation's turn, when it is the parent's current turn.
async fn delegating_turn(
    state: &ServerState,
    caller: Caller<'_>,
) -> Option<(String, TurnPermissionMode)> {
    let handle = state
        .session_runtimes
        .lock()
        .await
        .get(&caller.session_id)
        .cloned()?;
    let current = handle.current_turn.lock().await;
    current
        .as_ref()
        .filter(|turn| std::ptr::eq(Arc::as_ptr(&turn.cancel_state), caller.cancel_state))
        .map(|turn| {
            let mode = turn
                .execution
                .as_ref()
                .map_or(TurnPermissionMode::Enforce, |execution| {
                    execution.permission_mode
                });
            (turn.turn_id.clone(), mode)
        })
}

/// The calling invocation's turn cancellation state, when that turn is the session's current
/// turn and may pass bypass to children right now.
pub async fn bypassing_turn(
    state: &ServerState,
    caller: Caller<'_>,
) -> Option<Arc<TurnCancelState>> {
    let (_, mode) = delegating_turn(state, caller).await?;
    if !parent_bypasses(state, caller, Some(mode)) {
        return None;
    }
    let handle = state
        .session_runtimes
        .lock()
        .await
        .get(&caller.session_id)
        .cloned()?;
    let current = handle.current_turn.lock().await;
    current
        .as_ref()
        .filter(|turn| std::ptr::eq(Arc::as_ptr(&turn.cancel_state), caller.cancel_state))
        .map(|turn| Arc::clone(&turn.cancel_state))
}

/// Execution options of the calling invocation's turn, when it is the session's current turn.
pub async fn delegating_execution(
    state: &ServerState,
    caller: Caller<'_>,
) -> Option<TurnExecutionOptions> {
    let handle = state
        .session_runtimes
        .lock()
        .await
        .get(&caller.session_id)
        .cloned()?;
    let current = handle.current_turn.lock().await;
    current
        .as_ref()
        .filter(|turn| std::ptr::eq(Arc::as_ptr(&turn.cancel_state), caller.cancel_state))
        .and_then(|turn| turn.execution.clone())
}

/// Whether the parent's delegating turn may currently pass bypass to a child.
pub fn parent_bypasses(
    state: &ServerState,
    caller: Caller<'_>,
    turn_mode: Option<TurnPermissionMode>,
) -> bool {
    turn_mode == Some(TurnPermissionMode::Bypass)
        && !caller.cancel_state.bypass_revoked()
        && crate::permission_mode::current(state, caller.session_id) == TurnPermissionMode::Bypass
}

/// Permission mode for a child turn under `permissions`.
const fn child_permission_mode(
    permissions: SessionDelegationPermissions,
    parent_bypasses: bool,
) -> TurnPermissionMode {
    match permissions {
        SessionDelegationPermissions::Inherit if parent_bypasses => TurnPermissionMode::Bypass,
        SessionDelegationPermissions::Inherit | SessionDelegationPermissions::AgentProfile => {
            TurnPermissionMode::Enforce
        }
        SessionDelegationPermissions::AlwaysAsk => TurnPermissionMode::AlwaysAsk,
    }
}

/// Apply `mode` as the child's runtime mode and track inheritance so the parent can narrow it.
async fn apply_child_mode(
    state: &ServerState,
    parent: SessionId,
    child: SessionId,
    permissions: SessionDelegationPermissions,
    mode: TurnPermissionMode,
) {
    if permissions != SessionDelegationPermissions::Inherit {
        return;
    }
    if let Ok(mut links) = state.delegated_inherit_children.lock() {
        links.entry(parent).or_default().insert(child);
    }
    let session_mode = if mode == TurnPermissionMode::Bypass {
        TurnPermissionMode::Bypass
    } else {
        TurnPermissionMode::Enforce
    };
    if crate::permission_mode::current(state, child) != session_mode {
        Box::pin(crate::permission_mode::set(state, child, session_mode)).await;
    }
}

/// Give `child`, a managed harness child a tool call of `parent` just opened or continued, the
/// parent's mode under [`SessionDelegationPermissions::Inherit`]: bypass only when
/// `parent_bypasses` (the parent's delegating turn was admitted in bypass, has not been stepped
/// out, and the parent session is in bypass), otherwise enforce. The child is linked to the
/// parent like a native delegated child, so stepping the parent out of bypass steps the child
/// out too. Returns the child's resulting mode.
pub async fn inherit_permission_mode(
    state: &ServerState,
    parent: SessionId,
    child: SessionId,
    parent_bypasses: bool,
) -> TurnPermissionMode {
    let mode = child_permission_mode(SessionDelegationPermissions::Inherit, parent_bypasses);
    apply_child_mode(
        state,
        parent,
        child,
        SessionDelegationPermissions::Inherit,
        mode,
    )
    .await;
    mode
}

/// Children whose runtime bypass is inherited from `parent`.
pub fn inherited_children(state: &ServerState, parent: SessionId) -> Vec<SessionId> {
    state
        .delegated_inherit_children
        .lock()
        .ok()
        .and_then(|links| links.get(&parent).cloned())
        .map_or_default(|children| children.into_iter().collect())
}

/// Forget delegation links for a session that went away.
pub fn forget(state: &ServerState, session_id: SessionId) {
    if let Ok(mut links) = state.delegated_inherit_children.lock() {
        links.remove(&session_id);
        for children in links.values_mut() {
            children.remove(&session_id);
        }
    }
    if let Ok(mut dependents) = state.delegated_turn_dependents.lock() {
        dependents.retain(|(parent, _), children| {
            children.remove(&session_id);
            *parent != session_id && !children.is_empty()
        });
    }
}

/// The reasoning a delegated child starts with: the parent session's effort and summary, so a
/// sub-agent works as hard as the conversation that started it. A child that names a model of
/// its own gets that model's defaults.
fn child_reasoning(
    parent: &crate::SessionModelSelection,
    explicit_model: bool,
) -> Option<Box<bcode_session_models::TurnReasoningOptions>> {
    if explicit_model || (parent.reasoning_effort.is_none() && parent.reasoning_summary.is_none()) {
        return None;
    }
    Some(Box::new(bcode_session_models::TurnReasoningOptions {
        effort: parent.reasoning_effort.clone(),
        summary: parent.reasoning_summary.clone(),
    }))
}

/// Execution options for a delegated child turn: interactions surface in the parent's view.
fn execution_options(
    caller: SessionId,
    mode: TurnPermissionMode,
    agent: Option<String>,
    model: Option<String>,
) -> TurnExecutionOptions {
    TurnExecutionOptions {
        interaction_route: Some(ExecutionInteractionRoute {
            version: 1,
            destination_session_id: caller,
        }),
        permission_mode: mode,
        agent_profile: agent,
        model_id: model,
        ..TurnExecutionOptions::default()
    }
}

/// Depth of `summary` below its root, walking at most `bound` ancestors.
///
/// Returns `None` when the walk exceeds `bound`.
async fn depth_within(
    state: &ServerState,
    summary: &SessionSummary,
    bound: u32,
) -> Result<Option<u32>, Failure> {
    let mut depth = 0_u32;
    let mut parent = summary.parent_id;
    while let Some(next) = parent {
        depth = depth.saturating_add(1);
        if depth > bound {
            return Ok(None);
        }
        parent = state
            .sessions
            .session_summary_non_owning(next)
            .await
            .map_err(|error| session_failure(&error))?
            .parent_id;
    }
    Ok(Some(depth))
}

fn is_active(states: &[SessionActivityState]) -> bool {
    states
        .iter()
        .copied()
        .any(crate::session_operations::is_live_activity)
}

/// Count active direct children of `parent` together with in-flight reservations, stopping once
/// `bound` is reached.
pub async fn active_children(
    state: &ServerState,
    parent: SessionId,
    excluding: SessionId,
    bound: u32,
) -> Result<u32, Failure> {
    active_child_ids(state, parent, excluding, bound)
        .await
        .map(|active| u32::try_from(active.len()).unwrap_or(u32::MAX))
}

/// Active direct children of `parent` together with in-flight reservations, stopping once
/// `bound` are found.
pub async fn active_child_ids(
    state: &ServerState,
    parent: SessionId,
    excluding: SessionId,
    bound: u32,
) -> Result<BTreeSet<SessionId>, Failure> {
    let mut active = state.delegation_reservations.reserved_for(parent);
    active.remove(&excluding);
    let bound_usize = usize::try_from(bound).unwrap_or(usize::MAX);
    if active.len() >= bound_usize {
        return Ok(active);
    }
    let mut after = None;
    for _ in 0..MAX_CHILD_PAGES {
        let page = crate::session_operations::activity(
            state,
            parent,
            SessionActivityQuery {
                scope: SessionActivityScope::DirectChildren,
                after,
                limit: CHILD_PAGE,
            },
        )
        .await
        .map_err(|error| session_failure(&error))?;
        for child in page
            .descendants
            .iter()
            .filter(|child| child.session_id != excluding && is_active(&child.states))
        {
            active.insert(child.session_id);
            if active.len() >= bound_usize {
                return Ok(active);
            }
        }
        if page.next_after.is_none() {
            break;
        }
        after = page.next_after;
    }
    Ok(active)
}

async fn enforce_limits<'a>(
    state: &'a ServerState,
    parent: &SessionSummary,
    child_id: SessionId,
    limits: NativeDelegationLimits,
) -> Result<DelegationReservationGuard<'a>, Failure> {
    if let Some(max_depth) = limits.max_depth {
        // The child sits one level below the parent.
        let parent_bound = max_depth.saturating_sub(1);
        if depth_within(state, parent, parent_bound).await?.is_none() {
            return Err(Failure::new(
                "native_delegation_depth_exceeded",
                format!("delegation would exceed the configured maximum depth of {max_depth}"),
            ));
        }
    }
    let parent_lock = state.delegation_reservations.parent_lock(parent.id);
    let lock_guard = parent_lock.lock().await;
    let active = active_children(state, parent.id, child_id, limits.max_active_children).await?;
    if active >= limits.max_active_children {
        return Err(Failure::new(
            "native_delegation_active_children_exhausted",
            format!(
                "the session already has {active} active delegated or child sessions (limit {}); wait for some to settle",
                limits.max_active_children
            ),
        ));
    }
    let reservation = state.delegation_reservations.reserve(parent.id, child_id);
    drop(lock_guard);
    Ok(reservation)
}

fn register_turn_dependent(
    state: &ServerState,
    parent: SessionId,
    turn_id: &str,
    child: SessionId,
) {
    if let Ok(mut dependents) = state.delegated_turn_dependents.lock() {
        dependents
            .entry((parent, turn_id.to_owned()))
            .or_default()
            .insert(child);
    }
}

/// Composed spawn request for a delegated child; interactions route to the parent.
fn spawn_request(
    start: &ChildStart<'_>,
    input: NativeDelegateRequest,
    parent: &SessionSummary,
    intent: SessionDelegationIntent,
    mode: TurnPermissionMode,
    agent: Option<String>,
) -> SessionSpawnRequest {
    let working_directory = input
        .working_directory
        .unwrap_or_else(|| parent.working_directory.clone());
    SessionSpawnRequest {
        version: 1,
        creation: SessionChildCreateRequest {
            child_id: input.child_id,
            parent_id: start.parent,
            name: input.title.clone(),
            working_directory: working_directory.clone(),
        },
        worktree_directory: input.worktree.then_some(working_directory),
        input: input.prompt,
        admission: TurnAdmissionMetadata {
            origin: Some(TurnOrigin {
                producer: TURN_PRODUCER.into(),
                correlation_id: Some(start.invocation_id.to_owned()),
                display_label: input.title,
            }),
            priority: TurnPriority::Interactive,
            idempotency_key: Some(input.child_id.to_string()),
            execution: execution_options(start.parent, mode, agent, input.model),
            ..TurnAdmissionMetadata::default()
        },
        auth_profile: None,
        managed: None,
        delegation: Some(Box::new(intent)),
    }
}

// A detached parent may use ordinary startup defaults, but those defaults cannot
// authorize a pinned account. Do not let a matching model on an attached client
// replace the account selected by the parent, either.
//
// An attached client launched from configuration carries that configuration's route
// (often a pool), not an account the user later picked for the session. The parent's
// own turn already verified a caller configuration for its current account selection;
// the child is spawned under that configuration and revalidates the account against it.
pub async fn child_runtime(
    state: &ServerState,
    parent: SessionId,
    selection: &crate::SessionModelSelection,
) -> Result<Option<crate::ClientRuntimeContext>, Failure> {
    let Some(account) = selection.provider_context.account_reference.as_ref() else {
        return Ok(crate::delegation_runtime_context(state, parent).await);
    };
    let unavailable = |reason: &str| {
        Failure::new(
            ACCOUNT_UNAVAILABLE,
            format!("the parent session pins a provider account, but {reason}"),
        )
    };
    let attached = crate::attached_client_runtime_context(state, parent, selection).await;
    if let Some(context) = attached.as_ref().filter(|context| {
        context.effective_config_toml.is_some()
            && context.provider_context.account_reference.as_ref() == Some(account)
            && context.selected_provider_plugin_id == selection.provider_plugin_id
            && context.selected_model_id == selection.model_id
    }) {
        return Ok(Some(context.clone()));
    }
    // The child pins the account itself, which needs the configuration's launch provenance
    // as well as its contents.
    let mut caller = crate::provider_accounts::authorized_account_caller(state, parent).await;
    if caller.is_none() {
        Box::pin(reauthorize_account(state, parent, selection)).await;
        caller = crate::provider_accounts::authorized_account_caller(state, parent).await;
    }
    let caller = caller
        .ok_or_else(|| {
            unavailable(
                "no caller configuration has verified that account for the parent's current model selection; run a turn in the parent from a client whose configuration authorizes the account, then delegate again",
            )
        })?;
    if caller.launch.is_none() {
        return Err(unavailable(
            "the configuration that verified the account carries no launch provenance, so a child could not pin the account",
        ));
    }
    caller
        .runtime_context(
            selection,
            attached.and_then(|context| context.working_directory),
        )
        .map(Some)
        .ok_or_else(|| unavailable("the verified configuration could not be passed to the child"))
}

/// Verify the parent's account selection again with the recorded context of its latest turn.
///
/// Which caller verified the account is daemon memory: a restarted daemon has none until the
/// parent's next turn, although the turn's stored recipe reproduces that caller's configuration.
/// The usual checks decide whether that configuration still authorizes the current selection.
async fn reauthorize_account(
    state: &ServerState,
    parent: SessionId,
    selection: &crate::SessionModelSelection,
) {
    let Some(descriptor) = Box::pin(crate::stalled_submissions::origin(state, parent))
        .await
        .ok()
        .flatten()
        .and_then(|origin| origin.descriptor)
        .filter(|descriptor| {
            descriptor.account_reference == selection.provider_context.account_reference
                && Some(&descriptor.provider) == selection.provider_plugin_id.as_ref()
        })
    else {
        return;
    };
    let Ok(context) = Box::pin(crate::resolve_submission_context(
        state,
        parent,
        &descriptor,
    ))
    .await
    else {
        return;
    };
    let mut selection = selection.clone();
    if let Err(reason) = crate::provider_accounts::authorized_turn_config(
        state,
        parent,
        Some(&context),
        &mut selection,
        u64::MAX,
    )
    .await
    {
        tracing::debug!(%parent, reason, "recorded context does not authorize the parent's account");
    }
}

/// Check that the child can use the inherited account before anything is created for it.
///
/// A child created first and refused after would be left without a turn.
async fn preflight_account(
    state: &ServerState,
    runtime: Option<&crate::ClientRuntimeContext>,
) -> Result<(), Failure> {
    let Some((context, account)) = runtime.and_then(|context| {
        let account = context.provider_context.account_reference.as_deref()?;
        Some((context, account))
    }) else {
        return Ok(());
    };
    let refused = |code, reason: &str| {
        Failure::new(
            code,
            format!("the inherited account could not be selected for the child: {reason}"),
        )
    };
    let config = crate::provider_accounts::explicit_config(Some(context))
        .map_err(|reason| refused("native_delegation_spawn_failed", &reason))?;
    let model = context.selected_model_id.as_deref().ok_or_else(|| {
        refused(
            "native_delegation_spawn_failed",
            "the parent's model is unknown",
        )
    })?;
    crate::provider_accounts::preflight(
        state,
        &config,
        context.selected_provider_plugin_id.as_deref(),
        model,
        account,
    )
    .await
    .map(drop)
    .map_err(|error| {
        refused(
            if error.transient {
                ACCOUNT_BUSY
            } else {
                "native_delegation_spawn_failed"
            },
            &error.message,
        )
    })
}

/// The runtime context `child`'s next delegated turn would run with, when `child` is a
/// delegated child whose parent can supply one.
pub async fn delegated_child_runtime(
    state: &ServerState,
    child: SessionId,
) -> Option<crate::ClientRuntimeContext> {
    let (parent, _) = delegation_intent(state, child).await.ok().flatten()?;
    let selection = crate::session_model_selection(state, parent).await;
    Box::pin(child_runtime(state, parent, &selection))
        .await
        .ok()
        .flatten()
}

/// Spawn failures whose identical retry reconciles with the same child.
///
/// Creation is idempotent by child identity and the initial turn by its admission identity, so
/// retrying the identical request never creates a second child or turn. Dispatch failures are not
/// retried: their turn may already be admitted.
const RECONCILABLE_SPAWN_FAILURES: [&str; 3] = [
    crate::session_spawning::ACCOUNT_BUSY,
    "session_spawn_creation_failed",
    "session_spawn_admission_failed",
];

/// Delays before each identical retry of a reconcilable spawn failure.
const SPAWN_RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(100), Duration::from_millis(400)];

/// Spawn the child, retrying the identical request after transient creation or admission
/// failures so contention between parallel delegations does not orphan a created child.
async fn spawn_reconciling(
    state: &Arc<ServerState>,
    cancel_state: &TurnCancelState,
    runtime: Option<crate::ClientRuntimeContext>,
    request: SessionSpawnRequest,
) -> bcode_session_models::SessionSpawnResult {
    let mut delays = SPAWN_RETRY_DELAYS.iter();
    loop {
        let spawned = Box::pin(crate::session_spawning::spawn_delegated(
            state,
            runtime.clone(),
            request.clone(),
        ))
        .await;
        let Some(failure) = spawned.failure.as_ref() else {
            return spawned;
        };
        if !RECONCILABLE_SPAWN_FAILURES.contains(&failure.code.as_str())
            || cancel_state.is_cancelled()
        {
            return spawned;
        }
        let Some(delay) = delays.next() else {
            return spawned;
        };
        tracing::warn!(
            child_id = %request.creation.child_id,
            code = %failure.code,
            "delegated child spawn failed; retrying the identical request"
        );
        tokio::time::sleep(*delay).await;
    }
}

/// Failure code when the parent's pinned account cannot be passed to a child.
pub const ACCOUNT_UNAVAILABLE: &str = "native_delegation_account_unavailable";
/// Failure code when the parent's account cannot be used right now but may be shortly.
/// Transient: the same request can succeed without anyone changing anything.
pub const ACCOUNT_BUSY: &str = "native_delegation_account_busy";
/// Failure code for a worktree that could not be created for a delegated child.
const WORKTREE_FAILED: &str = "native_delegation_worktree_failed";
/// Failure code for a child worktree refused because its filesystem is below the free-space
/// floor. Transient: freeing space lets the same request succeed.
pub const DISK_SPACE_LOW: &str = "native_delegation_disk_space_low";

/// Refuse a new worktree under `root` when its filesystem has less than `floor` bytes free.
/// A zero floor disables the check; an unreadable filesystem is logged and not refused, so a
/// measurement failure never blocks delegation by itself.
fn check_worktree_space(
    disk: &crate::disk_space::DiskSpace,
    root: &std::path::Path,
    floor: u64,
) -> Result<(), Failure> {
    if floor == 0 {
        return Ok(());
    }
    let available = match disk.read(root) {
        Ok(reading) => reading.available_bytes,
        Err(error) => {
            tracing::warn!(root = %root.display(), %error, "free space for a delegated child worktree could not be read; creating it anyway");
            return Ok(());
        }
    };
    if available >= floor {
        return Ok(());
    }
    Err(Failure::new(
        DISK_SPACE_LOW,
        format!(
            "the worktree was not created: the filesystem holding {} has {} free, below the configured floor of {}. Free space there (for example remove integrated worktrees or build outputs) and retry, or delegate without a new worktree",
            root.display(),
            crate::disk_space::gib(available),
            crate::disk_space::gib(floor),
        ),
    ))
}

/// Base for a delegated child's new worktree: the parent's current `HEAD` unless the repository
/// configures an explicit base, so a child starts from the work its parent is building on.
const fn child_worktree_base(
    configured: bcode_config::WorktreeBaseRefConfig,
) -> Option<bcode_worktree_models::WorktreeBaseRef> {
    match configured {
        bcode_config::WorktreeBaseRefConfig::Auto => {
            Some(bcode_worktree_models::WorktreeBaseRef::Head)
        }
        bcode_config::WorktreeBaseRefConfig::DefaultBranch
        | bcode_config::WorktreeBaseRefConfig::Head => None,
    }
}

/// A fixed, secret-safe explanation of a worktree creation error; the daemon log keeps the cause.
fn worktree_failure(error: &bcode_worktree::WorktreeError) -> Failure {
    use bcode_worktree::WorktreeError as E;
    let detail = match error {
        E::InvalidRequest(message) => format!("invalid worktree request: {message}"),
        E::Git(_) => "git could not create the worktree; the parent's workspace must be inside a Git repository whose worktree root is writable".to_owned(),
        E::CreationBusy => error.to_string(),
        E::RemoveRefused(_) | E::Io(_) => "the worktree could not be created".to_owned(),
    };
    Failure::new(WORKTREE_FAILED, detail)
}

/// Why a child worktree was not created.
enum Creation {
    /// Refused before creation, for lack of free space.
    Refused(Failure),
    /// Creation failed.
    Failed(bcode_worktree::WorktreeError),
}

/// Create a fresh worktree of the parent's repository for a new delegated child.
///
/// Uses the repository's `[worktree]` configuration (root, branch prefix, setup) like
/// `worktree.create`, serialized with other daemon worktree creations. The worktree is never
/// removed by delegation. No removal can take it while the caller holds the returned guard.
///
/// A child works unattended, so a worktree whose setup failed is refused. The failure names it.
async fn create_child_worktree(
    state: &ServerState,
    parent: &SessionSummary,
    name: &str,
    min_free_bytes: u64,
) -> Result<(NativeDelegationWorktree, DirectoryGuard), Failure> {
    let cwd = parent.working_directory.clone();
    let config =
        bcode_config::load_config_from_paths(&bcode_config::default_config_paths_from(&cwd))
            .map_err(|_| {
                Failure::new(
                    WORKTREE_FAILED,
                    "the repository's worktree configuration could not be loaded",
                )
            })?;
    let request = bcode_worktree_models::WorktreeCreateRequest {
        name: name.to_owned(),
        cwd: Some(cwd.clone()),
        path: None,
        branch: None,
        new_branch: None,
        base_ref: child_worktree_base(config.worktree.base_ref),
        revision: None,
        detach: false,
        force: false,
        attach_session_id: None,
        new_session: false,
        no_setup: false,
        unique_name: true,
    };
    let _permit = Arc::clone(&state.worktree_creation_gate)
        .acquire_owned()
        .await
        .map_err(|_| Failure::new(WORKTREE_FAILED, "worktree creation is unavailable"))?;
    let guard = state.worktree_locks.repository(cwd.clone()).await;
    let disk = state.disk_space.clone();
    // Checked under the creation gate, so each creation sees the space earlier ones used.
    let created = tokio::task::spawn_blocking(move || {
        if let Ok(root) = bcode_worktree::configured_root(&config, &cwd) {
            check_worktree_space(&disk, &root, min_free_bytes).map_err(Creation::Refused)?;
        }
        bcode_worktree::create_worktree(&config, &request, &cwd).map_err(Creation::Failed)
    })
    .await;
    match created {
        Ok(Err(Creation::Refused(refused))) => Err(refused),
        Ok(Ok(response)) => {
            for warning in &response.warnings {
                tracing::warn!(parent = %parent.id, worktree = %response.path.display(), "{warning}");
            }
            if response.setup_failed {
                return Err(Failure::new(
                    WORKTREE_FAILED,
                    format!(
                        "the worktree at {} was created, but its setup failed: {}",
                        response.path.display(),
                        response.warnings.join(" ")
                    ),
                ));
            }
            let worktree = NativeDelegationWorktree {
                path: response
                    .path
                    .canonicalize()
                    .unwrap_or_else(|_| response.path.clone()),
                branch: response.branch,
                base_commit: response.provenance.map(|provenance| provenance.base_commit),
                created: true,
            };
            Ok((worktree, guard))
        }
        Ok(Err(Creation::Failed(error))) => {
            tracing::warn!(parent = %parent.id, %error, "delegated child worktree was not created");
            Err(worktree_failure(&error))
        }
        Err(_) => Err(Failure::new(
            WORKTREE_FAILED,
            "the worktree creation task failed",
        )),
    }
}

/// The worktree a delegation asks for: created for a new child, or the existing child's
/// directory for an identical retry. Points `input` at it. The guard of a created worktree is to
/// be held until the child has moved in.
async fn prepare_child_worktree(
    state: &ServerState,
    parent: &SessionSummary,
    input: &mut NativeDelegateRequest,
    existing: bool,
) -> Result<(Option<NativeDelegationWorktree>, Option<DirectoryGuard>), Failure> {
    let Some(creation) = input.create_worktree.take() else {
        return Ok((None, None));
    };
    let (worktree, guard) = if existing {
        let child = state
            .sessions
            .session_summary_non_owning(input.child_id)
            .await
            .map_err(|error| session_failure(&error))?;
        let worktree = NativeDelegationWorktree {
            path: child.working_directory,
            branch: None,
            base_commit: None,
            created: false,
        };
        (worktree, None)
    } else {
        let (worktree, guard) = create_child_worktree(
            state,
            parent,
            &creation.name,
            input.limits.min_free_disk_bytes,
        )
        .await?;
        (worktree, Some(guard))
    };
    input.working_directory = Some(worktree.path.clone());
    input.worktree = true;
    Ok((Some(worktree), guard))
}

/// A spawn failure with its inner stage and code, naming a worktree created for the child.
fn spawn_failure(
    failure: &bcode_session_models::SessionSpawnFailure,
    worktree: Option<&NativeDelegationWorktree>,
) -> Failure {
    let kept = worktree
        .filter(|worktree| worktree.created)
        .map_or_default(|worktree| {
            format!(
                "; the worktree created for it at {} was kept",
                worktree.path.display()
            )
        });
    Failure::new(
        if failure.code == crate::session_spawning::ACCOUNT_BUSY {
            ACCOUNT_BUSY
        } else {
            "native_delegation_spawn_failed"
        },
        format!(
            "{} (stage {:?}, code {}){kept}",
            failure.message, failure.stage, failure.code
        ),
    )
}

async fn delegate(
    state: &Arc<ServerState>,
    caller: Caller<'_>,
    input: NativeDelegateRequest,
) -> Result<NativeAdmissionResponse, Failure> {
    let turn = delegating_turn(state, caller).await;
    let start = ChildStart {
        parent: caller.session_id,
        plugin_id: caller.plugin_id,
        invocation_id: caller.invocation_id,
        parent_bypasses: parent_bypasses(state, caller, turn.as_ref().map(|(_, mode)| *mode)),
        delegating_turn_id: turn.map(|(turn_id, _)| turn_id),
        cancel_state: caller.cancel_state,
    };
    start_child(state, &start, input).await
}

/// Who starts a delegated child: a `harness.delegate` invocation, or the queue dispatcher on
/// behalf of the invocation that enqueued the task.
pub struct ChildStart<'a> {
    /// The parent session.
    pub parent: SessionId,
    /// Plugin recorded as the child's delegating plugin.
    pub plugin_id: &'a str,
    /// Delegating invocation recorded in the child's intent.
    pub invocation_id: &'a str,
    /// Parent turn recorded as the delegating turn.
    pub delegating_turn_id: Option<String>,
    /// Whether the parent may pass bypass to an `inherit` child right now.
    pub parent_bypasses: bool,
    /// Stops retrying the spawn once cancelled.
    pub cancel_state: &'a TurnCancelState,
}

/// Start a delegated child: limits, credentials, worktree creation and spawn, shared by
/// `harness.delegate` and the queue dispatcher so both admit children identically.
///
/// # Errors
/// Returns a typed failure for invalid requests, exhausted limits, unavailable credentials,
/// worktree or spawn failures, and conflicting reuse of a child identity.
pub async fn start_child(
    state: &Arc<ServerState>,
    start: &ChildStart<'_>,
    mut input: NativeDelegateRequest,
) -> Result<NativeAdmissionResponse, Failure> {
    input
        .validate()
        .map_err(|message| Failure::new("native_delegation_invalid_request", message))?;
    if input.child_id == start.parent {
        return Err(Failure::new(
            "native_delegation_invalid_request",
            "a session cannot delegate to itself",
        ));
    }
    let parent = state
        .sessions
        .session_summary(start.parent)
        .await
        .map_err(|error| session_failure(&error))?;
    // An identical retry of a recorded delegation reconciles instead of re-checking limits.
    let existing = delegation_intent(state, input.child_id)
        .await
        .ok()
        .flatten();
    let _reservation = if existing.is_none() {
        Some(enforce_limits(state, &parent, input.child_id, input.limits).await?)
    } else {
        None
    };
    let intent = SessionDelegationIntent {
        version: SESSION_DELEGATION_INTENT_VERSION,
        producer_plugin_id: start.plugin_id.to_owned(),
        invocation_id: start.invocation_id.to_owned(),
        delegating_turn_id: start.delegating_turn_id.clone(),
        permissions: input.permissions,
        cancel_with_turn: input.cancel_with_turn,
        notify_parent: input.notify_parent,
    };
    if let Some((recorded_parent, recorded)) = &existing
        && (*recorded_parent != start.parent || recorded != &intent)
    {
        return Err(Failure::new(
            "native_delegation_conflict",
            "the child identity is already used by a different delegation",
        ));
    }
    let mode = child_permission_mode(input.permissions, start.parent_bypasses);
    let agent = match &input.agent {
        Some(agent) => Some(crate::resolve_agent_id(state, agent).await.ok_or_else(|| {
            Failure::new(
                "native_delegation_unknown_agent",
                format!("unknown agent profile {agent:?}"),
            )
        })?),
        None => None,
    };
    let explicit_model = input.model.is_some();
    let selection = crate::session_model_selection(state, start.parent).await;
    // Resolve the child's credentials before creating anything on disk.
    let runtime = Box::pin(child_runtime(state, start.parent, &selection)).await?;
    // Another model may not use the account; the spawn checks that selection itself.
    if !explicit_model {
        Box::pin(preflight_account(state, runtime.as_ref())).await?;
    }
    let (worktree, moving_in) =
        prepare_child_worktree(state, &parent, &mut input, existing.is_some()).await?;
    let mut request = spawn_request(start, input, &parent, intent.clone(), mode, agent);
    request.admission.execution.reasoning = child_reasoning(&selection, explicit_model);
    let spawned = Box::pin(spawn_reconciling(
        state,
        start.cancel_state,
        runtime,
        request,
    ))
    .await;
    // The child is in its worktree now, or failed to start.
    drop(moving_in);
    if let Some(failure) = spawned.failure {
        return Err(spawn_failure(&failure, worktree.as_ref()));
    }
    let session = spawned.session.ok_or_else(|| {
        Failure::new(
            "native_delegation_spawn_failed",
            "the child could not be verified",
        )
    })?;
    apply_child_mode(state, start.parent, session.id, intent.permissions, mode).await;
    if intent.cancel_with_turn
        && let Some(turn_id) = &intent.delegating_turn_id
    {
        register_turn_dependent(state, start.parent, turn_id, session.id);
    }
    let reused =
        existing.is_some() || matches!(spawned.admission, Some(TurnAdmission::Existing(_)));
    Ok(NativeAdmissionResponse {
        child: summarize(state, &session).await,
        reused,
        worktree,
    })
}

async fn continue_child(
    state: &Arc<ServerState>,
    caller: Caller<'_>,
    input: NativeContinueRequest,
) -> Result<NativeAdmissionResponse, Failure> {
    input
        .validate()
        .map_err(|message| Failure::new("native_delegation_invalid_request", message))?;
    let (summary, intent) =
        require_delegated_child(state, caller.session_id, input.session_id).await?;
    if input.steer
        && let Some(delivery) =
            crate::delegated_prompts::steer_child(state, summary.id, &input).await?
    {
        return Ok(NativeAdmissionResponse {
            child: summarize(state, &summary).await,
            reused: delivery == crate::session_notifications::Delivery::AlreadyDelivered,
            worktree: None,
        });
    }
    let selection = crate::session_model_selection(state, caller.session_id).await;
    let runtime = Box::pin(child_runtime(state, caller.session_id, &selection)).await?;
    let turn = delegating_turn(state, caller).await;
    let mode = child_permission_mode(
        intent.permissions,
        parent_bypasses(state, caller, turn.as_ref().map(|(_, mode)| *mode)),
    );
    apply_child_mode(
        state,
        caller.session_id,
        summary.id,
        intent.permissions,
        mode,
    )
    .await;
    if intent.cancel_with_turn
        && let Some((turn_id, _)) = &turn
    {
        register_turn_dependent(state, caller.session_id, turn_id, summary.id);
    }
    let admission = TurnAdmissionMetadata {
        origin: Some(TurnOrigin {
            producer: TURN_PRODUCER.into(),
            correlation_id: Some(caller.invocation_id.to_owned()),
            display_label: None,
        }),
        priority: TurnPriority::Interactive,
        idempotency_key: Some(input.idempotency_key.clone()),
        execution: execution_options(caller.session_id, mode, None, None),
        ..TurnAdmissionMetadata::default()
    };
    let mut ownership = None;
    let admitted = Box::pin(crate::session_operations::submit_turn_with_runtime_context(
        state,
        summary.id,
        ClientId::new(),
        input.prompt,
        admission,
        &mut ownership,
        runtime,
    ))
    .await;
    drop(ownership);
    let admission = admitted.map_err(|error| match error {
        crate::session_operations::SubmitTurnError::Admission(_) => Failure::new(
            "native_delegation_admission_failed",
            "the next turn was not admitted",
        ),
        crate::session_operations::SubmitTurnError::Dispatch(_) => Failure::new(
            "native_delegation_outcome_unknown",
            "the next turn was admitted but dispatch failed; check the child before retrying",
        ),
    })?;
    if let TurnAdmission::Rejected(reason) = &admission {
        return Err(Failure::new(
            "native_delegation_admission_rejected",
            format!("the next turn was rejected: {reason:?}"),
        ));
    }
    Ok(NativeAdmissionResponse {
        child: summarize(state, &summary).await,
        reused: matches!(admission, TurnAdmission::Existing(_)),
        worktree: None,
    })
}

async fn result(
    state: &ServerState,
    caller: Caller<'_>,
    input: NativeResultRequest,
) -> Result<NativeSummariesResponse, Failure> {
    bcode_session_models::delegation::validate_batch(&input.session_ids)
        .map_err(|message| Failure::new("native_delegation_invalid_request", message))?;
    let mut targets = resolve_targets(state, caller.session_id, &input.session_ids).await?;
    let (summaries, observations) = observe_targets(state, caller.session_id, &mut targets).await;
    record_observations(state, caller.session_id, observations).await;
    Ok(NativeSummariesResponse {
        children: summaries,
        timed_out: false,
        lanes: None,
        user_waiting: false,
    })
}

/// One session a result or wait names: a delegated child of the caller, or a task of the
/// caller's own work queue that has not started its child yet (the task ID is that child's ID).
#[derive(Debug)]
enum Target {
    /// A delegated child and the plugin that delegated it.
    Child(Box<SessionSummary>, String),
    Task(SessionId),
}

/// A child outcome a summary reports, keyed as its notification is: the child, the delegating
/// plugin, the child's turn and the outcome.
struct Observation {
    child: SessionId,
    producer: String,
    turn_id: String,
    outcome: ChildOutcome,
}

/// The caller is about to see these outcomes in a wait or result answer, so their
/// notifications are not delivered as well.
async fn record_observations(
    state: &ServerState,
    parent: SessionId,
    observations: Vec<Observation>,
) {
    for observation in observations {
        crate::child_outcome_notifications::observed(
            state,
            parent,
            observation.child,
            &observation.producer,
            &observation.turn_id,
            observation.outcome,
        )
        .await;
    }
}

/// Resolve each named session against the caller's delegated children, then against the
/// caller's own work queue. Another session's queue is never consulted, so a task queued by
/// another session stays unknown.
async fn resolve_targets(
    state: &ServerState,
    caller: SessionId,
    session_ids: &[SessionId],
) -> Result<Vec<Target>, Failure> {
    let mut targets = Vec::with_capacity(session_ids.len());
    let mut queue = None;
    for session_id in session_ids {
        match require_delegated_child(state, caller, *session_id).await {
            Ok((summary, intent)) => {
                targets.push(Target::Child(Box::new(summary), intent.producer_plugin_id));
            }
            Err(failure) if failure.code == NOT_FOUND => {
                if queue.is_none() {
                    queue = Some(crate::delegation_queue::load(state, caller).await?);
                }
                let queued = queue
                    .as_ref()
                    .and_then(Option::as_ref)
                    .is_some_and(|queue| {
                        queue.tasks.iter().any(|task| {
                            task.task_id == *session_id
                                && task.state != DelegationTaskState::Started
                        })
                    });
                if !queued {
                    return Err(failure);
                }
                targets.push(Target::Task(*session_id));
            }
            Err(failure) => return Err(failure),
        }
    }
    Ok(targets)
}

/// The summary of a task that has not started its child.
fn task_summary(task: &DelegationQueueTask) -> NativeChildSummary {
    let status = match task.state {
        DelegationTaskState::Queued => NativeChildStatus::Queued,
        DelegationTaskState::Blocked => NativeChildStatus::Blocked,
        DelegationTaskState::Cancelled => NativeChildStatus::Cancelled,
        DelegationTaskState::Started => NativeChildStatus::Unknown,
    };
    NativeChildSummary {
        session_id: task.task_id,
        title: task.title.as_deref().map(|title| bounded(title, 256).0),
        status,
        latest_result: None,
        latest_result_truncated: false,
        failure: (task.state == DelegationTaskState::Blocked)
            .then(|| task.reason.clone())
            .flatten(),
        pending: Vec::new(),
        issue: None,
        working_directory: None,
    }
}

/// The summary of a target whose state cannot be read.
fn unknown_summary(session_id: SessionId, issue: &str) -> NativeChildSummary {
    NativeChildSummary {
        session_id,
        title: None,
        status: NativeChildStatus::Unknown,
        latest_result: None,
        latest_result_truncated: false,
        failure: None,
        pending: Vec::new(),
        issue: Some(issue.to_owned()),
        working_directory: None,
    }
}

/// Summarize every target in order, with the child outcomes the summaries report. A task whose
/// child started becomes a child target.
async fn observe_targets(
    state: &ServerState,
    caller: SessionId,
    targets: &mut [Target],
) -> (Vec<NativeChildSummary>, Vec<Observation>) {
    let queue = if targets
        .iter()
        .any(|target| matches!(target, Target::Task(_)))
    {
        Some(crate::delegation_queue::load(state, caller).await)
    } else {
        None
    };
    let mut summaries = Vec::with_capacity(targets.len());
    let mut observations = Vec::new();
    for target in targets.iter_mut() {
        if let Target::Task(task_id) = *target {
            let Some(Ok(queue)) = &queue else {
                summaries.push(unknown_summary(task_id, "the work queue could not be read"));
                continue;
            };
            let task = queue
                .as_ref()
                .and_then(|queue| queue.tasks.iter().find(|task| task.task_id == task_id));
            if let Some(task) = task.filter(|task| task.state != DelegationTaskState::Started) {
                summaries.push(task_summary(task));
                continue;
            }
            // Started (or no longer retained): follow the child it started.
            let Ok((summary, intent)) = require_delegated_child(state, caller, task_id).await
            else {
                summaries.push(unknown_summary(
                    task_id,
                    "the task started but its child could not be read",
                ));
                continue;
            };
            *target = Target::Child(Box::new(summary), intent.producer_plugin_id);
        }
        if let Target::Child(child, producer) = target {
            let (summary, outcome) = summarize_with_outcome(state, child).await;
            observations.extend(outcome.into_iter().map(|(turn_id, outcome)| Observation {
                child: child.id,
                producer: producer.clone(),
                turn_id,
                outcome,
            }));
            summaries.push(summary);
        }
    }
    (summaries, observations)
}

fn wait_satisfied(until: NativeWaitUntil, summaries: &[NativeChildSummary]) -> bool {
    match until {
        NativeWaitUntil::Any => summaries
            .iter()
            .any(|summary| summary.status.is_terminal_for_wait()),
        NativeWaitUntil::All => summaries
            .iter()
            .all(|summary| summary.status.is_terminal_for_wait()),
    }
}

async fn wait(
    state: &ServerState,
    caller: Caller<'_>,
    input: NativeWaitRequest,
) -> Result<NativeSummariesResponse, Failure> {
    input
        .validate()
        .map_err(|message| Failure::new("native_delegation_invalid_request", message))?;
    let mut targets = resolve_targets(state, caller.session_id, &input.session_ids).await?;
    let deadline = Instant::now() + Duration::from_millis(input.timeout_ms);
    let mut changes = state.activity_changes.subscribe();
    loop {
        let (summaries, observations) =
            observe_targets(state, caller.session_id, &mut targets).await;
        let satisfied = wait_satisfied(input.until, &summaries);
        // A wait must not keep a message from the user or the coordinator from the turn.
        let user_waiting =
            !satisfied && crate::open_work::directions_waiting(state, caller.session_id).await;
        if satisfied || user_waiting || Instant::now() >= deadline {
            record_observations(state, caller.session_id, observations).await;
            let lanes =
                crate::outcome_ledger::lane_facts(state, caller.session_id, caller.session_id)
                    .await;
            return Ok(NativeSummariesResponse {
                children: summaries,
                timed_out: !satisfied && !user_waiting,
                lanes,
                user_waiting,
            });
        }
        // Queue changes are not activity changes; a waited task is rechecked sooner.
        let poll = if targets
            .iter()
            .any(|target| matches!(target, Target::Task(_)))
        {
            WAIT_TASK_POLL
        } else {
            WAIT_POLL
        };
        let pause = deadline.saturating_duration_since(Instant::now()).min(poll);
        tokio::select! {
            () = caller.cancel_state.cancelled() => {
                return Err(Failure::new("native_delegation_cancelled", "the wait was cancelled"));
            }
            // Any activity change re-evaluates; lagging or closing still falls back to polling.
            _ = changes.recv() => {}
            () = tokio::time::sleep(pause) => {}
        }
    }
}

/// Interrupt `child`'s active turn and clear its queue. A turn that a daemon restart left behind
/// is ended too.
///
/// Returns whether a turn or a waiting message was cancelled. The type is erased because
/// cancelling a turn interrupts its own children in turn.
///
/// # Errors
/// Returns why nothing could be stopped, when that is not because there was nothing.
pub fn interrupt_child(
    state: &ServerState,
    child: SessionId,
) -> Pin<Box<dyn Future<Output = Result<bool, crate::ServerError>> + Send + '_>> {
    Box::pin(async move {
        let stopped = crate::cancel_running_turn(state, child, true, None).await?;
        if stopped.turn {
            return Ok(true);
        }
        let Some(shared) = state.shared() else {
            return Ok(stopped.any());
        };
        match crate::session_operations::cancel_turn_left_by_restart(&shared, child).await {
            Err(error) if stopped.any() => {
                tracing::warn!(%child, %error, "a turn left by a restart could not be interrupted");
                Ok(true)
            }
            left => Ok(left? || stopped.any()),
        }
    })
}

async fn interrupt(
    state: &ServerState,
    caller: Caller<'_>,
    input: NativeInterruptRequest,
) -> Result<NativeControlResponse, Failure> {
    let (summary, _) = require_delegated_child(state, caller.session_id, input.session_id).await?;
    match interrupt_child(state, summary.id).await {
        Ok(true) => {}
        Ok(false) => {
            return Err(Failure::new(
                "native_delegation_not_running",
                "nothing could be stopped; check harness.result",
            ));
        }
        Err(error) => {
            tracing::warn!(child = %summary.id, %error, "a delegated child could not be interrupted");
            return Err(Failure::new(
                "native_delegation_interrupt_failed",
                "the child could not be interrupted and may still run; check harness.result",
            ));
        }
    }
    Ok(NativeControlResponse {
        child: summarize(state, &summary).await,
    })
}

async fn context(
    state: &ServerState,
    caller: Caller<'_>,
    input: NativeContextRequest,
) -> Result<NativeContextResponse, Failure> {
    input
        .validate()
        .map_err(|message| Failure::new("native_delegation_invalid_request", message))?;
    let summary = state
        .sessions
        .session_summary(caller.session_id)
        .await
        .map_err(|error| session_failure(&error))?;
    let depth = depth_within(state, &summary, MAX_CONTEXT_DEPTH_WALK)
        .await?
        .unwrap_or(MAX_CONTEXT_DEPTH_WALK);
    let selection = crate::session_model_selection(state, caller.session_id).await;
    let current_agent = crate::session_agent_selection(state, caller.session_id).await;
    let agents = crate::list_profiles(state, None)
        .await
        .into_iter()
        .map(|agent| NativeDelegationAgent {
            default: agent.id == current_agent,
            id: agent.id,
        })
        .collect();
    let limit = input
        .children_limit
        .unwrap_or(bcode_session_models::delegation::DEFAULT_CONTEXT_CHILDREN);
    let page = state
        .sessions
        .query_child_sessions(bcode_session_models::SessionChildQuery {
            parent_id: caller.session_id,
            after: input.children_after,
            limit: usize::try_from(limit).unwrap_or(usize::MAX),
        })
        .await
        .map_err(|error| session_failure(&error))?;
    let mut children = Vec::with_capacity(page.children.len());
    for child in &page.children {
        let mut summary = summarize(state, child).await;
        summary.working_directory = Some(child.working_directory.clone());
        if input.compact {
            summary.latest_result_truncated |= summary.latest_result.take().is_some();
        }
        children.push(summary);
    }
    let remaining_depth = input
        .limits
        .max_depth
        .map(|max_depth| max_depth.saturating_sub(depth));
    let active_children = active_children(
        state,
        caller.session_id,
        caller.session_id,
        input.limits.max_active_children,
    )
    .await?;
    let can_delegate = match input.delegate_tool.as_deref() {
        Some(tool) => Some(
            remaining_depth != Some(0)
                && agent_offers_tool(state, caller, &current_agent, tool).await,
        ),
        None => None,
    };
    let disk = disk_context(state, &summary.working_directory, input.limits).await;
    Ok(NativeContextResponse {
        disk,
        session_id: summary.id,
        parent_id: summary.parent_id,
        depth,
        working_directory: summary.working_directory,
        model: selection.model_id,
        agents,
        children,
        children_truncated: page.next_after.is_some(),
        children_after: page.next_after,
        limits: input.limits,
        can_delegate,
        remaining_depth,
        active_children,
        active_children_headroom: input
            .limits
            .max_active_children
            .saturating_sub(active_children),
    })
}

/// Free space on the workspace's filesystem and, when different, on the filesystem that
/// receives new child worktrees. Two volume queries plus a configuration load and repository
/// discovery, off the async runtime; `None` only when the blocking task fails.
async fn disk_context(
    state: &ServerState,
    workspace: &std::path::Path,
    limits: NativeDelegationLimits,
) -> Option<bcode_session_models::delegation::NativeDiskSpace> {
    let disk = state.disk_space.clone();
    let workspace = workspace.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let floor = limits.min_free_disk_bytes;
        let here = disk.read(&workspace).ok();
        let root = bcode_config::load_config_from_paths(&bcode_config::default_config_paths_from(
            &workspace,
        ))
        .ok()
        .and_then(|config| bcode_worktree::configured_root(&config, &workspace).ok());
        let elsewhere = root.and_then(|root| {
            let reading = disk.read(&root).ok();
            match (reading, here) {
                (Some(reading), Some(here)) if reading.volume == here.volume => None,
                (reading, _) => Some((root, reading)),
            }
        });
        let target = elsewhere
            .as_ref()
            .map_or(here, |(_, reading)| *reading)
            .map(|reading| reading.available_bytes);
        bcode_session_models::delegation::NativeDiskSpace {
            workspace_available_bytes: here.map(|reading| reading.available_bytes),
            worktree_available_bytes: elsewhere
                .as_ref()
                .and_then(|(_, reading)| reading.map(|reading| reading.available_bytes)),
            worktree_root: elsewhere.map(|(root, _)| root),
            min_free_bytes: floor,
            worktree_creation_refused: floor > 0 && target.is_some_and(|free| free < floor),
        }
    })
    .await
    .ok()
}

/// Whether the calling turn's agent is offered `tool`, under the turn's own tool policy.
async fn agent_offers_tool(
    state: &ServerState,
    caller: Caller<'_>,
    session_agent: &str,
    tool: &str,
) -> bool {
    let execution = delegating_execution(state, caller).await;
    let agent = execution
        .as_ref()
        .and_then(|execution| execution.agent_profile.clone())
        .unwrap_or_else(|| session_agent.to_owned());
    let definition = crate::ServiceToolDefinition {
        name: tool.to_owned(),
        description: String::new(),
        input_schema: serde_json::json!({"type": "object"}),
    };
    let enabled = Box::pin(crate::agent_context_with_tools(
        state,
        caller.session_id,
        &agent,
        vec![definition],
    ))
    .await
    .and_then(|context| context.enabled_tools)
    .unwrap_or_else(|| vec![tool.to_owned()]);
    let offered = match &execution {
        Some(execution) => crate::offered_tool_names(execution, enabled),
        None => enabled,
    };
    offered.iter().any(|offered| offered == tool)
}

fn bounded(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_owned(), false);
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_owned(), true)
}

/// The child's latest model turn as recorded in a bounded history tail.
#[derive(Debug, Default, PartialEq, Eq)]
struct LatestTurn {
    /// Assistant text of the latest turn, in segment order.
    text: Option<String>,
    /// How the latest turn finished, when it has.
    outcome: Option<ModelTurnOutcome>,
    /// The latest turn's recorded failure message, when it did not complete.
    failure: Option<String>,
    /// Whether work was admitted after the latest finished turn.
    pending_work: bool,
    /// The latest finished turn's identity.
    finished_turn: Option<String>,
    /// Queued skills and compactions whose end was seen; their acceptance is older.
    ended_work: BTreeSet<bcode_session_models::SubmissionId>,
}

impl LatestTurn {
    /// Fold events in newest-first order; returns `true` once the latest turn is complete.
    fn observe(
        &mut self,
        turn: &mut Option<String>,
        segments: &mut Vec<(u32, String)>,
        kind: SessionEventKind,
    ) -> bool {
        match kind {
            SessionEventKind::ModelTurnFinished {
                turn_id,
                outcome,
                message,
            } if turn.is_none() => {
                self.finished_turn = Some(turn_id.clone());
                *turn = Some(turn_id);
                if outcome != ModelTurnOutcome::Completed {
                    self.failure = message.filter(|message| !message.trim().is_empty());
                }
                self.outcome = Some(outcome);
            }
            SessionEventKind::PositionedAssistantResponseSegment {
                turn_id,
                segment_order,
                text,
                ..
            } if turn.as_deref().is_none_or(|current| current == turn_id) => {
                turn.get_or_insert(turn_id);
                segments.push((segment_order, text));
            }
            SessionEventKind::AssistantMessage { text }
                if segments.is_empty() && !text.trim().is_empty() =>
            {
                segments.push((0, text));
            }
            SessionEventKind::ModelTurnStarted { turn_id } => {
                if turn.as_deref().is_none_or(|current| current == turn_id) {
                    return true;
                }
            }
            SessionEventKind::WorkSubmissionChanged {
                submission_id,
                change,
            } => {
                use bcode_session_models::WorkSubmissionChange as Change;
                match *change {
                    Change::Finished { .. }
                    | Change::Cancelled
                    | Change::PendingCancelled { .. } => {
                        self.ended_work.insert(submission_id);
                    }
                    // Unlike a message, work can end without a turn, so only what has not
                    // ended is pending, wherever the latest turn lies.
                    _ if !self.ended_work.contains(&submission_id) => self.pending_work = true,
                    _ => {}
                }
            }
            SessionEventKind::SubmissionAccepted { .. } | SessionEventKind::UserMessage { .. }
                if turn.is_none() && segments.is_empty() =>
            {
                self.pending_work = true;
            }
            _ => {}
        }
        false
    }
}

/// Read the child's latest turn from at most [`MAX_HISTORY_PAGES`] backward pages.
async fn latest_turn(
    state: &ServerState,
    session_id: SessionId,
) -> Result<LatestTurn, bcode_session::SessionError> {
    let mut latest = LatestTurn::default();
    let mut turn = None;
    let mut segments = Vec::new();
    let mut cursor = None;
    'pages: for _ in 0..MAX_HISTORY_PAGES {
        let page = state
            .sessions
            .session_history_page(
                session_id,
                SessionHistoryQuery {
                    cursor,
                    limit: HISTORY_PAGE,
                    direction: SessionHistoryDirection::Backward,
                },
            )
            .await?;
        // Pages may be returned in either chronological order; scan newest first.
        let mut events = page.events;
        events.sort_by_key(|event| std::cmp::Reverse(event.sequence));
        for event in events {
            if latest.observe(&mut turn, &mut segments, event.kind) {
                break 'pages;
            }
        }
        if !page.has_more {
            break;
        }
        cursor = page.next_cursor;
    }
    if !segments.is_empty() {
        segments.sort_by_key(|(order, _)| *order);
        let text = segments
            .into_iter()
            .map(|(_, text)| text)
            .collect::<Vec<_>>()
            .join("\n\n");
        latest.text = (!text.trim().is_empty()).then_some(text);
    }
    Ok(latest)
}

/// Reuse the result preview's history tail rather than reading the child twice.
const fn recorded_status(latest: &LatestTurn) -> Option<SessionActivityState> {
    if latest.pending_work {
        return None;
    }
    match latest.outcome {
        Some(ModelTurnOutcome::Completed) => Some(SessionActivityState::Settled),
        Some(ModelTurnOutcome::Cancelled) => Some(SessionActivityState::Interrupted),
        Some(_) => Some(SessionActivityState::Failed),
        None => None,
    }
}

/// Refine a failed status with the latest recorded outcome.
///
/// `ProviderUnavailable` is recorded only while a turn prepares its model request (execution
/// context, account, credentials or provider resolution), before any model output or tool
/// call, so the failure may be transient and continuing the same child is safe.
const fn refine_failure(status: NativeChildStatus, latest: &LatestTurn) -> NativeChildStatus {
    match (status, latest.outcome, latest.pending_work) {
        (NativeChildStatus::Failed, Some(ModelTurnOutcome::ProviderUnavailable), false) => {
            NativeChildStatus::FailedTransient
        }
        _ => status,
    }
}

/// A secret-safe explanation of why the latest turn failed.
///
/// Recorded turn messages are normalized public diagnostics; without one, the outcome label is
/// reported so a failed child always carries a reason.
fn failure_reason(status: NativeChildStatus, latest: &LatestTurn) -> Option<String> {
    if latest.pending_work {
        return None;
    }
    if let Some(message) = latest.failure.as_deref() {
        return Some(bounded_single_line(message, MAX_DELEGATION_FAILURE_BYTES));
    }
    if !matches!(
        status,
        NativeChildStatus::Failed | NativeChildStatus::FailedTransient
    ) {
        return None;
    }
    Some(match latest.outcome {
        Some(ModelTurnOutcome::Error) => "the latest turn ended with an error".to_owned(),
        Some(ModelTurnOutcome::IdleTimeout) => {
            "the latest turn timed out waiting for model output".to_owned()
        }
        Some(ModelTurnOutcome::ToolRoundLimitReached) => {
            "the latest turn reached its tool round limit".to_owned()
        }
        Some(ModelTurnOutcome::ProviderUnavailable) => {
            "the model provider, account or credentials were unavailable".to_owned()
        }
        Some(ModelTurnOutcome::Completed | ModelTurnOutcome::Cancelled) | None => {
            "the child reports a failed turn, but no outcome was found in its recent history"
                .to_owned()
        }
    })
}

/// Largest permission arguments parsed for a preview, in bytes.
const MAX_PREVIEW_SOURCE_BYTES: usize = 256 * 1024;
/// Most JSON nodes visited while extracting a question preview.
const MAX_PREVIEW_NODES: usize = 256;
/// Argument fields that, when present as text, best say what a permission request does.
const PREVIEW_FIELDS: [&str; 7] = [
    "command",
    "cmd",
    "path",
    "file_path",
    "url",
    "query",
    "pattern",
];
/// Question payload fields whose text is the question being asked.
const QUESTION_FIELDS: [&str; 4] = ["question", "prompt", "message", "header"];
/// Field-name fragments whose values are withheld from argument previews.
const SECRET_FIELD_MARKERS: [&str; 10] = [
    "secret",
    "password",
    "passwd",
    "token",
    "api_key",
    "apikey",
    "authorization",
    "credential",
    "cookie",
    "private_key",
];

fn secret_named(field: &str) -> bool {
    let field = field.to_ascii_lowercase().replace('-', "_");
    SECRET_FIELD_MARKERS
        .iter()
        .any(|marker| field.contains(marker))
}

/// `value` with every secret-named object field's value replaced.
fn withhold_secrets(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (field, value) in map.iter_mut() {
                if secret_named(field) {
                    *value = serde_json::Value::String("[withheld]".to_owned());
                } else {
                    withhold_secrets(value);
                }
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(withhold_secrets),
        _ => {}
    }
}

/// A bounded, single-line preview of what a permission request's arguments do.
///
/// Prefers a descriptive text field (`command: …`), otherwise the compact arguments, with
/// secret-named fields withheld. Arguments are untrusted child output, as the user sees them.
fn arguments_preview(arguments_json: &str) -> Option<String> {
    if arguments_json.len() > MAX_PREVIEW_SOURCE_BYTES {
        return Some("[arguments too large to preview]".to_owned());
    }
    let mut value = serde_json::from_str::<serde_json::Value>(arguments_json).ok()?;
    withhold_secrets(&mut value);
    let text = match &value {
        serde_json::Value::Object(map) if map.is_empty() => return None,
        serde_json::Value::Object(map) => PREVIEW_FIELDS
            .iter()
            .find_map(|field| {
                map.get(*field)
                    .and_then(serde_json::Value::as_str)
                    .map(|text| format!("{field}: {text}"))
            })
            .unwrap_or_else(|| value.to_string()),
        serde_json::Value::Null => return None,
        other => other.to_string(),
    };
    Some(bounded_single_line(
        &text,
        MAX_DELEGATION_INTERACTION_PREVIEW_BYTES,
    ))
}

/// A bounded preview of the question text in an opaque question exchange payload.
///
/// Collects text fields named like a question in a bounded walk; producers own the payload
/// schema, so an unrecognized payload yields no preview rather than raw content.
fn question_preview(payload: &serde_json::Value) -> Option<String> {
    let mut texts = Vec::new();
    let mut stack = vec![payload];
    let mut visited = 0_usize;
    while let Some(value) = stack.pop() {
        visited += 1;
        if visited > MAX_PREVIEW_NODES {
            break;
        }
        match value {
            serde_json::Value::Object(map) => {
                for field in QUESTION_FIELDS {
                    if let Some(text) = map.get(field).and_then(serde_json::Value::as_str)
                        && !text.trim().is_empty()
                    {
                        texts.push(text.to_owned());
                    }
                }
                stack.extend(
                    map.iter()
                        .filter(|(field, _)| !secret_named(field))
                        .map(|(_, value)| value)
                        .rev(),
                );
            }
            serde_json::Value::Array(items) => stack.extend(items.iter().rev()),
            _ => {}
        }
    }
    (!texts.is_empty())
        .then(|| bounded_single_line(&texts.join(" | "), MAX_DELEGATION_INTERACTION_PREVIEW_BYTES))
}

/// A question's request with secret-named fields withheld, when it fits its bound: what a
/// coordinator needs to answer it, such as the offered options.
fn question_json(mut payload: serde_json::Value) -> Option<String> {
    withhold_secrets(&mut payload);
    Some(payload.to_string()).filter(|json| {
        json.len() <= bcode_session_models::delegation::MAX_DELEGATION_QUESTION_BYTES
    })
}

/// A bounded, previewable pending permission.
fn permission_interaction(
    permission: bcode_session_models::PermissionSummary,
) -> NativePendingInteraction {
    NativePendingInteraction {
        arguments_preview: arguments_preview(&permission.arguments_json),
        policy_reason: permission
            .policy_reason
            .as_deref()
            .map(|reason| bounded_single_line(reason, MAX_DELEGATION_INTERACTION_PREVIEW_BYTES))
            .filter(|reason| !reason.is_empty()),
        resources: permission
            .resources
            .iter()
            .take(MAX_DELEGATION_INTERACTION_RESOURCES)
            .map(|resource| bounded_single_line(resource, MAX_DELEGATION_INTERACTION_PREVIEW_BYTES))
            .collect(),
        request_id: permission.permission_id,
        kind: NativePendingKind::Permission,
        tool_name: Some(bounded_single_line(&permission.tool_name, 128)),
        prompt: None,
        request_schema: None,
        request_json: None,
    }
}

pub async fn pending_interactions(
    state: &ServerState,
    session_id: SessionId,
) -> Vec<NativePendingInteraction> {
    let mut pending = crate::interaction_operations::list_permissions(state)
        .await
        .into_iter()
        .filter(|permission| permission.session_id == session_id)
        .take(MAX_DELEGATION_PENDING)
        .map(permission_interaction)
        .collect::<Vec<_>>();
    let remaining = MAX_DELEGATION_PENDING.saturating_sub(pending.len());
    pending.extend(
        crate::interaction_operations::list_pending_tool_exchanges(state)
            .await
            .into_iter()
            .filter(|exchange| exchange.session_id == session_id)
            .take(remaining)
            .map(|exchange| NativePendingInteraction {
                prompt: question_preview(&exchange.request.payload),
                request_schema: Some(bounded_single_line(&exchange.request.schema, 128)),
                request_json: question_json(exchange.request.payload.clone()),
                request_id: exchange.request.exchange_id,
                kind: NativePendingKind::Question,
                tool_name: Some(bounded_single_line(&exchange.request.producer_id, 128)),
                arguments_preview: None,
                policy_reason: None,
                resources: Vec::new(),
            }),
    );
    pending
}

/// Whether a daemon that is gone left the child's turn unfinished, with nothing continuing it.
pub async fn cut_off(state: &ServerState, child: SessionId) -> bool {
    crate::submission_recovery::status(state, child)
        .await
        .is_ok_and(|queue| {
            queue.blocker == Some(bcode_session_models::SubmissionQueueBlocker::InterruptedTurn)
        })
}

/// The turn of `child` that ended last, which `turn` may be, and its outcome. `None` while a turn
/// goes on or is about to.
pub async fn ended_turn(
    state: &ServerState,
    child: SessionId,
    turn: &str,
) -> Option<(String, ChildOutcome)> {
    if state.session_current_turn(child).await.is_some() {
        return None;
    }
    if cut_off(state, child).await {
        return Some((turn.to_owned(), ChildOutcome::Interrupted));
    }
    let summary = (state.sessions.session_summary_non_owning(child).await).ok()?;
    let (_, outcomes) = summarize_with_outcome(state, &summary).await;
    let mut ended = outcomes.into_iter();
    ended.find(|(_, outcome)| *outcome != ChildOutcome::WaitingOnUser)
}

/// Bounded, non-mutating summary of one delegated child.
pub async fn summarize(state: &ServerState, child: &SessionSummary) -> NativeChildSummary {
    summarize_with_outcome(state, child).await.0
}

/// [`summarize`], with the child outcome the summary reports as its notification keys it (the
/// child's turn and the outcome), when it reports one: each request that the child waits for is one.
async fn summarize_with_outcome(
    state: &ServerState,
    child: &SessionSummary,
) -> (NativeChildSummary, Vec<(String, ChildOutcome)>) {
    let mut issue = None;
    let latest = latest_turn(state, child.id).await.unwrap_or_else(|_| {
        issue = Some("history could not be read".to_owned());
        LatestTurn::default()
    });
    let activity = crate::session_operations::resolved_activity(
        state,
        child,
        // Pending or unreadable history must not turn local idle into settlement.
        Some(recorded_status(&latest).unwrap_or(SessionActivityState::Unknown)),
        &mut Vec::new(),
    )
    .await;
    let pending = pending_interactions(state, child.id).await;
    let status = if pending.is_empty() {
        refine_failure(NativeChildStatus::from_states(&activity.states), &latest)
    } else {
        NativeChildStatus::NeedsAttention
    };
    let status = if status == NativeChildStatus::Unknown && cut_off(state, child.id).await {
        issue = Some(
            "its last turn was cut off when Bcode stopped; harness.continue settles that turn and starts the next one"
                .to_owned(),
        );
        NativeChildStatus::Interrupted
    } else {
        status
    };
    let outcome = match status {
        NativeChildStatus::NeedsAttention => state
            .session_current_turn(child.id)
            .await
            .map_or_else(Vec::new, |turn| {
                let requests = pending.iter().map(|one| &one.request_id);
                let asked = |id| crate::child_outcome_notifications::asked(&turn.turn_id, id);
                requests
                    .map(|id| (asked(id), ChildOutcome::WaitingOnUser))
                    .collect()
            }),
        NativeChildStatus::Settled
        | NativeChildStatus::Failed
        | NativeChildStatus::FailedTransient
        | NativeChildStatus::Interrupted
            if !latest.pending_work =>
        {
            latest
                .finished_turn
                .clone()
                .zip(latest.outcome)
                .map(|(turn, outcome)| {
                    (
                        turn,
                        crate::child_outcome_notifications::settled_outcome(outcome),
                    )
                })
                .into_iter()
                .collect()
        }
        _ => Vec::new(),
    };
    let failure = failure_reason(status, &latest);
    let (latest_result, latest_result_truncated) = latest.text.map_or((None, false), |text| {
        let (text, truncated) = bounded(&text, MAX_DELEGATION_RESULT_PREVIEW_BYTES);
        (Some(text), truncated)
    });
    let summary = NativeChildSummary {
        session_id: child.id,
        title: child.title().map(|title| bounded(title, 256).0),
        status,
        latest_result,
        latest_result_truncated,
        failure,
        pending,
        issue,
        working_directory: None,
    };
    (summary, outcome)
}

/// Interrupt children delegated with `cancel_with_turn` by `turn_id` of `parent`.
///
/// Children recorded by this daemon are found directly. Active children not recorded (for
/// example after a daemon restart) are found through a bounded activity scan and verified
/// against their retained creation intent.
pub async fn cancel_turn_dependents(state: &ServerState, parent: SessionId, turn_id: &str) {
    let mut candidates: BTreeSet<SessionId> = state
        .delegated_turn_dependents
        .lock()
        .ok()
        .and_then(|mut dependents| dependents.remove(&(parent, turn_id.to_owned())))
        .unwrap_or_default();
    let recorded = candidates.clone();
    let mut after = None;
    for _ in 0..MAX_CANCEL_SCAN_PAGES {
        let Ok(page) = crate::session_operations::activity(
            state,
            parent,
            SessionActivityQuery {
                scope: SessionActivityScope::DirectChildren,
                after,
                limit: CHILD_PAGE,
            },
        )
        .await
        else {
            break;
        };
        for child in &page.descendants {
            // The stored round also shows a child that this daemon has not recovered yet.
            if is_active(&child.states)
                || crate::turn_rounds::kept_turn(state, child.session_id)
                    .await
                    .is_some()
            {
                candidates.insert(child.session_id);
            }
        }
        if page.next_after.is_none() {
            break;
        }
        after = page.next_after;
    }
    for child in candidates {
        let dependent = recorded.contains(&child)
            || matches!(
                delegation_intent(state, child).await,
                Ok(Some((recorded_parent, intent)))
                    if recorded_parent == parent
                        && intent.cancel_with_turn
                        && intent.delegating_turn_id.as_deref() == Some(turn_id)
            );
        if !dependent {
            continue;
        }
        match interrupt_child(state, child).await {
            Ok(true) => {
                tracing::info!(%parent, %child, turn_id, "interrupted delegated child with its turn");
            }
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(%parent, %child, turn_id, %error, "could not interrupt a delegated child with its turn");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn children_inherit_the_parents_reasoning_unless_they_choose_a_model() {
        let parent = crate::SessionModelSelection {
            reasoning_effort: Some("xhigh".to_owned()),
            ..crate::SessionModelSelection::default()
        };
        let inherited = child_reasoning(&parent, false).expect("inherited");
        assert_eq!(inherited.effort.as_deref(), Some("xhigh"));
        assert_eq!(child_reasoning(&parent, true), None);
        assert_eq!(
            child_reasoning(&crate::SessionModelSelection::default(), false),
            None
        );
    }

    #[test]
    fn inherited_bypass_requires_the_parent_to_bypass() {
        assert_eq!(
            child_permission_mode(SessionDelegationPermissions::Inherit, true),
            TurnPermissionMode::Bypass
        );
        assert_eq!(
            child_permission_mode(SessionDelegationPermissions::Inherit, false),
            TurnPermissionMode::Enforce
        );
        assert_eq!(
            child_permission_mode(SessionDelegationPermissions::AgentProfile, true),
            TurnPermissionMode::Enforce
        );
        assert_eq!(
            child_permission_mode(SessionDelegationPermissions::AlwaysAsk, true),
            TurnPermissionMode::AlwaysAsk
        );
    }

    fn fold(kinds: Vec<SessionEventKind>) -> LatestTurn {
        let mut latest = LatestTurn::default();
        let (mut turn, mut segments) = (None, Vec::new());
        for kind in kinds {
            if latest.observe(&mut turn, &mut segments, kind) {
                break;
            }
        }
        if !segments.is_empty() {
            segments.sort_by_key(|(order, _)| *order);
            latest.text = Some(
                segments
                    .into_iter()
                    .map(|(_, text)| text)
                    .collect::<Vec<_>>()
                    .join("|"),
            );
        }
        latest
    }

    fn segment(turn: &str, order: u32, text: &str) -> SessionEventKind {
        SessionEventKind::PositionedAssistantResponseSegment {
            turn_id: turn.into(),
            output_position: bcode_session_models::TurnOutputPosition::new(u64::from(order)),
            segment_id: format!("{turn}-{order}"),
            segment_order: order,
            text: text.into(),
        }
    }

    #[test]
    fn latest_turn_reads_only_the_newest_turn_and_its_outcome() {
        // Newest first: the second turn finished with two segments; the first is ignored.
        let latest = fold(vec![
            SessionEventKind::ModelTurnFinished {
                turn_id: "t2".into(),
                outcome: ModelTurnOutcome::Completed,
                message: None,
            },
            segment("t2", 1, "second"),
            segment("t2", 0, "first"),
            SessionEventKind::ModelTurnStarted {
                turn_id: "t2".into(),
            },
            segment("t1", 0, "older"),
        ]);
        assert_eq!(latest.text.as_deref(), Some("first|second"));
        assert_eq!(
            recorded_status(&latest),
            Some(SessionActivityState::Settled)
        );

        let cancelled = fold(vec![SessionEventKind::ModelTurnFinished {
            turn_id: "t".into(),
            outcome: ModelTurnOutcome::Cancelled,
            message: None,
        }]);
        assert_eq!(
            recorded_status(&cancelled),
            Some(SessionActivityState::Interrupted)
        );
    }

    #[test]
    fn newer_admission_prevents_reporting_a_previous_outcome() {
        let latest = fold(vec![
            SessionEventKind::UserMessage {
                client_id: ClientId::new(),
                text: "continue".into(),
                admission: TurnAdmissionMetadata::default(),
            },
            SessionEventKind::ModelTurnFinished {
                turn_id: "previous".into(),
                outcome: ModelTurnOutcome::Completed,
                message: None,
            },
        ]);
        assert_eq!(recorded_status(&latest), None);
        assert!(latest.pending_work);
    }

    #[test]
    fn queued_work_prevents_reporting_a_previous_outcome_until_it_ends() {
        use bcode_session_models::{SubmissionId, WorkSubmissionChange, WorkSubmissionOutcome};
        let work = |change| SessionEventKind::WorkSubmissionChanged {
            submission_id: SubmissionId("compact".into()),
            change: Box::new(change),
        };
        let accepted = || {
            work(WorkSubmissionChange::Accepted {
                submission: Box::new(bcode_session_models::PromptSubmission {
                    id: SubmissionId("compact".into()),
                    client_id: ClientId::new(),
                    text: "/compact".into(),
                    admission: TurnAdmissionMetadata::default(),
                    requested_placement: bcode_session_models::SubmissionPlacement::FollowUp,
                    target: bcode_session_models::SubmissionTarget::OwnTurn {
                        turn_id: bcode_session_models::TurnId("own".into()),
                    },
                    execution_descriptor: None,
                    redirected_from: None,
                    steering_refusal: None,
                    work: Some(Box::new(bcode_session_models::SubmissionWork::Compaction)),
                }),
            })
        };
        let previous = || SessionEventKind::ModelTurnFinished {
            turn_id: "previous".into(),
            outcome: ModelTurnOutcome::Completed,
            message: None,
        };
        let ended = || {
            work(WorkSubmissionChange::Finished {
                outcome: WorkSubmissionOutcome::Ended,
            })
        };
        let started = || work(WorkSubmissionChange::Started);
        let settled = Some(SessionActivityState::Settled);
        // Newest first.
        for (events, expected) in [
            (vec![accepted(), previous()], None),
            (vec![started(), accepted(), previous()], None),
            (vec![ended(), started(), accepted(), previous()], settled),
            (
                vec![
                    work(WorkSubmissionChange::Cancelled),
                    accepted(),
                    previous(),
                ],
                settled,
            ),
            // Accepted while the previous turn still ran.
            (vec![previous(), accepted()], None),
        ] {
            assert_eq!(recorded_status(&fold(events)), expected);
        }
    }

    #[test]
    fn previews_are_bounded_on_character_boundaries() {
        let (text, truncated) = bounded("héllo", 2);
        assert_eq!(text, "h");
        assert!(truncated);
        assert_eq!(bounded("abc", 8), ("abc".to_owned(), false));
    }

    fn summary(status: NativeChildStatus) -> NativeChildSummary {
        NativeChildSummary {
            session_id: SessionId::new(),
            title: None,
            status,
            latest_result: None,
            latest_result_truncated: false,
            failure: None,
            pending: Vec::new(),
            issue: None,
            working_directory: None,
        }
    }

    #[test]
    fn latest_turn_keeps_the_failure_of_a_turn_that_did_not_complete() {
        let mut latest = LatestTurn::default();
        let mut turn = None;
        let mut segments = Vec::new();
        // Newest first: the failed finish, then its start.
        assert!(!latest.observe(
            &mut turn,
            &mut segments,
            SessionEventKind::ModelTurnFinished {
                turn_id: "t1".into(),
                outcome: ModelTurnOutcome::ProviderUnavailable,
                message: Some("session account selection changed or unavailable".into()),
            },
        ));
        assert!(latest.observe(
            &mut turn,
            &mut segments,
            SessionEventKind::ModelTurnStarted {
                turn_id: "t1".into()
            },
        ));
        // An unavailable account is recorded while the turn prepares its request: transient.
        assert_eq!(recorded_status(&latest), Some(SessionActivityState::Failed));
        assert_eq!(
            latest.failure.as_deref(),
            Some("session account selection changed or unavailable")
        );
        // Other failed outcomes stay plainly failed and keep their message.
        let mut errored = LatestTurn::default();
        errored.observe(
            &mut None,
            &mut Vec::new(),
            SessionEventKind::ModelTurnFinished {
                turn_id: "t3".into(),
                outcome: ModelTurnOutcome::Error,
                message: Some("model request failed".into()),
            },
        );
        assert_eq!(
            recorded_status(&errored),
            Some(SessionActivityState::Failed)
        );
        assert_eq!(errored.failure.as_deref(), Some("model request failed"));
        let mut completed = LatestTurn::default();
        completed.observe(
            &mut None,
            &mut Vec::new(),
            SessionEventKind::ModelTurnFinished {
                turn_id: "t2".into(),
                outcome: ModelTurnOutcome::Completed,
                message: Some("done".into()),
            },
        );
        assert!(completed.failure.is_none());
    }

    fn permission(arguments_json: &str) -> bcode_session_models::PermissionSummary {
        bcode_session_models::PermissionSummary {
            native_request: None,
            permission_id: "perm-1".into(),
            interaction_route: None,
            session_id: SessionId::new(),
            tool_call_id: "call".into(),
            tool_name: "shell.run".into(),
            arguments_json: arguments_json.into(),
            batch: None,
            agent_id: "build".into(),
            policy_source: None,
            policy_reason: Some("shell commands\nask by default".into()),
            can_remember_policy: false,
            resources: (0..10)
                .map(|index| format!("https://example.com/{index}"))
                .collect(),
            remember_options: Vec::new(),
            owner: None,
        }
    }

    #[test]
    fn pending_permissions_preview_what_they_ask_without_secrets() {
        let pending = permission_interaction(permission(
            r#"{"command":"cargo test -p bcode_server","timeout_ms":1000}"#,
        ));
        assert_eq!(pending.kind, NativePendingKind::Permission);
        assert_eq!(pending.tool_name.as_deref(), Some("shell.run"));
        assert_eq!(
            pending.arguments_preview.as_deref(),
            Some("command: cargo test -p bcode_server")
        );
        assert_eq!(
            pending.policy_reason.as_deref(),
            Some("shell commands ask by default")
        );
        assert_eq!(
            pending.resources.len(),
            MAX_DELEGATION_INTERACTION_RESOURCES
        );

        let secret = permission_interaction(permission(
            r#"{"url_list":["a"],"headers":{"Authorization":"Bearer sk-live-123"},"api_key":"sk-456"}"#,
        ));
        let preview = secret.arguments_preview.unwrap();
        assert!(
            !preview.contains("sk-live-123") && !preview.contains("sk-456"),
            "{preview}"
        );
        assert!(preview.contains("[withheld]"), "{preview}");

        let large = format!(r#"{{"content":"{}"}}"#, "x".repeat(10_000));
        let bounded_preview = permission_interaction(permission(&large))
            .arguments_preview
            .unwrap();
        assert!(bounded_preview.len() <= MAX_DELEGATION_INTERACTION_PREVIEW_BYTES);
    }

    #[test]
    fn pending_questions_preview_their_text() {
        let payload = serde_json::json!({
            "questions": [
                {"header": "Scope", "question": "Which crate\nshould I change?", "options": [{"label": "a"}]},
                {"question": "Proceed?"},
            ],
            "token": {"question": "hidden"},
        });
        let preview = question_preview(&payload).unwrap();
        assert!(
            preview.contains("Which crate should I change?"),
            "{preview}"
        );
        assert!(preview.contains("Proceed?"), "{preview}");
        assert!(!preview.contains("hidden"), "{preview}");
        assert_eq!(question_preview(&serde_json::json!({"opaque": 1})), None);
    }

    #[test]
    fn provider_unavailable_turns_fail_transiently_with_a_reason() {
        let unavailable = fold(vec![SessionEventKind::ModelTurnFinished {
            turn_id: "t".into(),
            outcome: ModelTurnOutcome::ProviderUnavailable,
            message: Some("account credentials are unavailable".into()),
        }]);
        assert_eq!(
            recorded_status(&unavailable),
            Some(SessionActivityState::Failed)
        );
        assert_eq!(
            refine_failure(NativeChildStatus::Failed, &unavailable),
            NativeChildStatus::FailedTransient
        );
        assert_eq!(
            failure_reason(NativeChildStatus::FailedTransient, &unavailable).as_deref(),
            Some("account credentials are unavailable")
        );
        // Other failures stay failed, and a failure without a message still has a reason.
        let errored = fold(vec![SessionEventKind::ModelTurnFinished {
            turn_id: "t".into(),
            outcome: ModelTurnOutcome::Error,
            message: None,
        }]);
        assert_eq!(
            refine_failure(NativeChildStatus::Failed, &errored),
            NativeChildStatus::Failed
        );
        assert!(failure_reason(NativeChildStatus::Failed, &errored).is_some());
        assert!(failure_reason(NativeChildStatus::Failed, &LatestTurn::default()).is_some());
        assert_eq!(
            failure_reason(NativeChildStatus::Settled, &LatestTurn::default()),
            None
        );
    }

    #[test]
    fn child_worktrees_start_from_head_unless_configured() {
        assert_eq!(
            child_worktree_base(bcode_config::WorktreeBaseRefConfig::Auto),
            Some(bcode_worktree_models::WorktreeBaseRef::Head)
        );
        assert_eq!(
            child_worktree_base(bcode_config::WorktreeBaseRefConfig::DefaultBranch),
            None
        );
    }

    #[test]
    fn failure_details_are_bounded_single_lines() {
        let resolution = Failure::new("code", format!("line\n{}", "x".repeat(4096))).outcome();
        let ServiceOutcome::Failed { message, .. } = resolution else {
            panic!("expected a failure");
        };
        assert!(message.len() <= MAX_DELEGATION_DETAIL_BYTES);
        assert!(!message.contains('\n'));
    }

    #[test]
    fn waits_complete_on_any_or_all_terminal_children() {
        let mixed = [
            summary(NativeChildStatus::Running),
            summary(NativeChildStatus::Settled),
        ];
        assert!(wait_satisfied(NativeWaitUntil::Any, &mixed));
        assert!(!wait_satisfied(NativeWaitUntil::All, &mixed));
        let attention = [
            summary(NativeChildStatus::NeedsAttention),
            summary(NativeChildStatus::Failed),
        ];
        assert!(wait_satisfied(NativeWaitUntil::All, &attention));
        assert!(!wait_satisfied(
            NativeWaitUntil::Any,
            &[summary(NativeChildStatus::Running)]
        ));
    }

    #[tokio::test]
    async fn reservation_guards_deduplicate_refcount_and_prune_parent_locks() {
        let reservations = DelegationReservations::default();
        let parent = SessionId::new();
        let child_a = SessionId::new();
        let child_b = SessionId::new();

        let guard_a1 = reservations.reserve(parent, child_a);
        let guard_a2 = reservations.reserve(parent, child_a);
        let guard_b = reservations.reserve(parent, child_b);
        assert_eq!(
            reservations.reserved_for(parent),
            BTreeSet::from([child_a, child_b])
        );

        // Dropping one of two guards for the same child keeps its slot reserved.
        drop(guard_a1);
        assert_eq!(
            reservations.reserved_for(parent),
            BTreeSet::from([child_a, child_b])
        );

        drop(guard_a2);
        assert_eq!(reservations.reserved_for(parent), BTreeSet::from([child_b]));

        drop(guard_b);
        assert!(reservations.is_empty());

        let handle_1 = reservations.parent_lock(parent);
        let handle_2 = reservations.parent_lock(parent);
        assert!(reservations.has_parent_lock(parent));
        let locked = handle_1.lock().await;
        drop(locked);
        drop(handle_1);
        // Second handle still keeps the lock entry alive.
        assert!(reservations.has_parent_lock(parent));
        drop(handle_2);
        assert!(!reservations.has_parent_lock(parent));
    }
}
