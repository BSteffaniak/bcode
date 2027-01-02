//! Daemon-owned ephemeral bridge lifecycle. Take requests from the native queue, then execute
//! ordinary tools. Never await a tool while holding native I/O locks.
//!
//! An idle queue does nothing: the plugin holds one `drain` until a request is queued, and the
//! grant is checked again when something it depends on changes (see [`super::grant_watch`]),
//! plus rarely in case a change was not announced. Each call is still checked before it runs, so
//! the checks here only decide how soon a queue without authority stops.
#[cfg(test)]
pub(super) mod tests;
use super::{
    ManagedHarnessError, ManagedToolBridge, ManagedToolEndpoint, grant_watch::GrantWatch,
    observation_watch::next_delay,
};
use crate::{ServerState, TurnCancelState, harness_dispatch::ManagedCaller};
use bcode_harness_models::{
    HarnessRequestKind, MANAGED_TOOL_BRIDGE_VERSION, MAX_MANAGED_TOOL_MESSAGE_BYTES,
    MAX_MANAGED_TOOL_QUEUE, ManagedToolOperation, ManagedToolOutcome, ManagedToolQueueRequest,
    ManagedToolQueueResponse, ManagedToolQueueScope, ManagedToolRequest, ManagedToolResponse,
};
use bcode_plugin_sdk::managed_session::ManagedSessionCall;
use bcode_session_models::{SessionId, TurnExecutionOptions, TurnPermissionMode};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};
use tokio::{sync::Mutex, time::Instant};

/// Live queues the daemon admits. Each holds one drain, so there is a place for every one.
const MAX_LIVE_QUEUES: usize = bcode_plugin::MAX_HELD_INVOCATIONS;
/// How long the plugin may hold an empty drain; bounded by the contract.
const DRAIN_WAIT_MILLIS: u32 = 20_000;
/// Bound on one queue operation, on top of the wait a drain asks for.
const QUEUE_CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest a grant goes unchecked while nothing announces a change.
const GRANT_RECHECK: Duration = Duration::from_secs(30);
/// Shortest time between two checks, so a burst of changes costs one.
const GRANT_RECHECK_SPACING: Duration = Duration::from_millis(250);

#[derive(Default)]
pub struct ToolQueueHost {
    live: Mutex<BTreeMap<SessionId, Arc<LiveQueue>>>,
    cancellations: StdMutex<BTreeMap<SessionId, Arc<TurnCancelState>>>,
}
struct LiveQueue {
    principal: String,
    scope: ManagedToolQueueScope,
    /// What the turns of this grant may do at most.
    ceiling: TurnExecutionOptions,
    cancellation: Arc<TurnCancelState>,
    endpoint: ManagedToolEndpoint,
    /// Checks of the grant the pump started by itself, not for a request.
    #[cfg(test)]
    grant_checks: std::sync::atomic::AtomicUsize,
}
// A Bind future may be dropped after native state changed but before its acknowledgement.
// Keep exact-scope cleanup armed across that await; cancellation never leaves a live SDK grant.
struct PendingBind {
    state: std::sync::Weak<ServerState>,
    plugin: String,
    scope: Option<ManagedToolQueueScope>,
    cancellation: Arc<TurnCancelState>,
}
impl PendingBind {
    async fn bind(
        state: &Arc<ServerState>,
        plugin: &str,
        scope: &ManagedToolQueueScope,
        cancellation: &Arc<TurnCancelState>,
    ) -> Result<Self, ManagedHarnessError> {
        let mut binding = Self {
            state: Arc::downgrade(state),
            plugin: plugin.to_owned(),
            scope: Some(scope.clone()),
            cancellation: Arc::clone(cancellation),
        };
        let bound = queue_call(
            state,
            plugin,
            &ManagedToolQueueRequest::Bind {
                scope: scope.clone(),
            },
        )
        .await;
        if !matches!(bound, Ok(ManagedToolQueueResponse::Bound)) {
            let category = match &bound {
                Ok(ManagedToolQueueResponse::Rejected) => "bind_rejected",
                Ok(_) => "bind_unexpected_response",
                Err(ManagedHarnessError::Deadline) => "bind_timeout",
                Err(ManagedHarnessError::Invalid) => "bind_invalid_response",
                Err(_) => "bind_unavailable",
            };
            tracing::warn!(target: "bcode_server::harness", category, "managed tool queue binding cleanup");
            // Native binding may have succeeded even if its acknowledgement failed.
            cancellation.close();
            let _ = queue_call(
                state,
                plugin,
                &ManagedToolQueueRequest::Revoke {
                    scope: scope.clone(),
                },
            )
            .await;
            binding.scope = None;
            return Err(bound.err().unwrap_or(ManagedHarnessError::Unavailable));
        }
        Ok(binding)
    }
}
impl Drop for PendingBind {
    fn drop(&mut self) {
        let Some(scope) = self.scope.take() else {
            return;
        };
        tracing::warn!(target: "bcode_server::harness", category = "bind_future_dropped", "managed tool queue binding cleanup");
        self.cancellation.close();
        let state = self.state.clone();
        let plugin = self.plugin.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Some(state) = state.upgrade() {
                    let _ = queue_call(&state, &plugin, &ManagedToolQueueRequest::Revoke { scope })
                        .await;
                }
            });
        }
    }
}
impl ToolQueueHost {
    /// Immediately revoke permission bypass on any live managed tool queue for `session_id`.
    pub fn revoke_bypass(&self, session_id: SessionId) {
        if let Ok(cancellations) = self.cancellations.lock()
            && let Some(cancellation) = cancellations.get(&session_id)
        {
            cancellation.revoke_bypass();
        }
    }

    /// Whether `session_id` currently has a live (non-cancelled) managed tool queue bound.
    #[must_use]
    pub fn has_live_queue(&self, session_id: SessionId) -> bool {
        self.cancellations.lock().is_ok_and(|cancellations| {
            cancellations
                .get(&session_id)
                .is_some_and(|cancellation| !cancellation.is_cancelled())
        })
    }

    fn sync_cancellations(&self, live: &BTreeMap<SessionId, Arc<LiveQueue>>) {
        if let Ok(mut cancellations) = self.cancellations.lock() {
            cancellations.clear();
            for (session_id, entry) in live {
                cancellations.insert(*session_id, Arc::clone(&entry.cancellation));
            }
        }
    }

    /// Whether `parent`'s delegating turn may pass bypass to a child, exactly as for a native
    /// delegated child: the turn was admitted in bypass, its bypass has not been revoked, and
    /// the parent session is in bypass now. A managed parent's turn is its live tool grant; a
    /// Bcode parent's is its current turn.
    pub async fn parent_turn_bypasses(&self, state: &ServerState, parent: SessionId) -> bool {
        if crate::permission_mode::current(state, parent) != TurnPermissionMode::Bypass
            || !Box::pin(crate::permission_authority::may_bypass(state, parent, None)).await
        {
            return false;
        }
        let managed = self.live.lock().await.get(&parent).map(|entry| {
            entry.ceiling.permission_mode == TurnPermissionMode::Bypass
                && !entry.cancellation.bypass_revoked()
        });
        if let Some(bypasses) = managed {
            return bypasses;
        }
        state
            .session_current_turn(parent)
            .await
            .is_some_and(|turn| {
                turn.execution.as_ref().is_some_and(|execution| {
                    execution.permission_mode == TurnPermissionMode::Bypass
                }) && !turn.cancel_state.bypass_revoked()
            })
    }

    /// What the present turn of `session` may do: the ceiling of its live tool grant when its agent
    /// works in a harness, otherwise the options of its turn. `None` without either.
    pub async fn turn_authority(
        &self,
        state: &ServerState,
        session: SessionId,
    ) -> Option<crate::delegated_prompts::TurnAuthority> {
        let granted = self
            .live
            .lock()
            .await
            .get(&session)
            .filter(|entry| !entry.cancellation.is_cancelled())
            .map(|entry| entry.ceiling.clone());
        let execution = match granted {
            Some(ceiling) => ceiling,
            None => state.session_current_turn(session).await?.execution?,
        };
        Some(crate::delegated_prompts::TurnAuthority {
            session,
            execution,
            bypasses: self.parent_turn_bypasses(state, session).await,
        })
    }

    /// The principal a grant is bound to and the ceiling it runs under; `None` when the caller
    /// cannot hold a grant.
    async fn grant_terms(
        &self,
        state: &ServerState,
        caller: &ManagedCaller,
        call: &ManagedSessionCall,
    ) -> Result<Option<(String, TurnExecutionOptions)>, ManagedHarnessError> {
        let (principal, parent_bypasses) = match caller {
            ManagedCaller::Client(client) => (format!("client:{client}"), false),
            ManagedCaller::ParentDelegation { parent } => (
                format!("parent:{parent}"),
                self.parent_turn_bypasses(state, *parent).await,
            ),
            ManagedCaller::Invocation { .. }
            | ManagedCaller::Decision { .. }
            | ManagedCaller::HostDecision { .. } => return Ok(None),
        };
        let ceiling = admitted_ceiling(state, caller, call, parent_bypasses).await?;
        Ok(Some((principal, ceiling)))
    }

    /// Called only after normal admission and canonical retained-result exclusion.
    pub async fn install(
        &self,
        state: &Arc<ServerState>,
        caller: &ManagedCaller,
        call: &ManagedSessionCall,
    ) -> Result<Option<ManagedToolQueueScope>, ManagedHarnessError> {
        // Open has only Configured state here: no native prepared target exists yet.
        // The inert SDK server is installed at native launch; issue authority only on a
        // fresh authorized Submit, after ordinary Open canonically publishes its target.
        let Some(caller) = grant_caller(caller, call) else {
            tracing::debug!(target: "bcode_server::harness", category = "no_grant_authority", "managed tool queue not installed");
            return Ok(None);
        };
        let caller = &caller;
        if !queue_eligible(state, caller, call) {
            tracing::debug!(target: "bcode_server::harness", category = "not_eligible", "managed tool queue not installed");
            return Ok(None);
        }
        let plugin = &call.harness.instance.plugin_id;
        let session = super::admission::target(call)?;
        let snapshot = state
            .sessions
            .session_external_harness_state(session)
            .await
            .map_err(|_| ManagedHarnessError::Storage)?
            .ok_or(ManagedHarnessError::StaleOwner)?;
        let Some((principal, ceiling)) = self.grant_terms(state, caller, call).await? else {
            return Ok(None);
        };
        let mut live = self.live.lock().await;
        if let Some(existing) = live.get(&session) {
            if existing.principal == principal
                && existing.scope.generation == snapshot.owner.generation
                && existing.ceiling.permission_mode == ceiling.permission_mode
                && (ceiling.permission_mode != TurnPermissionMode::Bypass
                    || !existing.cancellation.bypass_revoked())
                && !existing.cancellation.is_cancelled()
                && endpoint_live(&existing.endpoint).await
            {
                return Ok(Some(existing.scope.clone())); // Exact retained grant remains authorized.
            }
            tracing::debug!(target: "bcode_server::harness", category = "grant_replacement", "managed tool queue revocation requested");
            existing.cancellation.close();
            // Exact revoke is bounded and never executes tool effects. Native SDK server stays
            // installed but unavailable until the new authenticated principal is bound.
            let _ = queue_call(
                state,
                plugin,
                &ManagedToolQueueRequest::Revoke {
                    scope: existing.scope.clone(),
                },
            )
            .await?;
        }
        live.remove(&session);
        live.retain(|_, entry| !entry.cancellation.is_cancelled());
        self.sync_cancellations(&live);
        if live.len() >= MAX_LIVE_QUEUES {
            return Err(ManagedHarnessError::Unavailable);
        }
        let copy = serde_json::from_value(
            serde_json::to_value(call).map_err(|_| ManagedHarnessError::Invalid)?,
        )
        .map_err(|_| ManagedHarnessError::Invalid)?;
        let cancellation = Arc::new(TurnCancelState::default());
        // Before the check that issuing makes, so no later change is missed.
        let grant = GrantWatch::subscribe(state, session, caller).await;
        let (endpoint, driver) = ManagedToolBridge::issue(
            Arc::clone(state),
            caller.clone(),
            copy,
            ceiling.clone(),
            Arc::clone(&cancellation),
        )
        .await
        .map_err(|_| ManagedHarnessError::StaleOwner)?;
        let scope = ManagedToolQueueScope {
            session_id: session.to_string(),
            generation: snapshot.owner.generation,
            bridge_id: uuid::Uuid::new_v4().to_string(),
        };
        let installed_scope = scope.clone();
        let mut binding = PendingBind::bind(state, plugin, &scope, &cancellation).await?;
        let entry = Arc::new(LiveQueue {
            principal,
            scope,
            ceiling,
            cancellation,
            endpoint: endpoint.clone(),
            #[cfg(test)]
            grant_checks: std::sync::atomic::AtomicUsize::new(0),
        });
        live.insert(session, Arc::clone(&entry));
        self.sync_cancellations(&live);
        tracing::debug!(target: "bcode_server::harness", category = "bind_adopted", "managed tool queue binding lifecycle");
        binding.scope = None;
        drop(binding);
        drop(live);
        let state = Arc::downgrade(state);
        let plugin = plugin.clone();
        tokio::spawn(async move {
            // Driver is polled concurrently with the queue pump, never under a plugin call.
            tokio::join!(
                Box::new(driver).serve(),
                pump(state, plugin, entry, endpoint, grant)
            );
        });
        Ok(Some(installed_scope))
    }

    /// Revoke failed Submit authority only if its exact scope is still current.
    pub async fn revoke_exact(&self, state: &ServerState, scope: &ManagedToolQueueScope) {
        let Ok(session) = scope.session_id.parse::<SessionId>() else {
            return;
        };
        let retired = {
            let mut live = self.live.lock().await;
            if !live
                .get(&session)
                .is_some_and(|entry| entry.scope == *scope)
            {
                return;
            }
            let retired = live.remove(&session);
            self.sync_cancellations(&live);
            drop(live);
            retired
        };
        if let Some(live) = retired {
            tracing::warn!(target: "bcode_server::harness", category = "failed_submit_exact_scope", "managed tool queue revocation requested");
            live.cancellation.close();
            if let Ok(Some(snapshot)) = state.sessions.session_external_harness_state(session).await
            {
                let _ = queue_call(
                    state,
                    &snapshot.instance.plugin_id,
                    &ManagedToolQueueRequest::Revoke {
                        scope: live.scope.clone(),
                    },
                )
                .await;
            }
        }
    }

    pub async fn revoke(&self, state: &ServerState, session: SessionId) {
        let retired = {
            let mut live = self.live.lock().await;
            let retired = live.remove(&session);
            self.sync_cancellations(&live);
            drop(live);
            retired
        };
        if let Some(live) = retired {
            tracing::warn!(target: "bcode_server::harness", category = "explicit_session_revoke", "managed tool queue revocation requested");
            live.cancellation.close();
            // Revoke at native queue before a later principal can bind. The old pump's delayed
            // revoke has an old bridge ID and cannot revoke the new queue.
            if let Ok(Some(snapshot)) = state.sessions.session_external_harness_state(session).await
            {
                let _ = queue_call(
                    state,
                    &snapshot.instance.plugin_id,
                    &ManagedToolQueueRequest::Revoke {
                        scope: live.scope.clone(),
                    },
                )
                .await;
            }
        }
    }
    pub async fn shutdown(&self) {
        let retired = {
            let mut live = self.live.lock().await;
            let retired = std::mem::take(&mut *live);
            self.sync_cancellations(&live);
            drop(live);
            retired
        };
        for live in retired.into_values() {
            tracing::debug!(target: "bcode_server::harness", category = "host_shutdown", "managed tool queue revocation requested");
            live.cancellation.close();
        }
    }
}

/// The authority a bridged tool grant for `call` runs under: a client's own, or, when an
/// admitted tool call of a managed child's parent submits to that child (`harness.delegate`,
/// `harness.continue`), the parent's delegating authority. A grant outlives the parent's tool
/// call, so it never carries the invocation itself. `None` when no grant may be issued.
pub(super) fn grant_caller(
    caller: &ManagedCaller,
    call: &ManagedSessionCall,
) -> Option<ManagedCaller> {
    match caller {
        ManagedCaller::Client(_) => Some(caller.clone()),
        ManagedCaller::Invocation { session_id, .. } => {
            let target = super::admission::target(call).ok()?;
            (target != *session_id).then_some(ManagedCaller::ParentDelegation {
                parent: *session_id,
            })
        }
        ManagedCaller::ParentDelegation { .. }
        | ManagedCaller::Decision { .. }
        | ManagedCaller::HostDecision { .. } => None,
    }
}

fn queue_eligible(state: &ServerState, caller: &ManagedCaller, call: &ManagedSessionCall) -> bool {
    matches!(
        caller,
        ManagedCaller::Client(_) | ManagedCaller::ParentDelegation { .. }
    ) && matches!(call.harness.kind, HarnessRequestKind::Submit { .. })
        && state
            .plugins
            .registry()
            .manifests()
            .get(&call.harness.instance.plugin_id)
            .is_some_and(|manifest| {
                manifest.services.iter().any(|service| {
                    service.interface_id
                        == bcode_harness_models::tool_queue_contract::INTERFACE_ID_STR
                })
            })
}

async fn admitted_ceiling(
    state: &ServerState,
    caller: &ManagedCaller,
    call: &ManagedSessionCall,
    parent_bypasses: bool,
) -> Result<TurnExecutionOptions, ManagedHarnessError> {
    let session = super::admission::target(call)?;
    let mut options = TurnExecutionOptions::default();
    match caller {
        ManagedCaller::Client(_) => {
            if crate::permission_mode::current(state, session) == TurnPermissionMode::Bypass {
                options.permission_mode = TurnPermissionMode::Bypass;
            }
        }
        ManagedCaller::ParentDelegation { parent } => {
            // The child inherits the parent's mode, as a native delegated child does, and its
            // approvals surface in the parent's view.
            options.permission_mode = crate::native_delegation::inherit_permission_mode(
                state,
                *parent,
                session,
                parent_bypasses,
            )
            .await;
            options.interaction_route = Some(bcode_session_models::ExecutionInteractionRoute {
                version: 1,
                destination_session_id: *parent,
            });
        }
        ManagedCaller::Invocation { .. }
        | ManagedCaller::Decision { .. }
        | ManagedCaller::HostDecision { .. } => {
            return Err(ManagedHarnessError::Unsupported);
        }
    }
    Ok(options)
}

async fn queue_call(
    state: &ServerState,
    plugin: &str,
    request: &ManagedToolQueueRequest,
) -> Result<ManagedToolQueueResponse, ManagedHarnessError> {
    queue_call_with(request, |interface, payload, scope| {
        state
            .plugins
            .invoke_service_scoped(plugin, interface, request.operation(), payload, scope)
    })
    .await
}

/// Make one bounded queue call through `invoke`, given its interface, payload and scope.
async fn queue_call_with<F>(
    request: &ManagedToolQueueRequest,
    invoke: impl FnOnce(&'static str, Vec<u8>, bcode_plugin::PluginInvocationScope) -> F + Send,
) -> Result<ManagedToolQueueResponse, ManagedHarnessError>
where
    F: Future<Output = Result<bcode_plugin_sdk::ServiceResponse, bcode_plugin::PluginLoadError>>
        + Send,
{
    request
        .validate()
        .map_err(|_| ManagedHarnessError::Invalid)?;
    let payload = bcode_harness_models::encode_tool_queue_request(request)
        .map_err(|_| ManagedHarnessError::Invalid)?;
    let result = tokio::time::timeout(
        QUEUE_CALL_TIMEOUT + Duration::from_millis(u64::from(request.wait_millis())),
        invoke(
            bcode_harness_models::tool_queue_contract::INTERFACE_ID_STR,
            payload,
            bcode_plugin::PluginInvocationScope::session(request.scope().session_id.clone()),
        ),
    )
    .await;
    let operation = request.operation();
    let category = match &result {
        Err(_) => Some("timeout"),
        Ok(Err(_)) => Some("invocation_unavailable"),
        Ok(Ok(response)) if response.error.is_some() => Some("service_error"),
        Ok(Ok(response)) if response.payload.len() > MAX_MANAGED_TOOL_MESSAGE_BYTES => {
            Some("oversized_response")
        }
        _ => None,
    };
    if let Some(category) = category {
        tracing::warn!(target: "bcode_server::harness", operation, category, "managed tool queue service failed");
    }
    let result = result
        .map_err(|_| ManagedHarnessError::Deadline)?
        .map_err(|_| ManagedHarnessError::Unavailable)?;
    if result.payload.len() > MAX_MANAGED_TOOL_MESSAGE_BYTES || result.error.is_some() {
        return Err(ManagedHarnessError::Invalid);
    }
    bcode_harness_models::decode_response_frame(&result.payload).map_err(|_| {
        tracing::warn!(target: "bcode_server::harness", operation, category = "invalid_response_shape", "managed tool queue service failed");
        ManagedHarnessError::Invalid
    })
}

async fn endpoint_live(endpoint: &ManagedToolEndpoint) -> bool {
    probe(endpoint).await == Some(true)
}

/// Whether the endpoint still takes calls under its grant; `None` when it did not answer in time,
/// as on a busy computer. That says nothing about the grant, which every call checks on its own.
async fn probe(endpoint: &ManagedToolEndpoint) -> Option<bool> {
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        endpoint.request(ManagedToolRequest {
            version: MANAGED_TOOL_BRIDGE_VERSION,
            request_id: "host-liveness".into(),
            operation: ManagedToolOperation::Inspect {
                invocation_id: "host-liveness-probe".into(),
            },
        }),
    )
    .await;
    let category = match result {
        Ok(Ok(ManagedToolResponse {
            outcome: ManagedToolOutcome::Missing,
            ..
        })) => return Some(true),
        Ok(Ok(ManagedToolResponse {
            outcome: ManagedToolOutcome::Denied,
            ..
        })) => "denied",
        Ok(Ok(ManagedToolResponse {
            outcome: ManagedToolOutcome::Rejected,
            ..
        })) => "rejected",
        Ok(Ok(_)) => "unexpected_outcome",
        Ok(Err(_)) => "endpoint_unavailable",
        Err(_) => {
            tracing::debug!(target: "bcode_server::harness", "managed tool queue liveness unknown");
            return None;
        }
    };
    tracing::debug!(target: "bcode_server::harness", category, "managed tool queue liveness failed");
    Some(false)
}

type Task<T> = std::pin::Pin<Box<dyn Future<Output = T> + Send>>;

/// Wait for `task`, for ever while there is none. The caller clears a finished task.
async fn finished<T>(task: &mut Option<Task<T>>) -> T {
    match task {
        Some(task) => task.await,
        None => std::future::pending().await,
    }
}

struct Drained {
    response: Result<ManagedToolQueueResponse, ManagedHarnessError>,
    /// The plugin held the drain for most of the wait it was given.
    waited: bool,
}

/// Take what the native side queued, letting the plugin hold the call until something is. A
/// plugin that cannot hold one, or that finds too many held already, answers at once.
async fn drain(
    state: std::sync::Weak<ServerState>,
    plugin: String,
    scope: ManagedToolQueueScope,
) -> Drained {
    let Some(state) = state.upgrade() else {
        return Drained {
            response: Err(ManagedHarnessError::Unavailable),
            waited: false,
        };
    };
    let Some(place) = state.plugins.reserve_held_invocation(&plugin) else {
        let request = ManagedToolQueueRequest::Drain {
            scope,
            wait_millis: 0,
        };
        return Drained {
            response: queue_call(&state, &plugin, &request).await,
            waited: false,
        };
    };
    // A held drain must not keep the daemon's state alive.
    drop(state);
    let request = ManagedToolQueueRequest::Drain {
        scope,
        wait_millis: DRAIN_WAIT_MILLIS,
    };
    let started = Instant::now();
    let response = queue_call_with(&request, |interface, payload, scope| {
        place.invoke(interface, request.operation(), payload, scope)
    })
    .await;
    Drained {
        response,
        waited: started.elapsed() >= Duration::from_millis(u64::from(DRAIN_WAIT_MILLIS / 2)),
    }
}

/// Tell the native side one answer. Errs with why the queue must stop.
async fn deliver(
    state: std::sync::Weak<ServerState>,
    plugin: String,
    scope: ManagedToolQueueScope,
    response: ManagedToolResponse,
) -> Result<(), &'static str> {
    let state = state.upgrade().ok_or("state_unavailable")?;
    let request = ManagedToolQueueRequest::Complete { scope, response };
    match queue_call(&state, &plugin, &request).await {
        Ok(ManagedToolQueueResponse::Completed) => Ok(()),
        _ => Err("completion_rejected"),
    }
}

/// Serve one queue until its grant ends.
///
/// Every plugin call is a task that the loop polls, and none is awaited in a branch: a plugin that
/// serves one call at a time stays reserved for a call until that call's future is polled to its
/// end. Awaiting another call meanwhile would wait for the loop itself.
///
/// Answers are delivered one at a time, so that each has the whole time limit of its call. One
/// that waits for its delivery is no longer a running request: the native side may reuse its place
/// before the host sees the delivery end.
async fn pump(
    state: std::sync::Weak<ServerState>,
    plugin: String,
    live: Arc<LiveQueue>,
    endpoint: ManagedToolEndpoint,
    mut grant: GrantWatch,
) {
    use futures::StreamExt;
    // Requests that still run.
    let mut pending = futures::stream::FuturesUnordered::<Task<_>>::new();
    let mut answered = VecDeque::<ManagedToolResponse>::new();
    let mut delivering: Option<Task<Result<(), &'static str>>> = None;
    let mut draining: Option<Task<Drained>> = None;
    let mut next_drain = Instant::now();
    let mut backoff = Duration::ZERO;
    let mut checking: Option<Task<Option<bool>>> = None;
    // Issuing the grant checked it.
    let mut checked = Instant::now();
    let mut next_check = checked + GRANT_RECHECK;
    let stopped = loop {
        if delivering.is_none()
            && let Some(response) = answered.pop_front()
        {
            delivering = Some(Box::pin(deliver(
                state.clone(),
                plugin.clone(),
                live.scope.clone(),
                response,
            )));
        }
        tokio::select! {
            biased;
            () = live.cancellation.cancelled() => break "cancelled",
            () = grant.changed() => {
                let Some(state) = state.upgrade() else { break "state_unavailable"; };
                if state.shutdown_requested.load(std::sync::atomic::Ordering::SeqCst) { break "shutdown"; }
                next_check = next_check.min(Instant::now().max(checked + GRANT_RECHECK_SPACING));
            }
            valid = finished(&mut checking) => {
                checking = None;
                if valid == Some(false) { break "endpoint_not_live"; }
            }
            () = tokio::time::sleep_until(next_check), if checking.is_none() => {
                checked = Instant::now();
                next_check = checked + GRANT_RECHECK;
                #[cfg(test)]
                live.grant_checks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                grant.renew().await;
                let endpoint = endpoint.clone();
                checking = Some(Box::pin(async move { probe(&endpoint).await }));
            }
            Some(result) = pending.next(), if !pending.is_empty() => {
                let Ok(response) = result else { break "endpoint_request_failed"; };
                answered.push_back(response);
            }
            delivered = finished(&mut delivering) => {
                delivering = None;
                if let Err(category) = delivered { break category; }
                // A completed preparation queues its invocation.
                next_drain = Instant::now();
                backoff = Duration::ZERO;
            }
            // Undelivered answers only put off the next drain, so that they stay bounded.
            () = tokio::time::sleep_until(next_drain), if draining.is_none()
                && pending.len() < MAX_MANAGED_TOOL_QUEUE
                && answered.len() < MAX_MANAGED_TOOL_QUEUE => {
                draining = Some(Box::pin(drain(state.clone(), plugin.clone(), live.scope.clone())));
            }
            drained = finished(&mut draining) => {
                draining = None;
                let Ok(ManagedToolQueueResponse::Requests { requests }) = drained.response else { break "drain_rejected"; };
                if requests.len() > MAX_MANAGED_TOOL_QUEUE || pending.len() + requests.len() > MAX_MANAGED_TOOL_QUEUE { break "capacity"; }
                backoff = next_delay(requests.len(), drained.waited, backoff);
                next_drain = Instant::now() + backoff;
                for request in requests {
                    let endpoint = endpoint.clone();
                    pending.push(Box::pin(async move { endpoint.request(request).await }));
                }
            }
        }
    };
    tracing::debug!(target: "bcode_server::harness", category = stopped, "managed tool queue pump stopped");
    // On daemon stop with requests in flight, ToolQueueHost still owns the endpoint
    // and revokes its grant after withdrawing waiting questions. Close drops the
    // transport itself. Sending Revoke as well can reply to the native caller
    // with a fabricated failure just before the transport goes away.
    if !pending.is_empty()
        && state.upgrade().is_some_and(|state| {
            state
                .shutdown_requested
                .load(std::sync::atomic::Ordering::SeqCst)
        })
    {
        return;
    }
    live.cancellation.close();
    // Dropping receivers is not settlement or replay authority; canonical started claims remain.
    // Dropping a held drain cancels it.
    drop((pending, delivering, draining, checking));
    if let Some(state) = state.upgrade() {
        let _ = queue_call(
            &state,
            &plugin,
            &ManagedToolQueueRequest::Revoke {
                scope: live.scope.clone(),
            },
        )
        .await;
    }
}
