//! Admitted plugin model-host adapter. This module owns provider routing and process-local
//! lifecycle retention, not OIDC, subscriptions, or caller policy interpretation.
use super::*;
use bcode_model::host_operation::contract::client;
use bcode_model::host_operation::{self as wire, TypedServiceEndpoint};
use bcode_plugin_sdk::{NestedCall, ServiceOutcome};
#[cfg(target_os = "linux")]
use bcode_provider_auth::operations::AuthRequestCustody;
use serde::Deserialize;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

/// Explicit admission for one integration and one administrator-selected model profile.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Admission {
    /// Canonical enabled plugin owner admitted to this capability.
    pub allowed_plugin_id: String,
    /// Fixed configured profile; request payloads cannot override it.
    pub model_profile: String,
    /// Operator confirmation that the selected account supports this use.
    pub supported_account_use: bool,
    /// Maximum retained turns, including idempotency tombstones.
    pub max_turns: usize,
    /// Maximum scope lifetime in seconds (default 900, hard maximum 900).
    #[serde(default = "default_scope_seconds")]
    pub max_scope_seconds: u64,
    /// Optional retained Linux age custody. No fallback to native/ambient custody.
    #[serde(default)]
    pub custody: Option<CustodyConfig>,
}

/// Non-secret retained custody locators, owned by host administration.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustodyConfig {
    /// Registered auth provider identity, checked against the fixed model's plugin owner.
    #[cfg(target_os = "linux")]
    pub provider_id: String,
    /// Existing exclusively owned custody directory.
    #[cfg(target_os = "linux")]
    pub directory: PathBuf,
    /// Owner-only age identity file, never delivered to plugins.
    #[cfg(target_os = "linux")]
    pub identity_file: PathBuf,
    /// Preserve configured locators solely to reject custody on unsupported platforms.
    #[cfg(not(target_os = "linux"))]
    #[serde(flatten)]
    _unsupported: BTreeMap<String, serde_json::Value>,
}

struct PreparedAuth {
    context: bcode_model::ProviderRequestContext,
    request_custody: Option<Arc<dyn bcode_provider_auth::operations::AuthRequestCustody>>,
    credential_custody: Option<Arc<dyn bcode_provider_auth::operations::AuthCredentialCustody>>,
}

struct PreparedTurn {
    request: ModelTurnRequest,
    route: String,
    credential_custody: Option<Arc<dyn bcode_provider_auth::operations::AuthCredentialCustody>>,
}

struct Turn {
    caller: String,
    invocation: String,
    scope: String,
    expires_at: u64,
    request: wire::StartRequest,
    structured_output: Option<bcode_model::StructuredOutputRequest>,
    cancel: AtomicBool,
    inner: Mutex<TurnState>,
}

#[derive(Default)]
struct TurnState {
    events: VecDeque<wire::SequencedEvent>,
    bytes: usize,
    sequence: u64,
    terminal: bool,
    cleaned: bool,
    completed: bool,
    failure: Option<&'static str>,
}

/// Daemon-owned, bounded lifecycle store. Construct once and share across bridge calls.
pub struct ModelHostOperations {
    config: bcode_config::BcodeConfig,
    admission: Admission,
    turns: Mutex<BTreeMap<String, Arc<Turn>>>,
    stopping: AtomicBool,
    server: OnceLock<Weak<ServerState>>,
    #[cfg(target_os = "linux")]
    custody: StdMutex<Option<Arc<bcode_provider_auth::operations::RetainedAuthRequestCustody>>>,
}

impl std::fmt::Debug for ModelHostOperations {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ModelHostOperations")
            .finish_non_exhaustive()
    }
}

const fn default_scope_seconds() -> u64 {
    900
}

const MAX_EVENTS: usize = 256;
const MAX_EVENT_BYTES: usize = 262_144;
const RETENTION_SECONDS: u64 = 60;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs())
}

/// The contract operation a call names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operation {
    Admission,
    RecoveryIdentity,
    RecoveryIdentityParts,
    Start,
    StartStructured,
    Poll,
    Cancel,
    Finish,
}

impl Operation {
    fn named(operation: &str) -> Option<Self> {
        use wire::contract as c;
        [
            (c::OP_ADMISSION, Self::Admission),
            (c::OP_RECOVERY_IDENTITY, Self::RecoveryIdentity),
            (c::OP_RECOVERY_IDENTITY_PARTS, Self::RecoveryIdentityParts),
            (c::OP_START_TURN, Self::Start),
            (c::OP_START_STRUCTURED_TURN, Self::StartStructured),
            (c::OP_POLL_TURN_EVENTS, Self::Poll),
            (c::OP_CANCEL_TURN, Self::Cancel),
            (c::OP_FINISH_TURN, Self::Finish),
        ]
        .into_iter()
        .find_map(|(name, value)| (name.as_str() == operation).then_some(value))
    }
}

fn failed(code: &str) -> ServiceOutcome {
    ServiceOutcome::failed(
        code,
        "model host operation was not admitted or could not complete",
    )
}

/// The answer of a call of `E`.
fn answered<E: TypedServiceEndpoint>(result: Result<E::Response, &'static str>) -> ServiceOutcome
where
    E::Response: serde::Serialize,
{
    match result {
        Ok(response) => ServiceOutcome::answer::<E>(&response),
        Err(code) => failed(code),
    }
}

/// The JSON of the request of a call of `E`, which the public-content checks read.
fn request_json<E: TypedServiceEndpoint>(call: &NestedCall) -> Option<serde_json::Value>
where
    E::Request: serde::Serialize + serde::de::DeserializeOwned,
{
    serde_json::to_value(call.read::<E>()?).ok()
}

impl ModelHostOperations {
    /// Construct a bounded adapter using the same configuration used for auth materialization.
    #[must_use]
    pub fn new(config: bcode_config::BcodeConfig, admission: Admission) -> Self {
        Self {
            config,
            admission,
            turns: Mutex::new(BTreeMap::new()),
            stopping: AtomicBool::new(false),
            server: OnceLock::new(),
            #[cfg(target_os = "linux")]
            custody: StdMutex::new(None),
        }
    }

    /// Bind the daemon after its Arc is constructed, without retaining the daemon.
    pub fn bind_server(&self, state: &Arc<ServerState>) {
        let _ = self.server.set(Arc::downgrade(state));
    }

    /// Read opt-in admission from existing plugin configuration; malformed/missing disables it.
    #[must_use]
    pub fn from_config(config: &bcode_config::BcodeConfig) -> Self {
        let mut configured = config
            .plugins
            .config
            .iter()
            .filter_map(|(owner, table)| table.get("model_host").map(|value| (owner, value)));
        let candidate = configured.next().and_then(|(owner, value)| {
            let admission = value.clone().try_into::<Admission>().ok()?;
            // The historical broker bucket remains supported; new declarations belong to
            // their admitted owner. Multiple fixed-model hosts require a future typed registry.
            (owner == &admission.allowed_plugin_id || owner == "bcode.auth-broker")
                .then_some(admission)
        });
        let admission = candidate
            .filter(|_| configured.next().is_none())
            .unwrap_or(Admission {
                allowed_plugin_id: String::new(),
                model_profile: String::new(),
                supported_account_use: false,
                max_turns: 0,
                max_scope_seconds: 0,
                custody: None,
            });
        Self::new(config.clone(), admission)
    }

    /// Whether this explicit caller may own a global model-host bridge.
    #[must_use]
    pub fn admits(&self, caller: &str) -> bool {
        self.admission.supported_account_use
            && self.admission.allowed_plugin_id == caller
            && !self.admission.model_profile.is_empty()
            && self.admission.model_profile.len() <= 128
            && (1..=1024).contains(&self.admission.max_turns)
            && (1..=900).contains(&self.admission.max_scope_seconds)
            && self
                .config
                .resolved_model_profile(&self.admission.model_profile)
                .is_some()
            && !self.stopping.load(Ordering::Acquire)
    }

    /// Answer one call. `caller` and `invocation` MUST be the plugin and the invocation the
    /// host admitted, never what the call says.
    pub async fn dispatch(
        self: Arc<Self>,
        caller: &str,
        invocation: &str,
        call: &NestedCall,
    ) -> ServiceOutcome {
        if call.interface_id != wire::contract::INTERFACE_ID_STR {
            return ServiceOutcome::Unsupported;
        }
        if caller != self.admission.allowed_plugin_id
            || !self.admission.supported_account_use
            || self.admission.model_profile.is_empty()
            || self.admission.model_profile.len() > 128
            || !(1..=1024).contains(&self.admission.max_turns)
            || !(1..=900).contains(&self.admission.max_scope_seconds)
        {
            return failed("model_host_not_admitted");
        }
        let Some(operation) = Operation::named(&call.operation) else {
            return ServiceOutcome::Unsupported;
        };
        if matches!(
            operation,
            Operation::Admission
                | Operation::RecoveryIdentity
                | Operation::RecoveryIdentityParts
                | Operation::Start
                | Operation::StartStructured
        ) && !self.admits(caller)
        {
            return failed("model_host_not_admitted");
        }
        match operation {
            Operation::Admission => {
                answered::<client::AdmissionEndpoint>(Ok(wire::ModelHostAck {}))
            }
            Operation::RecoveryIdentity => {
                answered::<client::RecoveryIdentityEndpoint>(self.recovery_identity())
            }
            Operation::RecoveryIdentityParts => {
                answered::<client::RecoveryIdentityPartsEndpoint>(self.recovery_identity_parts())
            }
            Operation::Start => answered::<client::StartTurnEndpoint>(
                self.start_text(caller, invocation, call).await,
            ),
            Operation::StartStructured => answered::<client::StartStructuredTurnEndpoint>(
                self.start_structured(caller, invocation, call).await,
            ),
            Operation::Poll => {
                let Some(input) = call.read::<client::PollTurnEventsEndpoint>() else {
                    return failed("invalid_request");
                };
                answered::<client::PollTurnEventsEndpoint>(
                    self.poll(caller, invocation, input.request).await,
                )
            }
            Operation::Cancel => {
                let Some(input) = call.read::<client::CancelTurnEndpoint>() else {
                    return failed("invalid_request");
                };
                answered::<client::CancelTurnEndpoint>(
                    self.cancel(caller, invocation, &input.request)
                        .await
                        .map(|_| wire::ModelHostAck {}),
                )
            }
            Operation::Finish => {
                let Some(input) = call.read::<client::FinishTurnEndpoint>() else {
                    return failed("invalid_request");
                };
                answered::<client::FinishTurnEndpoint>(
                    self.finish(caller, invocation, &input.request).await,
                )
            }
        }
    }

    fn server(&self) -> Result<Arc<ServerState>, &'static str> {
        self.server
            .get()
            .and_then(Weak::upgrade)
            .ok_or("model_host_unavailable")
    }

    async fn start_text(
        self: Arc<Self>,
        caller: &str,
        invocation: &str,
        call: &NestedCall,
    ) -> Result<wire::StartResponse, &'static str> {
        let input = request_json::<client::StartTurnEndpoint>(call)
            .and_then(|request| wire::decode_start_turn(request).ok())
            .ok_or("invalid_request")?;
        let state = self.server()?;
        self.start(state, caller, invocation, input, None).await
    }

    async fn start_structured(
        self: Arc<Self>,
        caller: &str,
        invocation: &str,
        call: &NestedCall,
    ) -> Result<wire::StartResponse, &'static str> {
        let input = request_json::<client::StartStructuredTurnEndpoint>(call)
            .ok_or("structured_decode_rejected")
            .and_then(decode_structured_start)?;
        let state = self.server()?;
        let output = input.output;
        let text = wire::StartRequest {
            scope_id: input.scope_id,
            expires_at: input.expires_at,
            request_id: input.request_id,
            messages: input.messages,
            tools: Vec::new(),
            tool_call_policy: bcode_model::ToolCallRequestPolicy::default(),
            tool_schema_mode: None,
            max_output_tokens: input.max_output_tokens,
        };
        self.start(state, caller, invocation, text, Some(output))
            .await
    }

    async fn cancel(
        &self,
        caller: &str,
        invocation: &str,
        input: &wire::TurnRequest,
    ) -> Result<Arc<Turn>, &'static str> {
        let turn = self
            .owned(caller, invocation, &input.scope_id, &input.turn_id)
            .await
            .ok_or("turn_unavailable")?;
        turn.cancel.store(true, Ordering::Release);
        Ok(turn)
    }

    async fn finish(
        &self,
        caller: &str,
        invocation: &str,
        input: &wire::TurnRequest,
    ) -> Result<wire::ModelHostAck, &'static str> {
        let turn = self.cancel(caller, invocation, input).await?;
        let cleaned = turn.inner.lock().await.cleaned;
        cleaned
            .then_some(wire::ModelHostAck {})
            .ok_or("cleanup_pending")
    }

    /// Identify what the admitted profile selects; see
    /// [`bcode_config::BcodeConfig::model_identity`].
    fn model_identity(&self) -> Result<bcode_config::ModelIdentity, &'static str> {
        let Some(selection) = self
            .config
            .resolved_model_profile(&self.admission.model_profile)
        else {
            return Err("model_profile_missing");
        };
        self.config
            .model_identity(&selection)
            .map_err(|_| "model_host_identity_unavailable")
    }

    fn recovery_identity(&self) -> Result<wire::RecoveryIdentity, &'static str> {
        Ok(wire::RecoveryIdentity {
            version: 1,
            identity: self.model_identity()?.hash,
        })
    }

    /// Name the parts of the recovery identity, so that an integration can tell what changed.
    fn recovery_identity_parts(&self) -> Result<wire::RecoveryIdentityParts, &'static str> {
        Ok(wire::RecoveryIdentityParts {
            parts: self.model_identity()?.parts,
        })
    }

    async fn start(
        self: Arc<Self>,
        state: Arc<ServerState>,
        caller: &str,
        invocation: &str,
        input: wire::StartRequest,
        structured_output: Option<bcode_model::StructuredOutputRequest>,
    ) -> Result<wire::StartResponse, &'static str> {
        let valid = valid_start_envelope(&input, &self.admission, now())
            && (structured_output.is_some() || valid_start(&input, &self.admission, now()));
        if self.stopping.load(Ordering::Acquire) || !valid {
            tracing::warn!(
                stage = "start_envelope",
                scope_id_valid = bounded_scope_id(&input.scope_id),
                request_id_valid = bounded_scope_id(&input.request_id),
                expires_in_seconds = input.expires_at.saturating_sub(now()),
                max_scope_seconds = self.admission.max_scope_seconds,
                "model host request rejected"
            );
            return Err("start_envelope_rejected");
        }
        let mut turns = self.turns.lock().await;
        // Serialize shutdown admission with reservation. An invocation that waited for
        // this lock must not spawn work after shutdown took its worker snapshot.
        if self.stopping.load(Ordering::Acquire) {
            return Err("model_host_stopping");
        }
        for (id, turn) in turns.iter() {
            if let Some(result) = reserve_match(turn, caller, invocation, &input) {
                return match result {
                    Ok(()) if turn.structured_output != structured_output => {
                        Err("request_conflict")
                    }
                    Ok(()) => Ok(wire::StartResponse {
                        turn_id: id.clone(),
                    }),
                    Err(code) => Err(code),
                };
            }
        }
        if turns.len() >= self.admission.max_turns {
            return Err("capacity_exhausted");
        }
        let id = uuid::Uuid::new_v4().to_string();
        let turn = Arc::new(Turn {
            caller: caller.to_owned(),
            invocation: invocation.to_owned(),
            scope: input.scope_id.clone(),
            expires_at: input.expires_at,
            request: input,
            structured_output,
            cancel: AtomicBool::new(false),
            inner: Mutex::new(TurnState::default()),
        });
        turns.insert(id.clone(), Arc::clone(&turn));
        drop(turns);
        let host = Arc::clone(&self);
        let task_id = id.clone();
        // Reservation is committed before any provider work. Disconnects cannot replay start.
        tokio::spawn(async move {
            Box::pin(host.run(state, &task_id, turn)).await;
        });
        Ok(wire::StartResponse { turn_id: id })
    }

    async fn owned(
        &self,
        caller: &str,
        invocation: &str,
        scope: &str,
        id: &str,
    ) -> Option<Arc<Turn>> {
        self.turns
            .lock()
            .await
            .get(id)
            .filter(|turn| owned_by(turn, caller, invocation, scope, now()))
            .cloned()
    }

    async fn poll(
        &self,
        caller: &str,
        invocation: &str,
        input: wire::PollRequest,
    ) -> Result<wire::PollResponse, &'static str> {
        let turn = self
            .owned(caller, invocation, &input.scope_id, &input.turn_id)
            .await
            .ok_or("turn_unavailable")?;
        let inner = turn.inner.lock().await;
        if let Some(code) = inner.failure {
            return Err(code);
        }
        if input.after_sequence > inner.sequence
            || inner
                .events
                .front()
                .is_some_and(|event| input.after_sequence.saturating_add(1) < event.sequence)
        {
            return Err("cursor_gap");
        }
        let events: Vec<_> = inner
            .events
            .iter()
            .filter(|event| event.sequence > input.after_sequence)
            .take(64)
            .cloned()
            .collect();
        let next_sequence = events
            .last()
            .map_or(input.after_sequence, |event| event.sequence);
        Ok(wire::PollResponse {
            events,
            next_sequence,
            terminal: inner.terminal && next_sequence == inner.sequence,
        })
    }

    async fn run(&self, state: Arc<ServerState>, id: &str, turn: Arc<Turn>) {
        let result = Box::pin(self.run_provider(&state, id, &turn)).await;
        let mut inner = turn.inner.lock().await;
        if let Err(code) = result {
            if code == "turn_cancelled" {
                retain_event(&mut inner, bcode_model::ProviderTurnEvent::Cancelled);
            } else {
                inner.failure = Some(code);
            }
        }
        inner.terminal = true;
        inner.completed = true;
        // A failed finish is retained as unresolved rather than evicted or retried as a start.
        if !matches!(
            inner.failure,
            Some("cleanup_failed" | "start_failed_no_retry")
        ) {
            inner.cleaned = true;
        }
    }

    #[cfg(target_os = "linux")]
    fn retained_custody(
        &self,
        state: &ServerState,
        selection: &bcode_config::ResolvedModelSelection,
    ) -> Result<
        Option<Arc<bcode_provider_auth::operations::RetainedAuthRequestCustody>>,
        &'static str,
    > {
        let Some(config) = &self.admission.custody else {
            return Ok(None);
        };
        let mut retained = self.custody.lock().map_err(|_| "custody_unavailable")?;
        if let Some(custody) = retained.as_ref() {
            return Ok(Some(Arc::clone(custody)));
        }
        if selection.auth_pool.is_some() {
            return Err("custody_pool_unsupported");
        }
        let owner = selection
            .provider_plugin_id
            .as_deref()
            .ok_or("custody_owner_missing")?;
        let profile = selection
            .auth_profile
            .as_deref()
            .ok_or("custody_profile_missing")?;
        let provider = state
            .plugins
            .auth_provider(&config.provider_id)
            .ok_or("custody_provider_missing")?;
        if provider.plugin_id != owner {
            return Err("custody_owner_mismatch");
        }
        let runtime = bcode_config::try_load_runtime_auth_subscriptions()
            .map_err(|_| "custody_profile_missing")?;
        let resolved = bcode_provider_auth::resolve_auth_provider_profile(
            &self.config,
            &provider.contribution.provider_id,
            owner,
            Some(profile),
            &runtime,
        )
        .map_err(|_| "custody_profile_missing")?;
        if resolved.profile.backend != "sshenv" {
            return Err("custody_backend_unsupported");
        }
        if bcode_provider_auth::security::device_seal_options_for_auth_profile(&resolved.profile)
            .policy
            != bcode_provider_auth::security::AuthDeviceSealPolicy::Off
        {
            return Err("custody_device_policy_unsupported");
        }
        let method = provider
            .contribution
            .methods
            .iter()
            .find(|method| Some(method.method_id()) == resolved.profile.scheme.as_deref())
            .cloned()
            .ok_or("custody_method_missing")?;
        let identity = read_identity(&config.identity_file)?;
        let storage =
            bcode_provider_auth::custody_storage::CredentialCustodyStorage::open(&config.directory)
                .map_err(|_| "custody_unavailable")?;
        let custody = bcode_provider_auth::operations::RetainedAuthRequestCustody::new(
            storage,
            resolved,
            &provider.contribution.provider_id,
            owner,
            method,
            vec![identity],
            None,
        )
        .map_err(|_| "custody_unavailable")?
        .key_source(Arc::new(FreshCustodyKey));
        let custody = Arc::new(custody);
        *retained = Some(Arc::clone(&custody));
        drop(retained);
        Ok(Some(custody))
    }

    fn prepare_auth(
        &self,
        state: &ServerState,
        selection: &bcode_config::ResolvedModelSelection,
    ) -> Result<PreparedAuth, &'static str> {
        if selection.external_auth_binding.is_some() {
            if self.admission.custody.is_some() {
                return Err("auth_unavailable");
            }
            // Carry only the recipe through model discovery; dispatch revalidates consent,
            // destination and fresh credential bytes after authoritative model resolution.
            return Ok(PreparedAuth {
                context: bcode_provider_auth::external_auth::recipe(selection),
                request_custody: None,
                credential_custody: None,
            });
        }
        #[cfg(target_os = "linux")]
        if let Some(custody) = self.retained_custody(state, selection)? {
            let runtime = bcode_config::try_load_runtime_auth_subscriptions()
                .map_err(|_| "auth_unavailable")?;
            let mut context = bcode_provider_auth::resolve_provider_request_context_with_resolver(
                bcode_provider_auth::ProviderRequestContextResolution {
                    config: &self.config,
                    selection: selection.clone(),
                },
                &runtime,
                |_, _| bcode_provider_auth::ResolvedProviderAuth::default(),
            );
            let owner = selection
                .provider_plugin_id
                .as_deref()
                .ok_or("model_profile_incomplete")?;
            let material = custody
                .materialize(owner, &context)
                .map_err(|_| "custody_materialization_failed")?;
            context.auth = Some(material.auth);
            context.env = material.env;
            let request_custody: Arc<dyn bcode_provider_auth::operations::AuthRequestCustody> =
                Arc::<bcode_provider_auth::operations::RetainedAuthRequestCustody>::clone(&custody);
            return Ok(PreparedAuth {
                context,
                request_custody: Some(request_custody),
                credential_custody: Some(custody),
            });
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = state;
            if self.admission.custody.is_some() {
                return Err("custody_platform_unsupported");
            }
        }
        let context = bcode_provider_auth::try_resolve_provider_request_context(
            bcode_provider_auth::ProviderRequestContextResolution {
                config: &self.config,
                selection: selection.clone(),
            },
        )
        .map_err(|_| "auth_unavailable")?;
        Ok(PreparedAuth {
            context,
            request_custody: None,
            credential_custody: None,
        })
    }

    async fn prepare_turn(
        &self,
        state: &ServerState,
        id: &str,
        turn: &Turn,
    ) -> Result<PreparedTurn, &'static str> {
        let selection = self
            .config
            .resolved_model_profile(&self.admission.model_profile)
            .ok_or("model_profile_missing")?;
        let requested_model = selection
            .model_id
            .as_deref()
            .filter(|value| !value.is_empty())
            .ok_or("model_profile_incomplete")?;
        let requested_provider = selection
            .provider_plugin_id
            .as_deref()
            .ok_or("model_profile_incomplete")?;
        let PreparedAuth {
            context,
            request_custody,
            credential_custody,
        } = self.prepare_auth(state, &selection)?;
        let target = tokio::time::timeout(
            Duration::from_secs(30),
            Box::pin(resolve_model_request_target(
                state,
                ModelRequestTargetInput {
                    session_id: None,
                    provider_plugin_id: Some(requested_provider),
                    selected_model_id: Some(requested_model),
                    provider_context: &context,
                    native_default: false,
                },
            )),
        )
        .await
        .map_err(|_| "model_unavailable")?
        .map_err(|_| "model_unavailable")?;
        drop(context);
        if target.model_id != requested_model
            || target.provider_plugin_id.as_deref() != Some(requested_provider)
        {
            return Err("fixed_model_resolution_mismatch");
        }
        if turn.cancel.load(Ordering::Acquire) || turn.expires_at <= now() {
            return Err("turn_cancelled");
        }
        let max_output_tokens = target
            .effective_max_output_tokens(&target.provider_context)
            .unwrap_or(4096);
        let mut provider_context = target.provider_context;
        if let Some(custody) = request_custody {
            // Rematerialize after discovery using the same fenced owner, never an earlier snapshot.
            let material = custody
                .materialize(requested_provider, &provider_context)
                .map_err(|_| "custody_materialization_failed")?;
            provider_context.auth = Some(material.auth);
            provider_context.env = material.env;
        }
        let mut request = build_turn_request(
            id,
            &turn.request,
            target.model_id,
            provider_context,
            max_output_tokens,
        );
        super::apply_auxiliary_prompt_cache(&mut request, &state.startup_config, &target.cache);
        request
            .structured_output
            .clone_from(&turn.structured_output);
        if let Some(output) = &request.structured_output {
            jsonschema::validator_for(&output.schema).map_err(|_| "invalid_output_schema")?;
        }
        let route = target.provider_plugin_id.ok_or("provider_unavailable")?;
        Box::pin(validate_tool_capabilities(state, &request, &route)).await?;
        for tool in &request.tools {
            jsonschema::validator_for(&tool.input_schema).map_err(|_| "invalid_tool_schema")?;
        }
        Ok(PreparedTurn {
            request,
            route,
            credential_custody,
        })
    }

    async fn run_provider(
        &self,
        state: &ServerState,
        id: &str,
        turn: &Turn,
    ) -> Result<(), &'static str> {
        let PreparedTurn {
            request,
            route,
            credential_custody,
        } = self.prepare_turn(state, id, turn).await?;
        // Resolution/authentication can await services. Do not start provider work
        // when the lease or owning invocation ended during preparation.
        if turn.cancel.load(Ordering::Acquire) || turn.expires_at <= now() {
            retain_event(
                &mut *turn.inner.lock().await,
                bcode_model::ProviderTurnEvent::Cancelled,
            );
            return Ok(());
        }
        let scope = PluginInvocationScope::Global;
        let mut attempt = 0_u32;
        loop {
            if turn.cancel.load(Ordering::Acquire) || turn.expires_at <= now() {
                return Ok(());
            }
            let Some(error) = stream_provider_turn(
                turn,
                tokio::time::timeout(
                    Duration::from_mins(1),
                    invoke_model_provider_run_turn_with_custody(
                        state,
                        Some(route.clone()),
                        &request,
                        scope.clone(),
                        &self.config,
                        credential_custody.clone(),
                    ),
                )
                .await
                .map_err(|_| "start_failed_no_retry")?
                .map_err(|_| "start_failed_no_retry")?,
            )
            .await?
            else {
                return Ok(());
            };
            attempt = attempt.saturating_add(1);
            let delay = bcode_model_provider_runtime::normalized_retry_delay(
                &error,
                attempt,
                3,
                Duration::from_secs(1),
                Duration::from_secs(30),
                SystemTime::now(),
            );
            let Some(delay) = delay else {
                retain_event(
                    &mut *turn.inner.lock().await,
                    bcode_model::ProviderTurnEvent::Error { error },
                );
                return Ok(());
            };
            let until = tokio::time::Instant::now() + delay;
            while tokio::time::Instant::now() < until {
                if turn.cancel.load(Ordering::Acquire) || turn.expires_at <= now() {
                    retain_event(
                        &mut *turn.inner.lock().await,
                        bcode_model::ProviderTurnEvent::Cancelled,
                    );
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
    }

    /// Signal cleanup when an owning service invocation ends. Invoke even on disconnect/failure.
    pub async fn cancel_owner(&self, caller: &str, invocation: &str) {
        for turn in self.turns.lock().await.values() {
            if turn.caller == caller && turn.invocation == invocation {
                turn.cancel.store(true, Ordering::Release);
            }
        }
    }

    /// Signal expired turns and prune only cleaned, expired idempotency records.
    pub async fn reap(&self) {
        let mut turns = self.turns.lock().await;
        let time = now();
        let mut remove = Vec::new();
        for (id, turn) in turns.iter() {
            if turn.expires_at <= time {
                turn.cancel.store(true, Ordering::Release);
                if time > turn.expires_at.saturating_add(RETENTION_SECONDS)
                    && turn.inner.lock().await.cleaned
                {
                    remove.push(id.clone());
                }
            }
        }
        for id in remove {
            turns.remove(&id);
        }
    }

    /// Stop admission and signal cleanup of every retained turn. Must run before runtime teardown.
    pub async fn shutdown(&self) {
        self.stopping.store(true, Ordering::Release);
        let turns: Vec<_> = self.turns.lock().await.values().cloned().collect();
        for turn in &turns {
            turn.cancel.store(true, Ordering::Release);
        }
        loop {
            let mut pending = false;
            for turn in &turns {
                let inner = turn.inner.lock().await;
                if !inner.completed {
                    pending = true;
                }
            }
            if !pending {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

#[cfg(target_os = "linux")]
struct FreshCustodyKey;

#[cfg(target_os = "linux")]
impl bcode_provider_auth::operations::AuthCustodyKeySource for FreshCustodyKey {
    fn generate(
        &self,
    ) -> Result<zeroize::Zeroizing<[u8; 32]>, bcode_provider_auth::lifecycle::AuthVaultLifecycleError>
    {
        Ok(zeroize::Zeroizing::new(
            *sshenv_vault::crypto::generate_data_key(),
        ))
    }
}

#[cfg(target_os = "linux")]
fn read_identity(path: &std::path::Path) -> Result<zeroize::Zeroizing<String>, &'static str> {
    use std::io::Read as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    if !path.is_absolute() {
        return Err("custody_identity_unavailable");
    }
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|_| "custody_identity_unavailable")?;
    let metadata = file
        .metadata()
        .map_err(|_| "custody_identity_unavailable")?;
    // SAFETY: geteuid has no preconditions.
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
        || metadata.len() > 8192
    {
        return Err("custody_identity_unavailable");
    }
    let mut identity = zeroize::Zeroizing::new(String::new());
    std::io::Read::by_ref(&mut file)
        .take(8193)
        .read_to_string(&mut identity)
        .map_err(|_| "custody_identity_unavailable")?;
    if identity.len() > 8192 {
        return Err("custody_identity_unavailable");
    }
    // One age identity only. No ambient agent, SSH key, device factor or passphrase fallback.
    let value = identity.trim();
    if !value.starts_with("AGE-SECRET-KEY-1") || value.contains('\n') || value.contains('\r') {
        return Err("custody_identity_unsupported");
    }
    Ok(zeroize::Zeroizing::new(value.to_owned()))
}

fn build_turn_request(
    id: &str,
    input: &wire::StartRequest,
    model_id: String,
    provider_context: bcode_model::ProviderRequestContext,
    max_output_tokens: u32,
) -> ModelTurnRequest {
    ModelTurnRequest {
        session_id: SessionId::new().into(),
        turn_id: id.to_owned(),
        model_id,
        provider_context,
        system_prompt: None,
        messages: input.messages.clone(),
        tools: input.tools.clone(),
        tool_call_policy: input.tool_call_policy.clone(),
        tool_schema_mode: input.tool_schema_mode,
        parameters: bcode_model::ModelParameters {
            max_output_tokens: Some(
                input
                    .max_output_tokens
                    .unwrap_or(4096)
                    .min(max_output_tokens),
            ),
            ..bcode_model::ModelParameters::default()
        },
        context_lineage: None,
        structured_output: None,
        context_management: bcode_model::ContextManagementRequest::default(),
        prompt_cache: bcode_model::PromptCacheHints::default(),
        conversation_reuse: bcode_model::ConversationReuseHints::default(),
        metadata: BTreeMap::new(),
    }
}

/// Retain the events one provider turn pushes until it ends, the lease is cancelled or expires,
/// or a retryable failure arrives before any output.
///
/// A turn that has not answered when this stops is cancelled with its call, and its release is
/// awaited: an unconfirmed release stays capacity-accounted as `cleanup_failed`.
async fn stream_provider_turn(
    turn: &Turn,
    mut invocation: bcode_plugin::StreamingServiceInvocation,
) -> Result<Option<bcode_model::ProviderError>, &'static str> {
    let mut cancelled = false;
    let mut stream_failed = false;
    let mut responded = false;
    let mut received = false;
    let mut retry_failure = None;
    let mut output_seen = false;
    loop {
        if turn.cancel.load(Ordering::Acquire) || turn.expires_at <= now() {
            cancelled = true;
            break;
        }
        let Ok(next) =
            tokio::time::timeout(Duration::from_millis(100), invocation.next_event()).await
        else {
            continue;
        };
        let payload = match next {
            Ok(StreamingServiceInvocationEvent::Event(payload)) => payload,
            Ok(StreamingServiceInvocationEvent::Response(response)) => {
                responded = true;
                let refused = response.map_or(true, |response| response.error.is_some());
                // A provider that refuses the turn before any event never started it.
                if refused && !received {
                    return Err("start_failed_no_retry");
                }
                // A turn's call ends after its terminal event; ending without one is a failure.
                stream_failed = refused || !turn.inner.lock().await.terminal;
                break;
            }
            Err(_) => {
                stream_failed = true;
                break;
            }
        };
        received = true;
        let Ok(event) = bcode_model::decode_turn_event(&payload) else {
            stream_failed = true;
            break;
        };
        let mut inner = turn.inner.lock().await;
        if let bcode_model::ProviderTurnEvent::Error { error } = &event
            && !output_seen
            && bcode_model_provider_runtime::normalized_retry_delay(
                error,
                1,
                3,
                Duration::from_secs(1),
                Duration::from_secs(30),
                SystemTime::now(),
            )
            .is_some()
        {
            retry_failure = Some(error.clone());
            break;
        }
        output_seen |= !matches!(event, bcode_model::ProviderTurnEvent::Usage { .. });
        if matches!(
            event,
            bcode_model::ProviderTurnEvent::TurnFinished { .. }
                | bcode_model::ProviderTurnEvent::Cancelled
                | bcode_model::ProviderTurnEvent::Error { .. }
        ) {
            inner.terminal = true;
        }
        if let Some(event) = project_event(event) {
            retain_event(&mut inner, event);
        }
        drop(inner);
    }
    if !responded {
        release_provider_turn(invocation).await?;
    }
    if stream_failed {
        return Err("provider_stream_failed");
    }
    if cancelled {
        let mut inner = turn.inner.lock().await;
        retain_event(&mut inner, bcode_model::ProviderTurnEvent::Cancelled);
    }
    Ok(retry_failure)
}

/// Cancel a provider turn's call and wait for the provider to release it.
async fn release_provider_turn(
    mut invocation: bcode_plugin::StreamingServiceInvocation,
) -> Result<(), &'static str> {
    match invocation.cancel_and_settle(Duration::from_secs(30)).await {
        bcode_plugin::PluginInvocationSettlement::Settled(_) => Ok(()),
        bcode_plugin::PluginInvocationSettlement::Unknown => Err("cleanup_failed"),
    }
}

fn owned_by(turn: &Turn, caller: &str, invocation: &str, scope: &str, time: u64) -> bool {
    turn.caller == caller
        && turn.invocation == invocation
        && turn.scope == scope
        && turn.expires_at > time
}

fn reserve_match(
    turn: &Turn,
    caller: &str,
    invocation: &str,
    input: &wire::StartRequest,
) -> Option<Result<(), &'static str>> {
    if turn.caller != caller || turn.scope != input.scope_id {
        return None;
    }
    if turn.invocation != invocation || turn.expires_at != input.expires_at {
        return Some(Err("scope_conflict"));
    }
    if turn.request.request_id != input.request_id {
        return None;
    }
    Some(if turn.request == *input {
        Ok(())
    } else {
        Err("request_conflict")
    })
}

fn valid_start(input: &wire::StartRequest, admission: &Admission, time: u64) -> bool {
    valid_start_envelope(input, admission, time) && input.validate_public().is_ok()
}

fn decode_structured_start(
    payload: serde_json::Value,
) -> Result<wire::StructuredStartRequest, &'static str> {
    let input = wire::decode_start_structured_turn(payload).map_err(|reason| {
        tracing::warn!(
            stage = "structured_deserialize",
            reason,
            "model host request rejected"
        );
        "structured_decode_rejected"
    })?;
    input.validate_public().map_err(|reason| {
        tracing::warn!(
            stage = "structured_validate",
            reason,
            "model host request rejected"
        );
        "structured_validation_rejected"
    })?;
    Ok(input)
}

fn bounded_scope_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
}

fn valid_start_envelope(input: &wire::StartRequest, admission: &Admission, time: u64) -> bool {
    bounded_scope_id(&input.scope_id)
        && bounded_scope_id(&input.request_id)
        && input.expires_at > time
        && input.expires_at <= time.saturating_add(admission.max_scope_seconds)
        && input
            .max_output_tokens
            .is_none_or(|tokens| (1..=16384).contains(&tokens))
}

async fn validate_tool_capabilities(
    state: &ServerState,
    request: &ModelTurnRequest,
    route: &str,
) -> Result<(), &'static str> {
    use bcode_model::{RequestedModelFeature as Feature, ToolChoice, ToolChoiceMode};
    if request.tools.is_empty()
        && request.structured_output.is_none()
        && !request.messages.iter().any(|message| {
            message
                .content
                .iter()
                .any(|block| matches!(block, bcode_model::ContentBlock::Image { .. }))
        })
    {
        return Ok(());
    }
    let negotiation = tokio::time::timeout(
        Duration::from_secs(30),
        resolve_model_feature_negotiation(
            state,
            Some(route),
            &request.model_id,
            &request.provider_context,
        ),
    )
    .await
    .map_err(|_| "tool_capabilities_unavailable")?
    .ok_or("tool_capabilities_unavailable")?;
    let choice = match &request.tool_call_policy.choice {
        ToolChoice::Auto => ToolChoiceMode::Auto,
        ToolChoice::None => ToolChoiceMode::None,
        ToolChoice::Required => ToolChoiceMode::Required,
        ToolChoice::Tool { .. } => ToolChoiceMode::Named,
    };
    let mut features = Vec::new();
    if !request.tools.is_empty() {
        features.push(Feature::ToolChoice(choice));
    }
    if let Some(output) = &request.structured_output {
        features.push(Feature::StructuredOutput(if output.strict {
            bcode_model::StructuredOutputMode::StrictJsonSchema
        } else {
            bcode_model::StructuredOutputMode::JsonSchema
        }));
    }
    if request.messages.iter().any(|message| {
        message
            .content
            .iter()
            .any(|block| matches!(block, bcode_model::ContentBlock::Image { .. }))
    }) {
        features.push(Feature::MediaInput(
            bcode_model::MediaInputFeature::UserImage,
        ));
    }
    if request.tool_call_policy.parallel == Some(true) {
        features.push(Feature::ToolChoice(ToolChoiceMode::Parallel));
    }
    if let Some(mode) = request.tool_schema_mode {
        features.push(Feature::ToolSchema(mode));
    }
    for feature in features {
        if !matches!(
            negotiation
                .provider
                .feature_support
                .negotiate(&negotiation.model.feature_support, feature,),
            bcode_model::NegotiatedFeatureSupport::Guaranteed { .. }
        ) {
            return Err(match feature {
                Feature::MediaInput(_) => "image_input_not_guaranteed",
                Feature::StructuredOutput(_) => "structured_output_not_guaranteed",
                _ => "tool_capability_not_guaranteed",
            });
        }
    }
    Ok(())
}

fn project_event(event: bcode_model::ProviderTurnEvent) -> Option<bcode_model::ProviderTurnEvent> {
    use bcode_model::{ProviderOutputEvent as Output, ProviderTurnEvent as Event};
    match event {
        Event::TurnStarted
        | Event::TextDelta { .. }
        | Event::ToolCallStarted { .. }
        | Event::ToolCallDelta { .. }
        | Event::ToolCallFinished { .. }
        | Event::Usage { .. }
        | Event::TurnFinished { .. }
        | Event::Cancelled
        | Event::Output {
            event:
                Output::TextDelta { .. }
                | Output::ToolCallStarted { .. }
                | Output::ToolCallDelta { .. }
                | Output::ToolCallFinished { .. },
            ..
        } => Some(event),
        Event::Error { error } => Some(Event::Error {
            error: bcode_model::ProviderError {
                code: "provider_turn_failed".into(),
                category: error.category,
                message: "The selected model provider could not complete the turn.".into(),
                retryable: error.retryable,
                provider_message: None,
                failure: None,
                request_id: None,
                diagnostic_context: BTreeMap::new(),
                sources: Vec::new(),
                retry: None,
            },
        }),
        _ => None,
    }
}

fn retain_event(inner: &mut TurnState, event: bcode_model::ProviderTurnEvent) {
    let bytes = serde_json::to_vec(&event).map_or(MAX_EVENT_BYTES + 1, |encoded| encoded.len());
    inner.sequence += 1;
    if bytes > MAX_EVENT_BYTES {
        inner.failure = Some("event_too_large");
        return;
    }
    inner.bytes += bytes;
    inner.events.push_back(wire::SequencedEvent {
        sequence: inner.sequence,
        event,
    });
    while inner.events.len() > MAX_EVENTS || inner.bytes > MAX_EVENT_BYTES {
        if let Some(event) = inner.events.pop_front() {
            inner.bytes = inner.bytes.saturating_sub(
                serde_json::to_vec(&event.event).map_or(0, |encoded| encoded.len()),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fake_host(
        settings: BTreeMap<String, String>,
    ) -> (Arc<ModelHostOperations>, Arc<ServerState>) {
        fake_host_with_binding(settings, None)
    }

    fn fake_host_with_binding(
        settings: BTreeMap<String, String>,
        external_auth_binding: Option<String>,
    ) -> (Arc<ModelHostOperations>, Arc<ServerState>) {
        let host = host_for_model("fake-echo", settings, external_auth_binding);
        let mut state = Arc::new(crate::tests::test_server_state_with_fake_provider(
            bcode_session::SessionManager::default(),
        ));
        Arc::get_mut(&mut state)
            .expect("the state is not shared yet")
            .model_host = Arc::clone(&host);
        host.bind_server(&state);
        (host, state)
    }

    fn host_for_model(
        model_id: &str,
        settings: BTreeMap<String, String>,
        external_auth_binding: Option<String>,
    ) -> Arc<ModelHostOperations> {
        let mut config = bcode_config::BcodeConfig::default();
        config.model.external_auth_binding = external_auth_binding;
        config.model.profiles.insert(
            "fixed".into(),
            bcode_config::ModelProfileConfig {
                provider_plugin_id: "bcode.fake-provider".into(),
                model_id: Some(model_id.into()),
                settings,
                ..Default::default()
            },
        );
        Arc::new(ModelHostOperations::new(
            config,
            Admission {
                allowed_plugin_id: "plugin".into(),
                model_profile: "fixed".into(),
                supported_account_use: true,
                max_turns: 8,
                max_scope_seconds: 900,
                custody: None,
            },
        ))
    }

    async fn call_host<E: TypedServiceEndpoint>(
        host: &Arc<ModelHostOperations>,
        caller: &str,
        invocation: &str,
        request: E::Request,
    ) -> Result<E::Response, String>
    where
        E::Response: serde::de::DeserializeOwned,
    {
        let call = NestedCall::new::<E>(&request).unwrap();
        match Arc::clone(host).dispatch(caller, invocation, &call).await {
            ServiceOutcome::Responded { response } => {
                Ok(bcode_plugin_sdk::decode_endpoint_response_payload::<E>(&response).unwrap())
            }
            ServiceOutcome::Failed { code, .. } => Err(code),
            other => panic!("{other:?}"),
        }
    }

    async fn start_text(
        host: &Arc<ModelHostOperations>,
        request: &wire::StartRequest,
    ) -> Result<wire::StartResponse, String> {
        let request = client::StartTurnRequest {
            request: request.clone(),
        };
        call_host::<client::StartTurnEndpoint>(host, "plugin", "serve", request).await
    }

    async fn start_host(host: &Arc<ModelHostOperations>, request: &wire::StartRequest) -> String {
        start_text(host, request)
            .await
            .expect("start reservation must succeed")
            .turn_id
    }

    async fn poll_host(
        host: &Arc<ModelHostOperations>,
        caller: &str,
        invocation: &str,
        scope: &str,
        id: &str,
    ) -> Result<wire::PollResponse, String> {
        let request = client::PollTurnEventsRequest {
            request: wire::PollRequest {
                scope_id: scope.into(),
                turn_id: id.into(),
                after_sequence: 0,
            },
        };
        call_host::<client::PollTurnEventsEndpoint>(host, caller, invocation, request).await
    }

    async fn cancel_host(
        host: &Arc<ModelHostOperations>,
        caller: &str,
        invocation: &str,
        request: &wire::TurnRequest,
    ) -> Result<wire::ModelHostAck, String> {
        let request = client::CancelTurnRequest {
            request: request.clone(),
        };
        call_host::<client::CancelTurnEndpoint>(host, caller, invocation, request).await
    }

    async fn finish_host(
        host: &Arc<ModelHostOperations>,
        caller: &str,
        invocation: &str,
        request: &wire::TurnRequest,
    ) -> Result<wire::ModelHostAck, String> {
        let request = client::FinishTurnRequest {
            request: request.clone(),
        };
        call_host::<client::FinishTurnEndpoint>(host, caller, invocation, request).await
    }

    async fn settled(host: &ModelHostOperations, id: &str) -> Arc<Turn> {
        let turn = host.turns.lock().await.get(id).unwrap().clone();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if turn.inner.lock().await.completed {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("host lifecycle must settle");
        turn
    }

    async fn host_page(
        host: &Arc<ModelHostOperations>,
        scope: &str,
        id: &str,
    ) -> wire::PollResponse {
        poll_host(host, "plugin", "serve", scope, id)
            .await
            .expect("settled normalized host poll must succeed")
    }

    #[tokio::test]
    async fn external_dispatch_direct_host_preserves_recipe_through_model_resolution() {
        let settings = BTreeMap::from([("transport".into(), "synthetic".into())]);
        let (host, state) = fake_host_with_binding(settings.clone(), Some("ab".repeat(32)));
        let turn = retained_test_turn();
        let prepared = host
            .prepare_turn(&state, "external-recipe", &turn)
            .await
            .unwrap();
        assert_eq!(prepared.route, "bcode.fake-provider");
        assert_eq!(prepared.request.model_id, "fake-echo");
        assert_eq!(prepared.request.provider_context.settings, settings);
        assert_eq!(
            prepared.request.provider_context.external_auth_binding,
            Some("ab".repeat(32))
        );
        assert!(prepared.request.provider_context.auth.is_none());
        assert_eq!(
            prepared.request.provider_context.auth_candidates,
            Vec::<bcode_model::ProviderAuthCandidate>::new()
        );
        assert!(prepared.request.provider_context.env.is_empty());
        assert!(prepared.credential_custody.is_none());
    }

    #[tokio::test]
    async fn a_hosted_turn_keeps_caching_off() {
        let mut state = crate::tests::test_server_state_with_fake_provider(
            bcode_session::SessionManager::default(),
        );
        state.startup_config.model.prompt_cache.mode = bcode_model::PromptCacheMode::Off;
        let prepared = host_for_model("fake-cache-explicit", BTreeMap::new(), None)
            .prepare_turn(&state, "caching-off", &retained_test_turn())
            .await
            .unwrap();
        crate::test_model_provider::assert_caching_is_off(&prepared.request);
        drop(state);
    }

    #[tokio::test]
    async fn structured_start_preserves_owner_admission_and_conflicting_schema_identity() {
        let (host, _state) = fake_host(BTreeMap::new());
        let text = retained_test_turn().request.clone();
        let mut input = wire::StructuredStartRequest {
            scope_id: text.scope_id,
            expires_at: text.expires_at,
            request_id: text.request_id,
            messages: text.messages,
            output: bcode_model::StructuredOutputRequest {
                name: "result".into(),
                schema: serde_json::json!({"type":"object"}),
                strict: true,
            },
            max_output_tokens: Some(1024),
        };
        input.messages[0].content = vec![bcode_model::ContentBlock::Text {
            text: "e".repeat(220_000),
        }];
        assert!(input.validate_public().is_ok());
        let start = async |caller: &str, input: &wire::StructuredStartRequest| {
            let request = client::StartStructuredTurnRequest {
                request: input.clone(),
            };
            call_host::<client::StartStructuredTurnEndpoint>(&host, caller, "serve", request).await
        };
        assert_eq!(
            start("foreign", &input).await,
            Err("model_host_not_admitted".to_owned())
        );
        assert!(start("plugin", &input).await.is_ok());
        let mut changed = input;
        changed.output.schema = serde_json::json!({"type":"array"});
        assert_eq!(
            start("plugin", &changed).await,
            Err("request_conflict".to_owned())
        );
        host.shutdown().await;
    }

    #[tokio::test]
    async fn real_host_authorization_and_reservation() {
        let (host, _state) = fake_host(BTreeMap::new());
        let request = retained_test_turn().request.clone();
        // A frame that is not the operation's, and content that no caller may send.
        let mut foreign_frame =
            NestedCall::new::<client::PollTurnEventsEndpoint>(&client::PollTurnEventsRequest {
                request: wire::PollRequest {
                    scope_id: "scope".into(),
                    turn_id: "turn".into(),
                    after_sequence: 0,
                },
            })
            .unwrap();
        foreign_frame.operation = wire::contract::OP_START_TURN.as_str().to_owned();
        assert!(matches!(
            Arc::clone(&host).dispatch("plugin", "serve", &foreign_frame).await,
            ServiceOutcome::Failed { code, .. } if code == "invalid_request"
        ));
        let mut image = request.clone();
        image.messages[0].content = vec![bcode_model::ContentBlock::Image {
            image: bcode_model::ImageContent {
                mime_type: "image/png".into(),
                data_base64: "AQID".into(),
                metadata: bcode_model::ImageMetadata::default(),
            },
        }];
        assert_eq!(
            start_text(&host, &image).await,
            Err("invalid_request".to_owned())
        );
        let id = start_host(&host, &request).await;
        assert_eq!(start_host(&host, &request).await, id);
        let mut conflict = request.clone();
        conflict.max_output_tokens = Some(42);
        assert_eq!(
            start_text(&host, &conflict).await,
            Err("request_conflict".to_owned())
        );
        for (caller, invocation, scope) in [
            ("other", "serve", "scope"),
            ("plugin", "other", "scope"),
            ("plugin", "serve", "other-lease"),
        ] {
            let forbidden = wire::TurnRequest {
                scope_id: scope.into(),
                turn_id: id.clone(),
            };
            let refused = if caller == "plugin" {
                "turn_unavailable"
            } else {
                "model_host_not_admitted"
            };
            assert_eq!(
                cancel_host(&host, caller, invocation, &forbidden).await,
                Err(refused.to_owned())
            );
            assert_eq!(
                finish_host(&host, caller, invocation, &forbidden).await,
                Err(refused.to_owned())
            );
            assert_eq!(
                poll_host(&host, caller, invocation, scope, &id).await,
                Err(refused.to_owned())
            );
        }
        let turn = settled(&host, &id).await;
        assert!(turn.inner.lock().await.cleaned);
        host.shutdown().await;
    }

    #[tokio::test]
    async fn real_host_normalized_tool_continuation() {
        use bcode_model::{ContentBlock, MessageRole, ModelMessage, ProviderTurnEvent, ToolChoice};
        let (host, _state) = fake_host(BTreeMap::new());
        let mut request = retained_test_turn().request.clone();
        request.tools = vec![bcode_model::ToolDefinition {
            name: "read_file".into(),
            description: "Read a file".into(),
            input_schema: serde_json::json!({"type":"object","properties":{},"additionalProperties":false}),
        }];
        request.tool_call_policy.choice = ToolChoice::Required;
        let id = start_host(&host, &request).await;
        let turn_request = wire::TurnRequest {
            scope_id: request.scope_id.clone(),
            turn_id: id.clone(),
        };
        let first = settled(&host, &id).await;
        let inner = first.inner.lock().await;
        assert!(inner.cleaned);
        assert_eq!(inner.failure, None);
        drop(inner);
        let page = host_page(&host, &request.scope_id, &id).await;
        assert!(page.terminal);
        let call = page
            .events
            .iter()
            .find_map(|event| match &event.event {
                ProviderTurnEvent::ToolCallFinished { call }
                | ProviderTurnEvent::Output {
                    event: bcode_model::ProviderOutputEvent::ToolCallFinished { call },
                    ..
                } => Some(call.clone()),
                _ => None,
            })
            .expect("actual fake provider must emit a normalized tool call");
        assert_eq!(call.name, "read_file");
        assert!(
            finish_host(&host, "plugin", "serve", &turn_request)
                .await
                .is_ok()
        );
        request.request_id = "continuation".into();
        request.tool_call_policy.choice = ToolChoice::Auto;
        request.messages.push(ModelMessage {
            role: MessageRole::Assistant,
            content: vec![ContentBlock::ToolCall { call: call.clone() }],
        });
        request.messages.push(ModelMessage {
            role: MessageRole::Tool,
            content: vec![ContentBlock::ToolResult {
                result: bcode_model::ToolResult {
                    call_id: call.id,
                    output: "local tool output".into(),
                    is_error: false,
                    content: vec![],
                },
            }],
        });
        let continuation = start_host(&host, &request).await;
        assert_ne!(continuation, id);
        let second = settled(&host, &continuation).await;
        let inner = second.inner.lock().await;
        assert!(inner.cleaned);
        assert_eq!(inner.failure, None);
        drop(inner);
        let page = host_page(&host, &request.scope_id, &continuation).await;
        assert!(page.terminal);
        let text: String = page
            .events
            .iter()
            .filter_map(|event| match &event.event {
                ProviderTurnEvent::TextDelta { text }
                | ProviderTurnEvent::Output {
                    event: bcode_model::ProviderOutputEvent::TextDelta { text },
                    ..
                } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "fake tool result: local tool output");
        host.shutdown().await;
    }

    #[tokio::test]
    async fn real_host_disconnect_expiry_and_shutdown_settle_cleanup() {
        for ending in ["cancel", "disconnect", "expiry", "shutdown"] {
            let (host, _state) = fake_host(BTreeMap::from([(
                "fake_stream_delta_delay_ms".into(),
                "2000".into(),
            )]));
            let mut request = retained_test_turn().request.clone();
            request.messages[0].content = vec![bcode_model::ContentBlock::Text {
                text: format!("stream-text {}", "long output ".repeat(1000)),
            }];
            if ending == "expiry" {
                request.expires_at = now() + 2;
            }
            let id = start_host(&host, &request).await;
            // Wait for real provider start/poll, not just the local reservation.
            let turn = host.turns.lock().await.get(&id).unwrap().clone();
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if !turn.inner.lock().await.events.is_empty() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            match ending {
                "cancel" => {
                    let input = wire::TurnRequest {
                        scope_id: request.scope_id.clone(),
                        turn_id: id.clone(),
                    };
                    assert_eq!(
                        finish_host(&host, "plugin", "serve", &input).await,
                        Err("cleanup_pending".to_owned())
                    );
                    assert!(cancel_host(&host, "plugin", "serve", &input).await.is_ok());
                }
                "disconnect" => host.cancel_owner("plugin", "serve").await,
                "expiry" => {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    host.reap().await;
                    assert!(host.owned("plugin", "serve", "scope", &id).await.is_none());
                }
                _ => host.shutdown().await,
            }
            let turn = settled(&host, &id).await;
            let inner = turn.inner.lock().await;
            assert!(inner.cleaned, "{ending}: cleanup must acknowledge");
            assert_eq!(inner.failure, None);
            assert!(
                inner
                    .events
                    .iter()
                    .any(|event| matches!(event.event, bcode_model::ProviderTurnEvent::Cancelled))
            );
            drop(inner);
            if ending != "expiry" {
                let input = wire::TurnRequest {
                    scope_id: request.scope_id.clone(),
                    turn_id: id.clone(),
                };
                assert!(finish_host(&host, "plugin", "serve", &input).await.is_ok());
            }
            host.shutdown().await;
            assert!(start_text(&host, &request).await.is_err());
        }
    }

    #[tokio::test]
    async fn an_invocation_ends_while_its_model_host_call_waits_and_cancels_its_turn() {
        use crate::nested_services::ServiceHost;
        use bcode_plugin_sdk::InvocationHost as _;
        let (host, state) = fake_host(BTreeMap::from([(
            "fake_stream_delta_delay_ms".into(),
            "2000".into(),
        )]));
        let mut request = retained_test_turn().request.clone();
        request.messages[0].content = vec![bcode_model::ContentBlock::Text {
            text: format!("stream-text {}", "long output ".repeat(1000)),
        }];
        let id = start_host(&host, &request).await;
        let turn = host.turns.lock().await.get(&id).unwrap().clone();
        // Holding the turn's state keeps a poll of it waiting.
        let held = turn.inner.lock().await;
        let (sender, calls) = mpsc::unbounded_channel();
        let services = ServiceHost::new(sender);
        let poll =
            NestedCall::new::<client::PollTurnEventsEndpoint>(&client::PollTurnEventsRequest {
                request: wire::PollRequest {
                    scope_id: request.scope_id.clone(),
                    turn_id: id.clone(),
                    after_sequence: 0,
                },
            })
            .unwrap();
        let mut waiting = services.call_service(poll);
        let invocation = async {
            let waited = tokio::time::timeout(Duration::from_millis(100), &mut waiting).await;
            assert!(waited.is_err(), "the poll must still wait");
        };
        let (_bridge, bridge_requests) = server_plugin_bridge();
        let driven = plugin_operations::drive_service_bridge_owned(
            &state,
            None,
            (bridge_requests, calls),
            invocation,
            Some(("plugin".into(), "serve".into())),
            None,
        );
        tokio::time::timeout(Duration::from_secs(5), Box::pin(driven))
            .await
            .expect("an open call must not hold the invocation");
        assert_eq!(waiting.await, ServiceOutcome::Cancelled);
        assert!(turn.cancel.load(Ordering::Acquire));
        drop(held);
        assert!(settled(&host, &id).await.inner.lock().await.cleaned);
        host.shutdown().await;
    }

    #[tokio::test]
    async fn real_host_ambiguous_provider_start_keeps_same_reservation() {
        let (host, _state) = fake_host(BTreeMap::from([(
            "fake_event_script".into(),
            "not-json".into(),
        )]));
        let request = retained_test_turn().request.clone();
        let id = start_host(&host, &request).await;
        let turn = settled(&host, &id).await;
        let inner = turn.inner.lock().await;
        assert_eq!(inner.failure, Some("start_failed_no_retry"));
        assert!(!inner.cleaned);
        drop(inner);
        assert_eq!(start_host(&host, &request).await, id);
        assert_eq!(host.turns.lock().await.len(), 1);
        let input = wire::TurnRequest {
            scope_id: request.scope_id,
            turn_id: id,
        };
        assert_eq!(
            finish_host(&host, "plugin", "serve", &input).await,
            Err("cleanup_pending".to_owned())
        );
        host.shutdown().await;
    }

    #[tokio::test]
    async fn ambiguous_reservation_and_failed_cleanup_are_never_evicted() {
        let host = ModelHostOperations::new(
            bcode_config::BcodeConfig::default(),
            Admission {
                allowed_plugin_id: "plugin".into(),
                model_profile: "fixed".into(),
                supported_account_use: true,
                max_turns: 2,
                max_scope_seconds: 900,
                custody: None,
            },
        );
        for failure in ["start_failed_no_retry", "cleanup_failed"] {
            let mut turn = retained_test_turn();
            {
                let turn = Arc::get_mut(&mut turn).unwrap();
                turn.expires_at = now().saturating_sub(RETENTION_SECONDS + 1);
                turn.request.expires_at = turn.expires_at;
            }
            {
                let mut inner = turn.inner.lock().await;
                inner.failure = Some(failure);
                inner.completed = true;
                inner.terminal = true;
            }
            assert_eq!(
                reserve_match(&turn, "plugin", "serve", &turn.request),
                Some(Ok(()))
            );
            host.turns.lock().await.insert(failure.into(), turn);
        }
        host.reap().await;
        assert_eq!(host.turns.lock().await.len(), 2);
        host.shutdown().await;
        drop(host);
    }

    #[test]
    fn recovery_identity_depends_only_on_what_the_profile_selects() {
        let identity = |change: &dyn Fn(&mut bcode_config::BcodeConfig)| {
            changed_identity(|config| {
                let profile = config.model.profiles.get_mut("fixed").unwrap();
                profile.auth_profile = Some("account".into());
                config
                    .auth
                    .profiles
                    .insert("account".into(), bcode_config::AuthProfileConfig::default());
                change(config);
            })
        };
        let original = identity(&|_| {});
        let unrelated: [&dyn Fn(&mut bcode_config::BcodeConfig); 3] = [
            &|config| {
                config
                    .model
                    .profiles
                    .insert("other".into(), bcode_config::ModelProfileConfig::default());
            },
            &|config| {
                config
                    .auth
                    .profiles
                    .insert("other".into(), bcode_config::AuthProfileConfig::default());
            },
            &|config| {
                config
                    .plugins
                    .config
                    .insert("other".into(), toml::from_str("setting = 1").unwrap());
            },
        ];
        for change in unrelated {
            assert_eq!(identity(change), original);
        }
        let selected: [&dyn Fn(&mut bcode_config::BcodeConfig); 4] = [
            &|config| {
                let profile = config.model.profiles.get_mut("fixed").unwrap();
                profile.model_id = Some("another".into());
            },
            &|config| {
                let profile = config.model.profiles.get_mut("fixed").unwrap();
                profile
                    .settings
                    .insert("base_url".into(), "https://example.org".into());
            },
            &|config| {
                let account = config.auth.profiles.get_mut("account").unwrap();
                account.scheme = Some("chatgpt".into());
            },
            &|config| {
                config.plugins.config.insert(
                    "bcode.fake-provider".into(),
                    toml::from_str("setting = 1").unwrap(),
                );
            },
        ];
        for change in selected {
            assert_ne!(identity(change), original);
        }
    }

    /// Recovery identity of the fake host with its configuration changed by `change`.
    fn changed_identity(change: impl Fn(&mut bcode_config::BcodeConfig)) -> String {
        identity_answer::<client::RecoveryIdentityEndpoint>(change).identity
    }

    /// Answer of the changed fake host to the recovery operation `E`.
    fn identity_answer<E>(change: impl Fn(&mut bcode_config::BcodeConfig)) -> E::Response
    where
        E: TypedServiceEndpoint<Request = ()>,
    {
        let (host, _state) = fake_host(BTreeMap::new());
        let mut config = host.config.clone();
        change(&mut config);
        let admission = host.admission.clone();
        drop(host);
        let caller = admission.allowed_plugin_id.clone();
        let host = Arc::new(ModelHostOperations::new(config, admission));
        futures::FutureExt::now_or_never(call_host::<E>(&host, &caller, "recovery-test", ()))
            .expect("an identity without waiting")
            .expect("an identity")
    }

    #[test]
    fn recovery_identity_names_its_parts_only_on_request() {
        let identity = changed_identity(|_| {});
        assert!(
            identity.len() == 64 && identity.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "integrations compare the whole text: {identity}"
        );
        let parts = |model: &'static str| {
            identity_answer::<client::RecoveryIdentityPartsEndpoint>(|config| {
                let profile = config.model.profiles.get_mut("fixed").unwrap();
                profile.model_id = Some(model.into());
            })
            .parts
        };
        let (one, two) = (parts("one"), parts("two"));
        let changed = one
            .iter()
            .filter(|(name, value)| two.get(*name) != Some(value))
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(changed, ["model"]);
        assert_eq!(one.len(), 4);
    }

    #[test]
    fn recovery_identity_covers_the_order_and_preference_of_the_selected_pool() {
        let identity = |profiles: [&str; 2], preferred: Option<&str>, selected: bool| {
            changed_identity(|config| {
                for name in ["personal", "work"] {
                    config
                        .auth
                        .profiles
                        .insert(name.into(), bcode_config::AuthProfileConfig::default());
                }
                config.auth.pools.insert(
                    "pool".into(),
                    bcode_config::AuthPoolConfig {
                        profiles: profiles.map(str::to_owned).to_vec(),
                        preferred_profile: preferred.map(str::to_owned),
                        ..Default::default()
                    },
                );
                let profile = config.model.profiles.get_mut("fixed").unwrap();
                profile.auth_pool = selected.then(|| "pool".into());
            })
        };
        let original = identity(["personal", "work"], None, true);
        assert_eq!(identity(["personal", "work"], None, true), original);
        assert_ne!(identity(["work", "personal"], None, true), original);
        assert_ne!(identity(["personal", "work"], Some("work"), true), original);
        assert_eq!(
            identity(["work", "personal"], Some("work"), false),
            identity(["personal", "work"], None, false),
            "a pool that is not selected does not count"
        );
    }

    #[test]
    fn recovery_identity_covers_the_fallback_account_only_when_it_is_used() {
        use bcode_config::AuthMode::{ApiKey, ChatGpt};

        let identity = |account: &str, mode: bcode_config::AuthMode, selected: bool| {
            changed_identity(|config| {
                config.auth.openai = Some(bcode_config::AuthProviderConfig {
                    backend: "sshenv".into(),
                    mode: mode.clone(),
                    profile: account.into(),
                    vault: None,
                });
                let profile = config.model.profiles.get_mut("fixed").unwrap();
                profile.auth_profile = selected.then(|| "account".into());
            })
        };
        let original = identity("personal", ApiKey, false);
        assert_ne!(identity("work", ApiKey, false), original);
        assert_ne!(identity("personal", ChatGpt, false), original);
        assert_eq!(
            identity("personal", ApiKey, true),
            identity("work", ChatGpt, true)
        );
    }

    #[test]
    fn admission_is_opt_in_and_never_inherits_active_selection() {
        let config = bcode_config::BcodeConfig::default();
        let host = ModelHostOperations::from_config(&config);
        assert!(!host.admits("bcode.auth-broker"));
        assert_eq!(host.admission.model_profile, "");
        drop(host);
        let mut config = config;
        config.plugins.config.insert("bcode.auth-broker".into(), toml::from_str(
            "[model_host]\nallowed_plugin_id = 'bcode.auth-broker'\nmodel_profile = 'fixed'\nsupported_account_use = true\nmax_turns = 1\nmax_scope_seconds = 60\n"
        ).unwrap());
        let host = ModelHostOperations::from_config(&config);
        // Configured admission cannot silently substitute a missing fixed profile.
        assert!(!host.admits("bcode.auth-broker"));
        assert!(!host.admits("other"));
        assert_eq!(host.admission.model_profile, "fixed");
        drop(host);
    }

    #[test]
    fn scope_default_is_bounded_without_renewal() {
        let admission: Admission = serde_json::from_value(serde_json::json!({
            "allowed_plugin_id":"plugin", "model_profile":"fixed", "supported_account_use":true,
            "max_turns":1,
        }))
        .unwrap();
        assert_eq!(admission.max_scope_seconds, 900);
        let mut input = retained_test_turn().request.clone();
        input.expires_at = 1000;
        assert!(valid_start(&input, &admission, 100));
        input.expires_at = 1001;
        assert!(!valid_start(&input, &admission, 100));
        input.expires_at = 86500;
        assert!(!valid_start(&input, &admission, 100));
    }

    #[test]
    fn bounds_and_expiry_are_not_advisory() {
        let admission = Admission {
            allowed_plugin_id: "p".into(),
            model_profile: "m".into(),
            supported_account_use: true,
            max_turns: 2,
            max_scope_seconds: 60,
            custody: None,
        };
        let mut input = wire::StartRequest {
            scope_id: "s".into(),
            expires_at: 150,
            request_id: "r".into(),
            messages: vec![bcode_model::ModelMessage {
                role: bcode_model::MessageRole::User,
                content: vec![bcode_model::ContentBlock::Text { text: "hi".into() }],
            }],
            tools: Vec::new(),
            tool_call_policy: bcode_model::ToolCallRequestPolicy::default(),
            tool_schema_mode: None,
            max_output_tokens: None,
        };
        assert!(valid_start(&input, &admission, 100));
        input.expires_at = 161;
        assert!(!valid_start(&input, &admission, 100));
        input.expires_at = 100;
        assert!(!valid_start(&input, &admission, 100));
    }
    fn retained_test_turn() -> Arc<Turn> {
        let request = wire::StartRequest {
            scope_id: "scope".into(),
            expires_at: now() + 60,
            request_id: "request".into(),
            messages: vec![bcode_model::ModelMessage {
                role: bcode_model::MessageRole::User,
                content: vec![bcode_model::ContentBlock::Text {
                    text: "hello".into(),
                }],
            }],
            tools: Vec::new(),
            tool_call_policy: bcode_model::ToolCallRequestPolicy::default(),
            tool_schema_mode: None,
            max_output_tokens: None,
        };
        Arc::new(Turn {
            caller: "plugin".into(),
            invocation: "serve".into(),
            scope: request.scope_id.clone(),
            expires_at: request.expires_at,
            request,
            structured_output: None,
            cancel: AtomicBool::new(false),
            inner: Mutex::new(TurnState::default()),
        })
    }

    #[test]
    fn request_identity_and_expired_ownership_are_enforced() {
        let turn = retained_test_turn();
        let request = &turn.request;
        assert!(!owned_by(
            &turn,
            "plugin",
            "serve",
            "scope",
            request.expires_at
        ));
        assert_eq!(
            reserve_match(&turn, "plugin", "serve", request),
            Some(Ok(()))
        );
        let mut conflict = request.clone();
        conflict.messages[0].content = vec![bcode_model::ContentBlock::Text {
            text: "changed".into(),
        }];
        assert_eq!(
            reserve_match(&turn, "plugin", "serve", &conflict),
            Some(Err("request_conflict"))
        );
        assert_eq!(
            reserve_match(&turn, "plugin", "other", request),
            Some(Err("scope_conflict"))
        );
    }

    #[tokio::test]
    async fn ownership_cursor_and_request_identity_are_enforced() {
        let turn = retained_test_turn();
        let host = ModelHostOperations::new(
            bcode_config::BcodeConfig::default(),
            Admission {
                allowed_plugin_id: "plugin".into(),
                model_profile: "fixed".into(),
                supported_account_use: true,
                max_turns: 1,
                max_scope_seconds: 60,
                custody: None,
            },
        );
        host.turns
            .lock()
            .await
            .insert("turn".into(), Arc::clone(&turn));
        assert!(
            host.owned("other", "serve", "scope", "turn")
                .await
                .is_none()
        );
        assert!(
            host.owned("plugin", "serve", "different", "turn")
                .await
                .is_none()
        );
        assert!(
            host.owned("plugin", "different", "scope", "turn")
                .await
                .is_none()
        );
        {
            let mut inner = turn.inner.lock().await;
            for _ in 0..300 {
                retain_event(&mut inner, bcode_model::ProviderTurnEvent::TurnStarted);
            }
            inner.terminal = true;
            drop(inner);
        }
        let result = host
            .poll(
                "plugin",
                "serve",
                wire::PollRequest {
                    scope_id: "scope".into(),
                    turn_id: "turn".into(),
                    after_sequence: 0,
                },
            )
            .await;
        assert_eq!(result, Err("cursor_gap"));
        let result = host
            .poll(
                "plugin",
                "serve",
                wire::PollRequest {
                    scope_id: "scope".into(),
                    turn_id: "turn".into(),
                    after_sequence: 44,
                },
            )
            .await;
        let page = result.expect("retained cursor must succeed");
        assert_eq!(page.events.len(), 64);
        assert_eq!(page.events[0].sequence, 45);
        assert_eq!(page.next_sequence, 108);
        assert!(
            !page.terminal,
            "terminal must not hide retained events on later pages"
        );
        assert_eq!(
            host.poll(
                "plugin",
                "serve",
                wire::PollRequest {
                    scope_id: "scope".into(),
                    turn_id: "turn".into(),
                    after_sequence: 301,
                }
            )
            .await,
            Err("cursor_gap")
        );
        let final_page = host
            .poll(
                "plugin",
                "serve",
                wire::PollRequest {
                    scope_id: "scope".into(),
                    turn_id: "turn".into(),
                    after_sequence: 299,
                },
            )
            .await
            .expect("final retained page must succeed");
        assert!(final_page.terminal);
        assert_eq!(final_page.next_sequence, 300);
        host.cancel_owner("plugin", "serve").await;
        drop(host);
        assert!(turn.cancel.load(Ordering::Acquire));
    }

    #[test]
    fn projects_tool_calls_and_removes_error_private_details() {
        let call = bcode_model::ToolCall {
            id: "c".into(),
            name: "read_file".into(),
            arguments: serde_json::json!({"path":"x"}),
        };
        let event = bcode_model::ProviderTurnEvent::ToolCallFinished { call };
        assert_eq!(project_event(event.clone()), Some(event));
        let error = bcode_model::ProviderError {
            code: "upstream-secret".into(),
            category: bcode_model::ProviderErrorCategory::ProviderInternal,
            message: "unsafe upstream payload".into(),
            retryable: false,
            provider_message: Some("secret".into()),
            failure: None,
            request_id: Some("private-id".into()),
            diagnostic_context: BTreeMap::from([("private".into(), "secret".into())]),
            sources: Vec::new(),
            retry: None,
        };
        let projected = project_event(bcode_model::ProviderTurnEvent::Error { error }).unwrap();
        let bcode_model::ProviderTurnEvent::Error { error } = projected else {
            panic!("normalized error required");
        };
        assert_eq!(error.code, "provider_turn_failed");
        assert!(error.provider_message.is_none());
        assert!(error.request_id.is_none());
        assert!(error.diagnostic_context.is_empty());
    }

    #[test]
    fn retention_has_explicit_source_sequences() {
        let mut state = TurnState::default();
        for _ in 0..300 {
            retain_event(&mut state, bcode_model::ProviderTurnEvent::TurnStarted);
        }
        assert_eq!(state.events.len(), MAX_EVENTS);
        assert_eq!(state.events.front().unwrap().sequence, 45);
        assert!(
            project_event(bcode_model::ProviderTurnEvent::ProviderMetadata {
                metadata: bcode_model::ProviderMetadata {
                    key: "secret".into(),
                    value: "opaque".into()
                }
            })
            .is_none()
        );
    }
}
