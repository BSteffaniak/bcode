//! Host-issued asynchronous ordinary-tool endpoint. No model turn is created here.
//!
//! The adapter receives only a bounded queue handle, not a grant constructor. The host drains
//! the queue outside the harness plugin invocation/lock and returns a correlated response.
//! Restart loses the live grant; canonical claims still prohibit replay of uncertain effects.
use super::{CanonicalHarnessStore, HarnessOwner, ManagedHarnessStore};
use crate::harness_dispatch::{ManagedCaller, ManagedSessionAdmission};
use crate::*;
use bcode_harness_models::{
    MANAGED_TOOL_BRIDGE_VERSION, MAX_BRIDGED_TOOL_ADVERTISEMENTS, MAX_HARNESS_WIRE_BYTES,
    MAX_MANAGED_TOOL_MESSAGE_BYTES, ManagedToolAdvertisement, ManagedToolNameMap,
    ManagedToolOperation, ManagedToolOutcome, ManagedToolRequest, ManagedToolResponse,
};
use bcode_plugin_sdk::managed_session::ManagedSessionCall;
use bcode_session_models::{ExternalHarnessOwner, ManagedToolClaimOutcome, ManagedToolIdentity};
use tokio::sync::oneshot;

const MAX_PREPARATIONS: usize = 128;
const QUEUE_CAPACITY: usize = 16;

type BridgeResult<T> = Result<T, ()>;

struct QueuedCall {
    request: ManagedToolRequest,
    response: oneshot::Sender<ManagedToolResponse>,
}

/// Capability bound to one host-authenticated producer/session/generation. Not serializable.
/// Cloning retains this exact grant, never authority to choose a different session or producer.
#[derive(Clone)]
pub struct ManagedToolEndpoint {
    sender: mpsc::Sender<QueuedCall>,
}
impl ManagedToolEndpoint {
    /// An endpoint that never answers, for as long as the other value lives.
    #[cfg(test)]
    #[must_use]
    pub fn silent() -> (Self, impl Sized) {
        let (sender, receiver) = mpsc::channel(QUEUE_CAPACITY);
        (Self { sender }, receiver)
    }

    /// Queue a bounded request and await its correlated response. Never calls a plugin inline.
    /// # Errors
    /// Rejects malformed requests and closed/revoked host queues.
    pub async fn request(
        &self,
        request: ManagedToolRequest,
    ) -> Result<ManagedToolResponse, String> {
        request
            .validate()
            .map_err(|_| "invalid managed tool request".to_owned())?;
        let (response, receive) = oneshot::channel();
        self.sender
            .send(QueuedCall { request, response })
            .await
            .map_err(|_| "managed tool endpoint unavailable".to_owned())?;
        receive
            .await
            .map_err(|_| "managed tool response unavailable".to_owned())
    }
}

struct Grant {
    id: String,
    caller: ManagedCaller,
    call: ManagedSessionCall,
    owner: HarnessOwner,
    durable_owner: ExternalHarnessOwner,
    working_directory: PathBuf,
    producer: String,
    bootstrap_sha256: Option<String>,
    ceiling: TurnExecutionOptions,
    agent_id: String,
    cancellation: Arc<TurnCancelState>,
}

fn bridge_stage(stage: &'static str) {
    tracing::trace!(target: "bcode_server::harness", stage, "managed tool bridge progress");
}

fn grant_rejected(category: &'static str) {
    tracing::warn!(target: "bcode_server::harness", category, "managed tool grant check rejected");
}

fn owner_lookup_rejected(error: super::ManagedHarnessError) {
    let category = match error {
        super::ManagedHarnessError::Invalid => "invalid",
        super::ManagedHarnessError::ConfigurationRefused(_) => "configuration_refused",
        super::ManagedHarnessError::Storage => "storage",
        super::ManagedHarnessError::StaleOwner => "stale_owner",
        super::ManagedHarnessError::Unauthorized => "unauthorized",
        super::ManagedHarnessError::UserAnswers => "user_answers",
        super::ManagedHarnessError::SignedOut => "signed_out",
        super::ManagedHarnessError::Starting => "starting",
        super::ManagedHarnessError::Conflict => "conflict",
        super::ManagedHarnessError::WentOn => "went_on",
        super::ManagedHarnessError::Uncertain => "uncertain",
        super::ManagedHarnessError::Unavailable => "unavailable",
        super::ManagedHarnessError::Deadline => "deadline",
        super::ManagedHarnessError::Unsupported => "unsupported",
    };
    tracing::warn!(target: "bcode_server::harness", stage = "durable_owner_unavailable", category, "managed tool owner lookup rejected");
}

impl Grant {
    async fn check(
        &self,
        state: &Arc<ServerState>,
    ) -> BridgeResult<bcode_session::SessionOwnershipGuard> {
        if self.cancellation.is_cancelled() || state.shutdown_requested.load(Ordering::SeqCst) {
            grant_rejected("cancelled_or_shutdown");
            return Err(());
        }
        match &self.caller {
            ManagedCaller::Client(client) => self.check_bootstrap(state, *client).await?,
            // Re-admitted below against the child's recorded parent and workspace.
            ManagedCaller::ParentDelegation { .. } => {}
            ManagedCaller::Invocation { .. }
            | ManagedCaller::Decision { .. }
            | ManagedCaller::HostDecision { .. } => return Err(()),
        }
        let hold = self.check_owner(state).await?;
        bridge_stage("grant_workspace_start");
        let directory = state
            .sessions
            .session_working_directory(self.owner.session_id)
            .await
            .map_err(|_| grant_rejected("workspace_unavailable"))?;
        if super::admission::canonical_directory(&directory)
            .await
            .map_err(|_| grant_rejected("workspace_invalid"))?
            != self.working_directory
        {
            grant_rejected("workspace_changed");
            return Err(());
        }
        // A session-derived profile is live authority, not a permanent grant. In particular,
        // switching build to plan must invalidate a retained queue and any pending approval.
        // Explicit execution profiles remain pinned by the admitted turn ceiling.
        if self.ceiling.agent_profile.is_none() {
            let selected = state
                .sessions
                .current_agent_selection(self.owner.session_id)
                .await
                .map_err(|_| grant_rejected("agent_selection_unavailable"))?;
            let selected = match selected {
                Some(agent) => agent,
                None => default_agent_id(&list_profiles(state, None).await),
            };
            if selected != self.agent_id {
                grant_rejected("agent_selection_changed");
                return Err(());
            }
        }
        if self.cancellation.is_cancelled() {
            grant_rejected("cancelled_after_admission");
            return Err(());
        }
        bridge_stage("grant_workspace_done");
        Ok(hold)
    }

    async fn check_owner(
        &self,
        state: &Arc<ServerState>,
    ) -> BridgeResult<bcode_session::SessionOwnershipGuard> {
        let store = CanonicalHarnessStore::new(state);
        bridge_stage("grant_owner_start");
        if store
            .current_owner(self.owner.session_id)
            .await
            .map_err(owner_lookup_rejected)?
            != self.owner
        {
            grant_rejected("durable_owner_changed");
            return Err(());
        }
        bridge_stage("grant_owner_done");
        bridge_stage("grant_acquire_start");
        let hold = store
            .acquire(&self.owner)
            .await
            .map_err(|_| grant_rejected("owner_lease"))?;
        bridge_stage("grant_acquire_done");
        bridge_stage("grant_selected_start");
        let selected = store
            .selected(&self.owner)
            .await
            .map_err(|_| grant_rejected("owner_selection"))?;
        bridge_stage("grant_selected_done");
        if selected.instance != self.call.harness.instance
            || selected.instance.plugin_id != self.producer
        {
            grant_rejected("producer_or_instance_changed");
            return Err(());
        }
        let admission = super::CanonicalManagedAdmission::new(store.clone());
        drop(store);
        bridge_stage("grant_admission_start");
        if admission
            .existing_tool_authority(&self.caller, &self.call, true)
            .await
            .map_err(|_| {
                tracing::warn!(target: "bcode_server::harness", category = "retained_grant_admission", "managed tool authority rejected");
            })?
            != self.owner
        {
            return Err(());
        }
        bridge_stage("grant_admission_done");
        drop(admission);
        Ok(hold)
    }

    async fn check_bootstrap(&self, state: &ServerState, client: ClientId) -> BridgeResult<()> {
        let current = bootstrap_hash(state, client)
            .await
            .map_err(|()| grant_rejected("bootstrap_current_unavailable"))?;
        let expected = self
            .bootstrap_sha256
            .as_ref()
            .ok_or_else(|| grant_rejected("bootstrap_missing"))?;
        if &current != expected {
            grant_rejected("bootstrap_changed");
            return Err(());
        }
        Ok(())
    }

    fn provenance(&self) -> PluginInvocationScope {
        let scope = PluginInvocationScope::session(self.owner.session_id.to_string());
        if let ManagedCaller::Client(client) = self.caller {
            scope.with_client_id(client.to_string())
        } else {
            scope
        }
    }

    fn allows_ceiling(&self, name: &str) -> bool {
        self.ceiling.tools != bcode_session_models::TurnToolPolicy::Disabled
            && self
                .ceiling
                .tool_allowlist
                .as_ref()
                .is_none_or(|names| names.iter().any(|allowed| allowed == name))
    }

    async fn allows_policy(&self, state: &ServerState, name: &str) -> bool {
        if !self.allows_ceiling(name) {
            return false;
        }
        let exposure = exposure_for_session(
            state,
            self.owner.session_id,
            &self.call.harness.instance.instance_id,
        )
        .await;
        let covered =
            covered_tools_for_agent(state, self.owner.session_id, &self.producer, &self.agent_id)
                .await;
        if !exposure.allows_tool(name, &covered) {
            return false;
        }
        let available = vec![ServiceToolDefinition {
            name: name.to_owned(),
            description: String::new(),
            input_schema: serde_json::json!({"type": "object"}),
        }];
        if let Some(context) =
            agent_context_with_tools(state, self.owner.session_id, &self.agent_id, available).await
            && let Some(enabled) = context.enabled_tools
        {
            return enabled.iter().any(|allowed| allowed == name);
        }
        true
    }
}

fn covered_tools_for_plugin(state: &ServerState, plugin_id: &str) -> BTreeSet<String> {
    state
        .plugins
        .registry()
        .manifests()
        .get(plugin_id)
        .map_or_default(|manifest| {
            manifest
                .managed_tools
                .covered_tools
                .iter()
                .cloned()
                .collect()
        })
}

/// The tools that the harness's own ones replace for an agent. Where its rules can refuse a native
/// search, Bcode's searches are not among them.
async fn covered_tools_for_agent(
    state: &ServerState,
    session_id: SessionId,
    plugin_id: &str,
    agent_id: &str,
) -> BTreeSet<String> {
    let mut covered = covered_tools_for_plugin(state, plugin_id);
    let searches = super::native_policy::FILTERED_SEARCHES;
    if searches.iter().any(|tool| covered.contains(*tool))
        && super::native_policy::denies_searches(state, session_id, agent_id).await
    {
        covered.retain(|tool| !searches.contains(&tool.as_str()));
    }
    covered
}

/// The names of the tools that Bcode offers to an agent in a harness session.
pub(super) async fn offered_tools(
    state: &ServerState,
    session_id: SessionId,
    plugin_id: &str,
    instance_id: &str,
    agent_id: &str,
) -> BTreeSet<String> {
    let ceiling = TurnExecutionOptions::default();
    resolve_exposed_tools(
        state,
        session_id,
        plugin_id,
        instance_id,
        agent_id,
        &ceiling,
    )
    .await
    .unwrap_or_default()
    .into_iter()
    .map(|tool| tool.definition.name)
    .collect()
}

async fn exposure_for_session(
    state: &ServerState,
    session_id: SessionId,
    instance_id: &str,
) -> bcode_config::EffectiveHarnessToolExposure {
    state
        .session_config(session_id)
        .await
        .harness
        .tools
        .effective_for_instance(instance_id)
}

/// Resolve the Bcode plugin tools exposed to a managed harness session under config exposure,
/// plugin `covered_tools`, execution ceiling, and active agent profile, along with whether each
/// tool requested eager schema loading via `ToolDiscoveryPolicy::always_load`.
pub(super) async fn resolve_exposed_tools_with_discovery(
    state: &ServerState,
    session_id: SessionId,
    plugin_id: &str,
    instance_id: &str,
    agent_id: &str,
    ceiling: &TurnExecutionOptions,
) -> BridgeResult<Vec<(RegisteredTool, bool)>> {
    if ceiling.tools == bcode_session_models::TurnToolPolicy::Disabled {
        return Ok(Vec::new());
    }
    let exposure = exposure_for_session(state, session_id, instance_id).await;
    if exposure.mode == bcode_config::ManagedToolExposureMode::None {
        return Ok(Vec::new());
    }
    let snapshot = state
        .tool_catalog
        .get(
            &state.plugins,
            false,
            Duration::from_millis(
                state
                    .startup_config
                    .tools
                    .execution
                    .preparation_timeout_ms
                    .max(1),
            ),
        )
        .await;
    if !snapshot.failures.is_empty() {
        return Err(());
    }
    let catalog = snapshot
        .catalog_for_runtime(&state.plugins)
        .map_err(|_| ())?;
    let discovery: BTreeMap<String, Option<bcode_tool::ToolDiscoveryPolicy>> = snapshot
        .discovery()
        .into_iter()
        .map(|(definition, policy)| (definition.name, policy))
        .collect();
    let covered = covered_tools_for_agent(state, session_id, plugin_id, agent_id).await;
    let read_only = ceiling.tools == bcode_session_models::TurnToolPolicy::ReadOnly;
    let mut candidates = Vec::new();
    for tool in catalog.tools() {
        if !matches!(tool.source, ToolSource::Plugin { .. }) {
            continue;
        }
        if !exposure.allows_tool(&tool.definition.name, &covered) {
            continue;
        }
        if ceiling
            .tool_allowlist
            .as_ref()
            .is_some_and(|names| !names.iter().any(|allowed| allowed == &tool.definition.name))
        {
            continue;
        }
        let policy = discovery
            .get(&tool.definition.name)
            .and_then(Option::as_ref);
        if (!ceiling.allow_user_questions || read_only)
            && policy
                .is_none_or(|metadata| !metadata.allows(read_only, ceiling.allow_user_questions))
        {
            continue;
        }
        let always_load = policy.is_some_and(bcode_tool::ToolDiscoveryPolicy::always_load);
        candidates.push((tool, always_load));
    }
    let available = candidates
        .iter()
        .map(|(tool, _)| tool.definition.clone())
        .collect::<Vec<_>>();
    if let Some(context) = agent_context_with_tools(state, session_id, agent_id, available).await
        && let Some(enabled) = context.enabled_tools
    {
        let enabled = enabled.into_iter().collect::<BTreeSet<_>>();
        candidates.retain(|(tool, _)| enabled.contains(&tool.definition.name));
    }
    Ok(candidates)
}

/// Resolve the Bcode plugin tools exposed to a managed harness session under config exposure,
/// plugin `covered_tools`, execution ceiling, and active agent profile.
pub(super) async fn resolve_exposed_tools(
    state: &ServerState,
    session_id: SessionId,
    plugin_id: &str,
    instance_id: &str,
    agent_id: &str,
    ceiling: &TurnExecutionOptions,
) -> BridgeResult<Vec<RegisteredTool>> {
    Ok(resolve_exposed_tools_with_discovery(
        state,
        session_id,
        plugin_id,
        instance_id,
        agent_id,
        ceiling,
    )
    .await?
    .into_iter()
    .map(|(tool, _)| tool)
    .collect())
}

/// Build bounded, non-authoritative bridged tool advertisements for an admitted `Open` request.
///
/// Advertisements carry zero execution authority: actual discovery, authorization, and dispatch
/// remain gated by the host-admitted `harness-tool-queue/v1` endpoint.
pub(super) async fn build_bridged_tool_advertisements(
    state: &Arc<ServerState>,
    caller: &ManagedCaller,
    call: &ManagedSessionCall,
) -> Vec<ManagedToolAdvertisement> {
    // A parent's tool call opening its child advertises under the parent's delegating
    // authority, which the child's tool grant will use; advertisements carry no authority.
    if super::tool_queue::grant_caller(caller, call).is_none() {
        return Vec::new();
    }
    let plugin_id = &call.harness.instance.plugin_id;
    let supports_queue = state
        .plugins
        .registry()
        .manifests()
        .get(plugin_id)
        .is_some_and(|manifest| {
            manifest.services.iter().any(|service| {
                service.interface_id == bcode_harness_models::tool_queue_contract::INTERFACE_ID_STR
            })
        });
    if !supports_queue {
        return Vec::new();
    }
    let Ok(session_id) = super::admission::target(call) else {
        return Vec::new();
    };
    let ceiling = TurnExecutionOptions::default();
    let agent_id = ceiling
        .agent_profile
        .clone()
        .unwrap_or(session_agent_selection(state, session_id).await);
    let Ok(tools) = resolve_exposed_tools_with_discovery(
        state,
        session_id,
        plugin_id,
        &call.harness.instance.instance_id,
        &agent_id,
        &ceiling,
    )
    .await
    else {
        return Vec::new();
    };
    pack_bridged_tool_advertisements(
        tools,
        MAX_BRIDGED_TOOL_ADVERTISEMENTS,
        MAX_HARNESS_WIRE_BYTES / 2,
    )
}

/// Pack exposed bridged tools into bounded startup advertisements, reserving space for
/// `always_load` tools before filling the remaining count and byte budgets with regular tools.
fn pack_bridged_tool_advertisements(
    tools: Vec<(RegisteredTool, bool)>,
    max_items: usize,
    byte_budget: usize,
) -> Vec<ManagedToolAdvertisement> {
    let name_map = ManagedToolNameMap::from_canonical_names(
        tools.iter().map(|(tool, _)| tool.definition.name.as_str()),
    );
    let (eager, regular): (Vec<_>, Vec<_>) =
        tools.into_iter().partition(|(_, always_load)| *always_load);
    let mut advertisements = Vec::with_capacity(max_items.min(eager.len() + regular.len()));
    let mut estimated_bytes = 0usize;

    for (tool, always_load) in eager.into_iter().chain(regular) {
        if advertisements.len() >= max_items {
            break;
        }
        let Some(wire_name) = name_map.to_wire(&tool.definition.name) else {
            continue;
        };
        let ad = ManagedToolAdvertisement {
            canonical_name: tool.definition.name,
            wire_name: wire_name.to_owned(),
            description: tool.definition.description,
            input_schema: tool.definition.input_schema,
            always_load,
        };
        if ad.validate().is_err() {
            continue;
        }
        let Ok(encoded_len) = serde_json::to_vec(&ad).map(|bytes| bytes.len()) else {
            continue;
        };
        if estimated_bytes.saturating_add(encoded_len) > byte_budget {
            continue;
        }
        estimated_bytes = estimated_bytes.saturating_add(encoded_len);
        advertisements.push(ad);
    }
    advertisements.sort_by(|left, right| left.canonical_name.cmp(&right.canonical_name));
    advertisements
}

async fn bootstrap_hash(state: &ServerState, client: ClientId) -> BridgeResult<String> {
    let context = state.client_runtime_context(client).await.ok_or(())?;
    // Hash retained host bootstrap identity/config; never export config or credentials.
    hash_value(&serde_json::to_value(context).map_err(|_| ())?)
}
fn hash_value(value: &serde_json::Value) -> BridgeResult<String> {
    use sha2::Digest as _;
    let encoded = serde_json::to_vec(value).map_err(|_| ())?;
    Ok(hex::encode(sha2::Sha256::digest(encoded)))
}

struct RetainedPreparation {
    call: bcode_model::ToolCall,
    tool: RegisteredTool,
    preparation: ToolPreparationResponse,
    identity: ManagedToolIdentity,
    cancellation: Arc<TurnCancelState>,
}

/// Host-side queue driver.
///
/// Construct only for a daemon-admitted submission. Never construct from native arguments or a deserialized owner.
/// The adapter must not await `serve` while holding its plugin service lock.
pub struct ManagedToolBridge {
    state: Arc<ServerState>,
    grant: Arc<Grant>,
    receiver: mpsc::Receiver<QueuedCall>,
    retained: BTreeMap<String, Arc<RetainedPreparation>>,
}
impl Drop for ManagedToolBridge {
    fn drop(&mut self) {
        self.grant.cancellation.close();
        for preparation in self.retained.values() {
            preparation.cancellation.close();
        }
    }
}

impl ManagedToolBridge {
    /// Issue a live endpoint under the already host-admitted execution policy ceiling.
    /// `caller`, `ceiling` and cancellation must come from the daemon's authenticated admission,
    /// not the request payload. Client callers may carry session-scoped `Bypass` (narrowed at once
    /// if the session steps out via `cancellation.revoke_bypass()`); a parent's delegating
    /// authority carries the parent's inherited mode the same way. Invocation callers never
    /// receive a grant: a grant outlives the invocation, so the daemon converts an admitted
    /// parent invocation into [`ManagedCaller::ParentDelegation`] first.
    /// # Errors
    /// Rejects missing bootstrap, stale owners, wrong producer and unsupported policy.
    pub async fn issue(
        state: Arc<ServerState>,
        caller: ManagedCaller,
        call: ManagedSessionCall,
        ceiling: TurnExecutionOptions,
        cancellation: Arc<TurnCancelState>,
    ) -> Result<(ManagedToolEndpoint, Self), String> {
        Self::issue_inner(state, caller, call, ceiling, cancellation)
            .await
            .map_err(|()| "managed tool grant denied".to_owned())
    }

    async fn issue_inner(
        state: Arc<ServerState>,
        caller: ManagedCaller,
        call: ManagedSessionCall,
        ceiling: TurnExecutionOptions,
        cancellation: Arc<TurnCancelState>,
    ) -> BridgeResult<(ManagedToolEndpoint, Self)> {
        let permission_mode_allowed = matches!(
            (&caller, ceiling.permission_mode),
            (
                ManagedCaller::Client(_) | ManagedCaller::ParentDelegation { .. },
                bcode_session_models::TurnPermissionMode::Enforce
                    | bcode_session_models::TurnPermissionMode::Bypass
            )
        );
        if !permission_mode_allowed {
            return Err(());
        }
        let (owner, durable_owner) = {
            let store = CanonicalHarnessStore::new(&state);
            let admission = super::CanonicalManagedAdmission::new(store.clone());
            let owner = admission.existing(&caller, &call).await.map_err(|_| ())?;
            drop(admission);
            let durable_owner = store.durable(&owner).map_err(|_| ())?;
            drop(store);
            (owner, durable_owner)
        };
        let directory = state
            .sessions
            .session_working_directory(owner.session_id)
            .await
            .map_err(|_| ())?;
        let working_directory = super::admission::canonical_directory(&directory)
            .await
            .map_err(|_| ())?;
        let bootstrap_sha256 = if let ManagedCaller::Client(client) = caller {
            Some(bootstrap_hash(&state, client).await?)
        } else {
            None
        };
        let agent_id = ceiling
            .agent_profile
            .clone()
            .unwrap_or(session_agent_selection(&state, owner.session_id).await);
        let producer = call.harness.instance.plugin_id.clone();
        let grant = Arc::new(Grant {
            id: uuid::Uuid::new_v4().to_string(),
            caller,
            call,
            owner,
            durable_owner,
            working_directory,
            producer,
            bootstrap_sha256,
            ceiling,
            agent_id,
            cancellation,
        });
        let _authority = grant.check(&state).await?;
        let (sender, receiver) = mpsc::channel(QUEUE_CAPACITY);
        Ok((
            ManagedToolEndpoint { sender },
            Self {
                state,
                grant,
                receiver,
                retained: BTreeMap::new(),
            },
        ))
    }

    /// Drain the bounded asynchronous request route outside native/plugin locks.
    /// Cooperative cancellation closes admission; already-started effects remain canonically uncertain
    /// if physical settlement/result persistence cannot be proved. Dropping this future never grants retry.
    pub fn serve(
        mut self: Box<Self>,
    ) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        Box::pin(async move {
            let mut pending = tokio::task::JoinSet::<(
                oneshot::Sender<ManagedToolResponse>,
                ManagedToolResponse,
            )>::new();
            let mut accepting = true;
            loop {
                tokio::select! {
                    biased;
                    () = self.grant.cancellation.cancelled(), if accepting => {
                        accepting = false;
                        self.receiver.close();
                        for preparation in self.retained.values() { preparation.cancellation.close(); }
                    }
                    Some(completed) = pending.join_next(), if !pending.is_empty() => {
                        if let Ok((sender, response)) = completed {
                            let _ = sender.send(bounded_response(response));
                        } else {
                            self.grant.cancellation.close();
                            bridge_stage("invocation_task_failed");
                        }
                    }
                    queued = self.receiver.recv(), if accepting => {
                        let Some(queued) = queued else {
                            accepting = false;
                            for preparation in self.retained.values() { preparation.cancellation.close(); }
                            continue;
                        };
                        let id = queued.request.request_id.clone();
                        if let ManagedToolOperation::Invoke { invocation_id, preparation_sha256 } = &queued.request.operation {
                            let retained = self.retained.get(invocation_id).cloned();
                            if retained.is_none() {
                                let work = async {
                                    if queued.request.validate().is_ok() && self.grant.check(&self.state).await.is_ok()
                                        && let Ok(outcome) = self.recorded_invocation(invocation_id.clone(), preparation_sha256).await
                                    {
                                        outcome
                                    } else {
                                        not_claimed(&self.state, &self.grant, invocation_id).await
                                    }
                                };
                                let outcome = work.await;
                                let _ = queued.response.send(bounded_response(ManagedToolResponse { version: MANAGED_TOOL_BRIDGE_VERSION, request_id: id, outcome }));
                                continue;
                            }
                            if let Some(retained) = retained.filter(|retained| queued.request.validate().is_ok()
                                && pending.len() < QUEUE_CAPACITY && retained.identity.preparation_sha256 == *preparation_sha256) {
                                let runner = InvocationRunner { state: Arc::clone(&self.state), grant: Arc::clone(&self.grant) };
                                pending.spawn(Box::pin(async move {
                                    let outcome = match runner.invoke(Arc::clone(&retained)).await {
                                        Ok(outcome) => outcome,
                                        Err(()) => not_claimed(&runner.state, &runner.grant, &retained.call.id).await,
                                    };
                                    (queued.response, ManagedToolResponse { version: MANAGED_TOOL_BRIDGE_VERSION, request_id: id, outcome })
                                }));
                                continue;
                            }
                            let outcome = not_claimed(&self.state, &self.grant, invocation_id).await;
                            let _ = queued.response.send(ManagedToolResponse {
                                version: MANAGED_TOOL_BRIDGE_VERSION, request_id: id, outcome,
                            });
                            continue;
                        }
                        let outcome = self.handle(queued.request).await.unwrap_or(ManagedToolOutcome::Rejected);
                        bridge_stage("handle_done");
                        let _ = queued.response.send(bounded_response(ManagedToolResponse {
                            version: MANAGED_TOOL_BRIDGE_VERSION, request_id: id, outcome,
                        }));
                    }
                    else => break,
                }
                if !accepting && pending.is_empty() {
                    break;
                }
            }
        })
    }

    async fn recorded_invocation(
        &self,
        id: String,
        hash: &str,
    ) -> BridgeResult<ManagedToolOutcome> {
        let Ok(claim) = self
            .state
            .sessions
            .inspect_managed_tool(&self.grant.durable_owner, id)
            .await
        else {
            return Ok(ManagedToolOutcome::Uncertain);
        };
        let claim = claim.ok_or(())?;
        if claim.identity.grant_id != self.grant.id || claim.identity.preparation_sha256 != hash {
            return Err(());
        }
        Ok(claimed_outcome(&self.state, claim.identity).await)
    }

    async fn handle(&mut self, request: ManagedToolRequest) -> BridgeResult<ManagedToolOutcome> {
        bridge_stage("handle_start");
        request.validate().map_err(|_| ())?;
        bridge_stage("handle_authority_start");
        let _authority = self.grant.check(&self.state).await?;
        bridge_stage("handle_authority_done");
        match request.operation {
            ManagedToolOperation::Catalog { after, limit } => {
                let mut tools = resolve_exposed_tools_with_discovery(
                    &self.state,
                    self.grant.owner.session_id,
                    &self.grant.producer,
                    &self.grant.call.harness.instance.instance_id,
                    &self.grant.agent_id,
                    &self.grant.ceiling,
                )
                .await?
                .into_iter()
                .filter(|(tool, _)| {
                    after
                        .as_ref()
                        .is_none_or(|after| tool.definition.name > *after)
                })
                .take(usize::from(limit) + 1)
                .collect::<Vec<_>>();
                let overflow = tools.len() > usize::from(limit);
                tools.truncate(usize::from(limit));
                let next = overflow
                    .then(|| tools.last().map(|(tool, _)| tool.definition.name.clone()))
                    .flatten();
                let tools = tools
                    .into_iter()
                    .map(|(tool, always_load)| {
                        let mut value = serde_json::to_value(tool.definition).map_err(|_| ())?;
                        if always_load && let Some(object) = value.as_object_mut() {
                            object.insert("always_load".into(), serde_json::Value::Bool(true));
                        }
                        Ok(value)
                    })
                    .collect::<BridgeResult<Vec<_>>>()?;
                Ok(ManagedToolOutcome::Catalog { tools, next })
            }
            ManagedToolOperation::Prepare {
                invocation_id,
                tool_name,
                arguments,
            } => self.prepare(invocation_id, tool_name, arguments).await,
            ManagedToolOperation::Invoke {
                invocation_id,
                preparation_sha256,
            } => {
                let Some(retained) = self.retained.get(&invocation_id).cloned() else {
                    return self
                        .recorded_invocation(invocation_id, &preparation_sha256)
                        .await;
                };
                if retained.identity.preparation_sha256 != preparation_sha256 {
                    return Err(());
                }
                InvocationRunner {
                    state: Arc::clone(&self.state),
                    grant: Arc::clone(&self.grant),
                }
                .invoke(retained)
                .await
            }
            ManagedToolOperation::Inspect { invocation_id } => {
                let claim = self
                    .state
                    .sessions
                    .inspect_managed_tool(&self.grant.durable_owner, invocation_id)
                    .await
                    .map_err(|_| ())?;
                let Some(claim) = claim else {
                    return Ok(ManagedToolOutcome::Missing);
                };
                if claim.identity.grant_id != self.grant.id {
                    return Err(());
                }
                Ok(claimed_outcome(&self.state, claim.identity).await)
            }
            ManagedToolOperation::Cancel { invocation_id } => {
                self.retained
                    .get(&invocation_id)
                    .ok_or(())?
                    .cancellation
                    .close();
                Ok(ManagedToolOutcome::CancelRequested)
            }
        }
    }

    /// Reclaim only terminal canonical preparations or cancelled, never-claimed work.
    /// Uncertain claims stay pinned and exert explicit active-capacity pressure.
    async fn reclaim_preparations(&mut self) -> BridgeResult<()> {
        if self.retained.len() < MAX_PREPARATIONS {
            return Ok(());
        }
        let mut retired = Vec::new();
        for (id, retained) in &self.retained {
            if Arc::strong_count(retained) != 1 {
                continue;
            }
            let claim = self
                .state
                .sessions
                .inspect_managed_tool(&self.grant.durable_owner, id.clone())
                .await
                .map_err(|_| ())?;
            if claim
                .as_ref()
                .is_some_and(|claim| claim.result_sequence.is_some())
                || (claim.is_none() && retained.cancellation.is_cancelled())
            {
                retired.push(id.clone());
            }
        }
        for id in retired {
            self.retained.remove(&id);
        }
        if self.retained.len() >= MAX_PREPARATIONS {
            return Err(());
        }
        Ok(())
    }

    async fn resolve_exposed_tool(&self, name: &str) -> BridgeResult<RegisteredTool> {
        resolve_exposed_tools(
            &self.state,
            self.grant.owner.session_id,
            &self.grant.producer,
            &self.grant.call.harness.instance.instance_id,
            &self.grant.agent_id,
            &self.grant.ceiling,
        )
        .await?
        .into_iter()
        .find(|tool| tool.definition.name == name)
        .ok_or(())
    }

    /// Ask the producing plugin to prepare `call`. A refusal or timeout is returned as the
    /// tool's own explanation, the way a Bcode turn shows it to the model.
    async fn prepare_with_plugin(
        &self,
        tool: &RegisteredTool,
        call: &bcode_model::ToolCall,
        cancellation: &TurnCancelState,
    ) -> Result<ToolPreparationResponse, ManagedToolOutcome> {
        bridge_stage("prepare_plugin_start");
        let timeout = Duration::from_millis(
            self.state
                .startup_config
                .tools
                .execution
                .preparation_timeout_ms
                .max(1),
        );
        match tokio::time::timeout(
            timeout,
            prepare_registered_server_tool_with_provenance(
                &self.state,
                self.grant.owner.session_id,
                tool.clone(),
                call,
                cancellation,
                Some(self.grant.provenance()),
            ),
        )
        .await
        {
            Ok(Ok(preparation)) => {
                bridge_stage("prepare_plugin_done");
                Ok(preparation)
            }
            Ok(Err(message)) => {
                bridge_stage("prepare_plugin_refused");
                Err(tool_refusal(&message))
            }
            Err(_) => {
                bridge_stage("prepare_plugin_timed_out");
                Err(tool_refusal("preparing the tool call timed out"))
            }
        }
    }

    async fn prepare(
        &mut self,
        id: String,
        name: String,
        arguments: serde_json::Value,
    ) -> BridgeResult<ManagedToolOutcome> {
        bridge_stage("prepare_start");
        if !self.grant.allows_policy(&self.state, &name).await {
            return Ok(unavailable_tool(&name));
        }
        if let Some(retained) = self.retained.get(&id) {
            if retained.call.name != name || retained.call.arguments != arguments {
                return Err(());
            }
            return Ok(prepared_outcome(retained));
        }
        bridge_stage("prepare_inspect_start");
        if let Some(claim) = self
            .state
            .sessions
            .inspect_managed_tool(&self.grant.durable_owner, id.clone())
            .await
            .map_err(|_| ())?
        {
            if claim.identity.grant_id != self.grant.id
                || claim.identity.tool_name != name
                || claim.identity.arguments_sha256 != hash_value(&arguments)?
            {
                return Err(());
            }
            return Ok(ManagedToolOutcome::Prepared {
                invocation_id: id,
                preparation_sha256: claim.identity.preparation_sha256,
            });
        }
        bridge_stage("prepare_inspect_done");
        let Ok(tool) = self.resolve_exposed_tool(&name).await else {
            return Ok(unavailable_tool(&name));
        };
        self.reclaim_preparations().await?;
        bridge_stage("prepare_reclaim_done");
        let call = bcode_model::ToolCall {
            id: id.clone(),
            name,
            arguments,
        };
        let ToolSource::Plugin { plugin_id } = &tool.source else {
            return Err(());
        };
        let producer_plugin_id = plugin_id.clone();
        let cancellation = Arc::new(TurnCancelState::default());
        let preparation = match self.prepare_with_plugin(&tool, &call, &cancellation).await {
            Ok(preparation) => preparation,
            Err(refusal) => return Ok(refusal),
        };
        let preparation_sha256 =
            preparation_hash(&tool, &producer_plugin_id, &preparation, &self.grant)?;
        bridge_stage("prepare_revalidate_start");
        let _authority = self.grant.check(&self.state).await?;
        bridge_stage("prepare_revalidate_done");
        let identity = ManagedToolIdentity {
            owner: self.grant.durable_owner.clone(),
            grant_id: self.grant.id.clone(),
            invocation_id: id.clone(),
            producer_plugin_id,
            tool_name: call.name.clone(),
            arguments_sha256: hash_value(&call.arguments)?,
            preparation_sha256,
            working_directory: self.grant.working_directory.to_str().ok_or(())?.to_owned(),
        };
        identity.validate().map_err(|_| ())?;
        let retained = Arc::new(RetainedPreparation {
            call,
            tool,
            preparation,
            identity,
            cancellation,
        });
        let outcome = prepared_outcome(&retained);
        self.retained.insert(id, retained);
        bridge_stage("prepare_done");
        Ok(outcome)
    }
}

struct InvocationRunner {
    state: Arc<ServerState>,
    grant: Arc<Grant>,
}
impl InvocationRunner {
    async fn retained_outcome(&self, retained: &RetainedPreparation) -> Option<ManagedToolOutcome> {
        let claim = self
            .state
            .sessions
            .inspect_managed_tool(&self.grant.durable_owner, retained.call.id.clone())
            .await;
        match claim {
            Ok(None) => None,
            Ok(Some(claim)) if claim.identity == retained.identity => {
                Some(claimed_outcome(&self.state, claim.identity).await)
            }
            // The call may have run already.
            Ok(Some(_)) | Err(_) => Some(ManagedToolOutcome::Uncertain),
        }
    }

    fn effective_permission_mode(
        &self,
        retained: &RetainedPreparation,
    ) -> bcode_session_models::TurnPermissionMode {
        let bypass_revoked = self.grant.cancellation.bypass_revoked();
        if bypass_revoked {
            retained.cancellation.revoke_bypass();
        }
        if self.grant.ceiling.permission_mode == bcode_session_models::TurnPermissionMode::Bypass
            && !bypass_revoked
        {
            bcode_session_models::TurnPermissionMode::Bypass
        } else {
            bcode_session_models::TurnPermissionMode::Enforce
        }
    }

    async fn invoke_host_context(&self) -> BridgeResult<Vec<bcode_tool::ToolHostContextEntry>> {
        bridge_stage("invoke_context_start");
        let host_context = invocation_service_host_context_with(
            &self.state,
            self.grant.owner.session_id,
            &self.grant.working_directory,
            SessionRuntimeOverrides {
                agent: Some(&self.grant.agent_id),
                ..SessionRuntimeOverrides::default()
            },
        )
        .await
        .map_err(|_| ())?;
        bridge_stage("invoke_context_done");
        Ok(host_context)
    }

    /// Close what the ended call still asks. The runtime stops waiting for a withdrawn call without
    /// an answer, and no turn of Bcode ends here to clean up after it.
    async fn close_exchanges(&self, invocation_id: &str) {
        crate::interaction_operations::end_bridged_call(
            &self.state,
            self.grant.owner.session_id,
            invocation_id,
        )
        .await;
    }

    /// `outcome`, unless it says that nothing was started and an earlier attempt claimed the call.
    async fn unless_claimed(
        &self,
        retained: &RetainedPreparation,
        outcome: Option<ManagedToolOutcome>,
    ) -> Option<ManagedToolOutcome> {
        match outcome {
            Some(ManagedToolOutcome::Rejected) => {
                Some(not_claimed(&self.state, &self.grant, &retained.call.id).await)
            }
            outcome => outcome,
        }
    }

    async fn invoke(&self, retained: Arc<RetainedPreparation>) -> BridgeResult<ManagedToolOutcome> {
        bridge_stage("invoke_start");
        let _authority = self.grant.check(&self.state).await?;
        bridge_stage("invoke_authority_done");
        if !self
            .grant
            .allows_policy(&self.state, &retained.call.name)
            .await
        {
            return Err(());
        }
        // Read exact canonical evidence before asking permission again. A retry never reexecutes.
        bridge_stage("invoke_retained_start");
        if let Some(outcome) = self.retained_outcome(&retained).await {
            return Ok(outcome);
        }
        bridge_stage("invoke_retained_done");
        if retained.cancellation.is_cancelled() {
            return Ok(cancelled_call());
        }
        Box::pin(self.run_authorized(retained)).await
    }

    async fn run_authorized(
        &self,
        retained: Arc<RetainedPreparation>,
    ) -> BridgeResult<ManagedToolOutcome> {
        let effective_permission_mode = self.effective_permission_mode(&retained);
        let mut catalog = UnifiedToolCatalog::new();
        catalog.insert(retained.tool.clone());
        let host_context = self.invoke_host_context().await?;
        let outcome = Mutex::new(None);
        let (refused, claimed) = (std::sync::OnceLock::new(), std::sync::OnceLock::new());
        {
            let invoker = PinnedInvoker {
                state: &self.state,
                grant: &self.grant,
                retained: &retained,
                outcome: &outcome,
                claimed: &claimed,
            };
            let context = bcode_agent_runtime::RuntimePermissionContext {
                session_id: self.grant.owner.session_id,
                agent_id: self.grant.agent_id.clone(),
            };
            let scope = TurnScope::without_events(
                format!("managed-tool:{}", self.grant.id),
                TurnGeneration::new(self.grant.owner.generation),
            );
            bridge_stage("invoke_runtime_start");
            let runtime = AgentRuntime::new();
            let mut rounds = ToolRoundState::new(1);
            let calls = [retained.call.clone()];
            {
                let execution = async {
                    runtime
                        .execute_prepared_tool_batch_with_host_context(
                            &catalog,
                            &ServerAuthorizationCoordinator {
                                allow_user_questions: self.grant.ceiling.allow_user_questions,
                                interaction_route: self.grant.ceiling.interaction_route.as_ref(),
                                refusal: Some(&refused),
                                ..ServerAuthorizationCoordinator::new(
                                    &self.state,
                                    self.grant.owner.session_id,
                                    &retained.cancellation,
                                    1,
                                    self.grant.ceiling.tools,
                                    effective_permission_mode,
                                    &self.grant.agent_id,
                                )
                            },
                            &invoker,
                            &calls,
                            &mut rounds,
                            &context,
                            &host_context,
                            bcode_tool::ToolExecutionOptions {
                                parallel: false,
                                ..bcode_tool::ToolExecutionOptions::default()
                            },
                            &scope,
                        )
                        .await
                };
                tokio::pin!(execution);
                tokio::select! {
                    biased;
                    () = self.grant.cancellation.cancelled() => {
                        // The producer opted into a follow-up. Drop the wait without
                        // recording a result or allowing the claimed call to run again.
                        let session = self.grant.owner.session_id;
                        if self.state.bridged_calls.suspended(session, &retained.call.id) {
                            self.state.bridged_calls.end(session, &retained.call.id);
                            return Ok(ManagedToolOutcome::Uncertain);
                        }
                        retained.cancellation.close();
                        let _ = scope.control().begin_cancellation();
                        // Keep polling until physical settlement; never turn cancellation into replay.
                        let _ = execution.await;
                    }
                    result = &mut execution => { let _ = result; }
                }
            }
        }
        if claimed.get().is_some() {
            self.close_exchanges(&retained.call.id).await;
        }
        bridge_stage("invoke_runtime_done");
        let outcome = self.unless_claimed(&retained, outcome.into_inner()).await;
        Ok(attempt_outcome(
            outcome,
            refused.get(),
            retained.cancellation.is_cancelled(),
        ))
    }
}

/// The answer to a call that this attempt did not run. Only when no attempt claimed it, under
/// whatever grant or preparation, is it certain that nothing was started.
async fn not_claimed(
    state: &ServerState,
    grant: &Grant,
    invocation_id: &str,
) -> ManagedToolOutcome {
    let claim = state
        .sessions
        .inspect_managed_tool(&grant.durable_owner, invocation_id.to_owned())
        .await;
    match claim {
        Ok(None) => ManagedToolOutcome::Rejected,
        Ok(Some(_)) | Err(_) => ManagedToolOutcome::Uncertain,
    }
}

/// The refusal for a tool this grant does not expose (unknown, filtered by exposure, the turn
/// ceiling or the agent's policy). It names only the requested tool.
fn unavailable_tool(name: &str) -> ManagedToolOutcome {
    tool_refusal(&format!(
        "Tool `{name}` is not available in this session; use a tool from the current list."
    ))
}

/// What becomes of an attempt that ended with `outcome`, where `refused` is the reason of a denial.
fn attempt_outcome(
    outcome: Option<ManagedToolOutcome>,
    refused: Option<&String>,
    cancelled: bool,
) -> ManagedToolOutcome {
    match (outcome, refused) {
        // `Rejected` is a call that was allowed and then not claimed.
        (None | Some(ManagedToolOutcome::Rejected), _) if cancelled => cancelled_call(),
        (Some(outcome), _) => outcome,
        (None, Some(reason)) => policy_refusal(reason),
        (None, None) => ManagedToolOutcome::Denied,
    }
}

/// The refusal of a call that the permissions of the agent, or who was asked, do not allow. `reason`
/// is what a Bcode turn shows the model.
fn policy_refusal(reason: &str) -> ManagedToolOutcome {
    tool_refusal(&format!("refused, and nothing was started: {reason}"))
}

/// The answer to a call that was cancelled while it waited for its turn or for an approval.
fn cancelled_call() -> ManagedToolOutcome {
    tool_refusal("cancelled before it began: nothing was started")
}

/// A tool's own preparation refusal, bounded to the contract's reason size at a character
/// boundary.
fn tool_refusal(message: &str) -> ManagedToolOutcome {
    let mut end = message
        .len()
        .min(bcode_harness_models::MAX_HARNESS_REASON_BYTES);
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    ManagedToolOutcome::Failed {
        message: message[..end].to_owned(),
    }
}

fn bounded_response(mut response: ManagedToolResponse) -> ManagedToolResponse {
    if serde_json::to_vec(&response)
        .map_or(true, |bytes| bytes.len() > MAX_MANAGED_TOOL_MESSAGE_BYTES)
    {
        // Never truncate a canonical result into a different purported result.
        response.outcome = ManagedToolOutcome::Uncertain;
    }
    response
}

fn preparation_hash(
    tool: &RegisteredTool,
    producer: &str,
    preparation: &ToolPreparationResponse,
    grant: &Grant,
) -> BridgeResult<String> {
    if serde_json::to_vec(preparation).map_err(|_| ())?.len() > MAX_MANAGED_TOOL_MESSAGE_BYTES {
        return Err(());
    }
    hash_value(&serde_json::json!({
        "tool": tool.definition, "producer": producer, "preparation": preparation,
        "ceiling": grant.ceiling, "agent": grant.agent_id,
    }))
}

fn prepared_outcome(retained: &RetainedPreparation) -> ManagedToolOutcome {
    ManagedToolOutcome::Prepared {
        invocation_id: retained.call.id.clone(),
        preparation_sha256: retained.identity.preparation_sha256.clone(),
    }
}
/// What became of a call that was claimed before. When that cannot be read, it may have run.
async fn claimed_outcome(state: &ServerState, identity: ManagedToolIdentity) -> ManagedToolOutcome {
    let claim = state.sessions.claim_managed_tool(identity).await;
    claim.map_or(ManagedToolOutcome::Uncertain, claim_outcome)
}

fn claim_outcome(outcome: ManagedToolClaimOutcome) -> ManagedToolOutcome {
    match outcome {
        ManagedToolClaimOutcome::Recorded { result, .. } => serde_json::to_value(result)
            .map_or(ManagedToolOutcome::Uncertain, |result| {
                ManagedToolOutcome::Recorded { result }
            }),
        ManagedToolClaimOutcome::Uncertain(_) | ManagedToolClaimOutcome::New(_) => {
            ManagedToolOutcome::Uncertain
        }
    }
}

struct PinnedInvoker<'a> {
    state: &'a Arc<ServerState>,
    grant: &'a Arc<Grant>,
    retained: &'a RetainedPreparation,
    outcome: &'a Mutex<Option<ManagedToolOutcome>>,
    /// Set once this attempt, and no other one, runs the call.
    claimed: &'a std::sync::OnceLock<()>,
}
impl PinnedInvoker<'_> {
    fn matches_preparation(
        &self,
        tool: &RegisteredTool,
        invocation: &PreparedToolInvocation,
    ) -> bool {
        tool == &self.retained.tool
            && invocation.preparation == self.retained.preparation
            && invocation.invocation.invocation_id == self.retained.call.id
            && invocation.invocation.tool_name == self.retained.call.name
            && invocation.invocation.arguments == self.retained.call.arguments
    }

    async fn record_result(
        &self,
        result: &ToolInvocationResponse,
        claim_sequence: u64,
    ) -> Result<(), RuntimeError> {
        let record = bcode_session_models::ToolInvocationResultRecord {
            invocation_id: self.retained.call.id.clone(),
            model_output: result.output.clone(),
            is_error: result.is_error,
            content: session_tool_result_content(&result.content),
            presentation: None,
            result: result.result.clone().map(service_tool_result_to_session),
        };
        self.state
            .sessions
            .complete_managed_tool(
                self.retained.identity.clone(),
                claim_sequence,
                record.clone(),
            )
            .await
            .map_err(|_| RuntimeError::Cancelled)?;
        *self.outcome.lock().await = Some(ManagedToolOutcome::Recorded {
            result: serde_json::to_value(record).map_err(|_| RuntimeError::Cancelled)?,
        });
        Ok(())
    }
}

impl ToolInvoker for PinnedInvoker<'_> {
    fn prepare_tool<'a>(
        &'a self,
        tool: &'a RegisteredTool,
        request: &'a ToolPreparationRequest,
        scope: &'a PreparationScope,
    ) -> RuntimeFuture<'a, ToolPreparationResponse> {
        Box::pin(async move {
            if !scope.accepts_work()
                || tool != &self.retained.tool
                || request.invocation.invocation_id != self.retained.call.id
                || request.invocation.tool_name != self.retained.call.name
                || request.invocation.arguments != self.retained.call.arguments
            {
                return Err(RuntimeError::Cancelled);
            }
            Ok(self.retained.preparation.clone())
        })
    }
    fn invoke_tool<'a>(
        &'a self,
        tool: &'a RegisteredTool,
        invocation: &'a PreparedToolInvocation,
        scope: &'a InvocationScope,
    ) -> RuntimeFuture<'a, ToolInvocationResponse> {
        Box::pin(async move {
            // This is after the ordinary coordinator's approval and before canonical claim/start.
            *self.outcome.lock().await = Some(ManagedToolOutcome::Rejected);
            bridge_stage("pinned_authority_start");
            let authority = self
                .grant
                .check(self.state)
                .await
                .map_err(|()| RuntimeError::Cancelled)?;
            bridge_stage("pinned_authority_done");
            if !self.matches_preparation(tool, invocation)
                || !scope.accepts_work()
                || self.retained.cancellation.is_cancelled()
            {
                return Err(RuntimeError::Cancelled);
            }
            let claimed = self
                .state
                .sessions
                .claim_managed_tool(self.retained.identity.clone())
                .await
                .map_err(|_| RuntimeError::Cancelled)?;
            bridge_stage("pinned_claim_start");
            let claim = match claimed {
                ManagedToolClaimOutcome::New(claim) => claim,
                other => {
                    *self.outcome.lock().await = Some(claim_outcome(other));
                    return Err(RuntimeError::Cancelled);
                }
            };
            self.state.bridged_calls.begin(
                self.grant.owner.session_id,
                &self.retained.call.id,
                self.grant.owner.generation,
                self.grant.ceiling.interaction_route.clone(),
            );
            let _ = self.claimed.set(());
            // Any failure from here leaves uncertainty, never an unclaimed retry opportunity.
            *self.outcome.lock().await = Some(ManagedToolOutcome::Uncertain);
            self.state
                .sessions
                .append_tool_call_requested(
                    self.grant.owner.session_id,
                    AppendToolCallRequestedInput {
                        tool_call_id: self.retained.call.id.clone(),
                        tool_name: self.retained.call.name.clone(),
                        arguments_json: serde_json::to_string(&self.retained.call.arguments)
                            .map_err(|_| RuntimeError::Cancelled)?,
                        producer_plugin_id: Some(self.retained.identity.producer_plugin_id.clone()),
                        working_directory: Some(self.grant.working_directory.clone()),
                    },
                )
                .await
                .map_err(|_| RuntimeError::Cancelled)?;
            bridge_stage("pinned_claim_done");
            let current_registration = registered_server_tool(self.state, &self.retained.call.name)
                .await
                .map_err(|_| RuntimeError::Cancelled)?;
            if current_registration != self.retained.tool {
                return Err(RuntimeError::Cancelled);
            }
            bridge_stage("pinned_final_authority_start");
            let final_authority = self
                .grant
                .check(self.state)
                .await
                .map_err(|()| RuntimeError::Cancelled)?;
            if self.retained.cancellation.is_cancelled() || !scope.accepts_work() {
                return Err(RuntimeError::Cancelled);
            }
            bridge_stage("pinned_start_start");
            self.state
                .sessions
                .start_managed_tool(self.retained.identity.clone(), claim.claim_sequence)
                .await
                .map_err(|_| RuntimeError::Cancelled)?;
            bridge_stage("pinned_start_done");
            let mut invoker = ServerToolInvoker::new(
                self.state,
                self.grant.owner.session_id,
                &self.retained.cancellation,
            )
            .with_invocation_provenance(self.grant.provenance());
            invoker.record_dispatch_start = false;
            invoker.persist_lifecycle = false;
            bridge_stage("pinned_dispatch_start");
            let result = invoke_server_registered_tool(&invoker, tool, invocation, scope).await?;
            bridge_stage("pinned_dispatch_done");
            drop(invoker);
            if scope.settlement_unresolved() {
                return Err(RuntimeError::Cancelled);
            }
            bridge_stage("pinned_result_start");
            self.record_result(&result, claim.claim_sequence).await?;
            bridge_stage("pinned_result_done");
            drop(final_authority);
            drop(authority);
            Ok(result)
        })
    }
}

#[cfg(test)]
mod tests;
