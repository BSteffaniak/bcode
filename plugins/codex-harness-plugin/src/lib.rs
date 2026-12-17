#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Codex native app-server backend. This plugin never acts as a model provider,
//! dispatches observed native tools, or stores a recovery journal.
pub mod auth;
mod candidates;
pub mod config;
mod display;
mod execution;
mod models;
mod recovery;
mod retention;
pub mod session;
mod terminal_auth;
pub mod tool_bridge;
pub mod transport;

use auth::CodexAuth;
use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HarnessAuthStep, HarnessCapabilities, HarnessCapability,
    HarnessConfigureRequest, HarnessControlRequest, HarnessFailure, HarnessInspection,
    HarnessInstance, HarnessObservationPage, HarnessObserveRequest, HarnessOpenRequest,
    HarnessReconciliation, HarnessRequest, HarnessRequestKind, HarnessServiceResponse,
    HarnessServiceResponseKind, HarnessSessionBinding, HarnessSessionTarget, HarnessSupportLevel,
    MAX_HARNESS_WIRE_BYTES,
};
use bcode_plugin_sdk::prelude::*;
use bcode_provider_auth_models::managed::AuthCustodyMode;
use session::CodexSession;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};
use transport::{CodexError, Launch, Readiness};

pub(crate) const PLUGIN_ID: &str = "bcode.codex-harness";
/// Auth provider registered by this plugin and required on every instance binding.
pub(crate) const AUTH_PROVIDER_ID: &str = "bcode.codex";
/// Upper bound on one blocking observe wait slice, so cancellation is observed promptly.
const OBSERVE_WAIT_SLICE: Duration = Duration::from_millis(100);
/// When only streaming deltas are queued mid-stream, coalesce briefly (~100Hz) so nearby
/// deltas share a page without visible lag.
const LIVE_COALESCE: Duration = Duration::from_millis(10);
/// Idle gap after which the next live chunk flushes immediately (0ms TTFT).
const FIRST_TOKEN_IDLE_WINDOW: Duration = Duration::from_millis(80);
/// Short in-memory TTL for read-only native version inspection per `(executable, namespace)`.
const INSPECT_CACHE_TTL: Duration = Duration::from_secs(30);
/// Retained configure replies per owner (identical retries return the recorded outcome).
const MAX_RETAINED_CONFIGURES: usize = 64;

struct Owner {
    instance: HarnessInstance,
    open: HarnessOpenRequest,
    session: Option<CodexSession>,
    page_number: u64,
    next: Option<String>,
    previous: Option<(Option<String>, HarnessObservationPage)>,
    interrupt: Option<(String, Result<(), CodexError>)>,
    configures: BTreeMap<String, (HarnessConfigureRequest, Result<(), CodexError>)>,
    /// Exact Close that dropped the native transport, and the supervisor's reap flag.
    released: Option<(HarnessControlRequest, Arc<AtomicBool>)>,
    /// Model selection evidence when opened through the model-selection extension.
    selection: Option<bcode_harness_models::HarnessModelSelection>,
    effective_model: Option<String>,
    /// Timestamp of the last flushed live delta page, enabling 0ms first-token delivery.
    last_live_flush: Option<Instant>,
}
impl Owner {
    fn new(instance: &HarnessInstance, open: &HarnessOpenRequest) -> Self {
        Self {
            instance: instance.clone(),
            open: open.clone(),
            session: None,
            page_number: 0,
            next: None,
            previous: None,
            interrupt: None,
            configures: BTreeMap::new(),
            released: None,
            selection: None,
            effective_model: None,
            last_live_flush: None,
        }
    }
}
struct AuthOwner {
    instance: HarnessInstance,
    auth: CodexAuth,
}

/// Retained plugin state. Operations serialize on it; only a waiting `observe` releases the
/// lock while it waits for native output.
#[derive(Default)]
pub(crate) struct PluginState {
    owners: BTreeMap<String, Owner>,
    auth: BTreeMap<String, AuthOwner>,
    /// Client-terminal `codex login` flows prepared through terminal-auth; never replayed.
    terminal_flows: BTreeMap<String, HarnessInstance>,
    /// Short-TTL cache for verified native versions, keyed by `(executable, config_namespace)`.
    cached_inspect: BTreeMap<(String, String), (Instant, String)>,
}

/// Native plugin service owner. Host must admit/retain mutations and suppress sensitive traces
/// before invoking this boundary. Serialization is not a grant of execution authority.
#[derive(Default)]
pub struct CodexHarnessPlugin {
    state: Mutex<PluginState>,
}

impl RustPlugin for CodexHarnessPlugin {
    fn register_auth_providers(&mut self, registrar: AuthRegistrar) -> Result<(), PluginError> {
        register_auth_providers(&registrar)
    }

    fn deactivate(&mut self) -> Result<(), PluginError> {
        self.deactivate_concurrent()
    }

    fn invoke_service(&mut self, context: NativeServiceContext) -> ServiceResponse {
        self.invoke_service_concurrent(context)
    }
}

impl ConcurrentRustPlugin for CodexHarnessPlugin {
    fn register_auth_providers_concurrent(
        &self,
        registrar: AuthRegistrar,
    ) -> Result<(), PluginError> {
        register_auth_providers(&registrar)
    }

    fn deactivate_concurrent(&self) -> Result<(), PluginError> {
        if let Ok(mut state) = self.state.lock() {
            state.owners.clear();
            state.auth.clear();
            state.terminal_flows.clear();
            state.cached_inspect.clear();
        }
        Ok(())
    }

    fn invoke_service_concurrent(&self, context: NativeServiceContext) -> ServiceResponse {
        if let Some((request, wait)) = observe_wait(&context) {
            self.wait_for_observations(&request, wait, &context.cancellation);
        }
        self.state.lock().map_or_else(
            |_| ServiceResponse::error("unavailable", "Codex harness state unavailable"),
            |mut state| state.invoke_service(&context),
        )
    }
}

fn register_auth_providers(registrar: &AuthRegistrar) -> Result<(), PluginError> {
    use bcode_provider_auth_models::{
        AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION, AuthMethodContribution,
        AuthProviderContribution, AuthSecretField, AuthSecretValidation,
    };
    // Native custody is handled by managed auth, not an empty vault enrollment.
    registrar
        .register(&AuthProviderContribution {
            external_sources: Vec::new(),
            schema_version: AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION,
            provider_id: AUTH_PROVIDER_ID.to_owned(),
            display_name: "Codex".to_owned(),
            methods: vec![AuthMethodContribution::SecretFields {
                method_id: "api_key".to_owned(),
                display_name: "API key (ephemeral native delivery)".to_owned(),
                fields: vec![AuthSecretField {
                    credential_id: "api_key".to_owned(),
                    storage_key: "CODEX_API_KEY".to_owned(),
                    prompt: "Codex API key".to_owned(),
                    optional: false,
                    validation: AuthSecretValidation {
                        min_bytes: Some(1),
                        max_bytes: Some(16 * 1024),
                        required_prefix: None,
                    },
                    discovery_sources: Vec::new(),
                    invocation_env: Vec::new(),
                }],
                supports_verification: false,
                supports_revocation: false,
            }],
        })
        .map_err(|_| PluginError::failed("Codex auth registration failed"))
}

/// Bounded wait requested by a valid harness `observe`; other requests never wait.
fn observe_wait(context: &NativeServiceContext) -> Option<(HarnessRequest, Duration)> {
    if context.plugin_id != PLUGIN_ID
        || context.request.interface_id != bcode_harness_models::contract::INTERFACE_ID.as_str()
        || context.request.operation != "observe"
        || context.request.payload.len() > MAX_HARNESS_WIRE_BYTES
    {
        return None;
    }
    let request = bcode_harness_models::decode_harness_request(
        &context.request.operation,
        &context.request.payload,
    )
    .ok()?;
    request.validate().ok()?;
    let HarnessRequestKind::Observe { request: observe } = &request.kind else {
        return None;
    };
    let wait = Duration::from_millis(u64::from(observe.wait_millis));
    (!wait.is_zero()).then_some((request, wait))
}

/// What a waiting `observe` should do next.
enum ObservationReadiness {
    /// Run the operation now.
    Run,
    /// Only transient live text is ready; a short coalescing wait is allowed.
    LiveOnly(transport::Wake, u64),
    /// Nothing is ready; wait for the native reader.
    Waiting(transport::Wake, u64),
}

impl CodexHarnessPlugin {
    /// Wait outside the state lock until the observed session has something to offer, the
    /// bounded wait elapses, or the invocation is cancelled.
    fn wait_for_observations(
        &self,
        request: &HarnessRequest,
        wait: Duration,
        cancellation: &bcode_plugin_sdk::ServiceCancellation,
    ) {
        let HarnessRequestKind::Observe { request: observe } = &request.kind else {
            return;
        };
        let deadline = Instant::now() + wait;
        let mut coalesce_until: Option<Instant> = None;
        loop {
            let readiness = self
                .state
                .lock()
                .ok()
                .map(|state| state.observation_readiness(&request.instance, observe));
            let (wake, seen) = match readiness {
                Some(ObservationReadiness::Waiting(wake, seen)) => (wake, seen),
                Some(ObservationReadiness::LiveOnly(wake, seen)) => {
                    let now = Instant::now();
                    let until =
                        *coalesce_until.get_or_insert_with(|| (now + LIVE_COALESCE).min(deadline));
                    if now >= until || cancellation.is_cancelled() {
                        return;
                    }
                    wake.wait_changed(seen, until - now);
                    continue;
                }
                _ => return,
            };
            loop {
                let now = Instant::now();
                if now >= deadline || cancellation.is_cancelled() {
                    return;
                }
                if wake.wait_changed(seen, (deadline - now).min(OBSERVE_WAIT_SLICE)) {
                    break;
                }
            }
        }
    }
}

impl PluginState {
    fn observation_readiness(
        &self,
        instance: &HarnessInstance,
        observe: &HarnessObserveRequest,
    ) -> ObservationReadiness {
        let HarnessSessionTarget::Confirmed { session: binding } = &observe.target else {
            return ObservationReadiness::Run;
        };
        let Some(owner) = self.owners.get(&binding.session_id) else {
            return ObservationReadiness::Run;
        };
        let Some(session) = owner.session.as_ref() else {
            return ObservationReadiness::Run;
        };
        if owner.instance != *instance
            || session.binding() != binding
            || observe.after != owner.next
            || observe.retention.as_ref().is_some_and(|retention| {
                retention.acknowledgment.is_some() || !retention.hydration.is_empty()
            })
            || session.locally_ready()
        {
            // Acknowledgements, hydration replies, retries and staged evidence run now.
            return ObservationReadiness::Run;
        }
        let wake = session.transport_wake();
        let seen = wake.seen();
        let flush_immediately = owner
            .last_live_flush
            .is_none_or(|last| last.elapsed() >= FIRST_TOKEN_IDLE_WINDOW);
        match session.transport_readiness() {
            Readiness::Ready => ObservationReadiness::Run,
            Readiness::DeltasOnly if flush_immediately => ObservationReadiness::Run,
            Readiness::DeltasOnly => ObservationReadiness::LiveOnly(wake, seen),
            Readiness::Idle if session.live_pending() && flush_immediately => {
                ObservationReadiness::Run
            }
            Readiness::Idle if session.live_pending() => ObservationReadiness::LiveOnly(wake, seen),
            Readiness::Idle => ObservationReadiness::Waiting(wake, seen),
        }
    }

    fn invoke_service(&mut self, context: &NativeServiceContext) -> ServiceResponse {
        if context.plugin_id == PLUGIN_ID {
            let interface = context.request.interface_id.as_str();
            if interface == bcode_harness_models::candidates_contract::INTERFACE_ID.as_str() {
                return candidates::candidates_service(context);
            }
            if interface == bcode_harness_models::models_contract::INTERFACE_ID.as_str() {
                return self.models_service(context);
            }
            if interface == bcode_harness_models::recovery_contract::INTERFACE_ID.as_str() {
                return self.recovery_service(context);
            }
            if interface == bcode_harness_models::terminal_auth_contract::INTERFACE_ID.as_str() {
                return terminal_auth::prepare_login_service(context);
            }
            if interface == bcode_harness_models::tool_queue_contract::INTERFACE_ID.as_str() {
                return self.tool_queue_service(context);
            }
        }
        if context.plugin_id != PLUGIN_ID
            || context.request.interface_id != bcode_harness_models::contract::INTERFACE_ID.as_str()
        {
            return ServiceResponse::error(
                "unsupported_interface",
                "Codex harness interface mismatch",
            );
        }
        if context.request.payload.len() > MAX_HARNESS_WIRE_BYTES {
            return ServiceResponse::error(
                "invalid_request",
                "Codex harness request exceeds bounds",
            );
        }
        let Ok(request) = bcode_harness_models::decode_harness_request(
            &context.request.operation,
            &context.request.payload,
        ) else {
            return ServiceResponse::error(
                "invalid_request",
                "Invalid typed Codex harness request",
            );
        };
        if request.validate().is_err()
            || request.instance.plugin_id != PLUGIN_ID
            || context.request.operation != request.kind.operation().as_str()
            || context.cancellation.is_cancelled()
        {
            return ServiceResponse::error(
                "invalid_request",
                "Codex harness admission mismatch or cancelled invocation",
            );
        }
        let kind = self.handle(&request, context).unwrap_or_else(|error| {
            HarnessServiceResponseKind::Failure {
                response: failure(error),
            }
        });
        let response = HarnessServiceResponse {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: request.request_id.clone(),
            operation: request.kind.operation(),
            kind,
        };
        if response.validate_for(&request).is_err() {
            return ServiceResponse::error(
                "invalid_response",
                "Codex harness response failed contract validation",
            );
        }
        bcode_plugin_sdk::harness::harness_frame(&response).unwrap_or_else(|_| {
            ServiceResponse::error("encode_failed", "Codex harness response encoding failed")
        })
    }

    fn handle(
        &mut self,
        request: &HarnessRequest,
        context: &NativeServiceContext,
    ) -> Result<HarnessServiceResponseKind, CodexError> {
        let instance = &request.instance;
        let configuration = config::Config::from_context(context)?;
        configuration.validate_instance(instance)?;
        match &request.kind {
            HarnessRequestKind::Inspect => {
                let launch = launch(instance, configuration.auth_working_directory(instance))?;
                let native_version = if let Some(version) = self.cached_inspect_version(instance) {
                    version
                } else {
                    let mut server = transport::AppServer::spawn(&launch)?;
                    let version = server.initialize(&launch)?;
                    self.record_inspect_version(instance, version.clone());
                    version
                };
                Ok(HarnessServiceResponseKind::Inspection {
                    response: HarnessInspection {
                        native_version,
                        executable_identity: instance.executable.clone(),
                        config_namespace: instance.config_namespace.clone(),
                        capabilities: capabilities(),
                    },
                })
            }
            HarnessRequestKind::Open { request: open } => {
                self.handle_open(instance, open, context, None)
            }
            HarnessRequestKind::Submit { target, submission } => {
                Ok(HarnessServiceResponseKind::Receipt {
                    response: self
                        .session(instance, confirmed(target)?)?
                        .submit(submission)?,
                })
            }
            HarnessRequestKind::Respond { target, response } => {
                self.session(instance, confirmed(target)?)?
                    .respond(response)?;
                Ok(HarnessServiceResponseKind::Acknowledged {
                    mutation_id: response.response_id.clone(),
                })
            }
            HarnessRequestKind::Interrupt { request: control } => {
                self.handle_interrupt(instance, control)
            }
            HarnessRequestKind::Close { request: control } => self.handle_close(instance, control),
            HarnessRequestKind::Configure { request: configure } => {
                self.handle_configure(instance, configure)
            }
            HarnessRequestKind::Observe { request: observe } => {
                self.handle_observe(instance, observe)
            }
            HarnessRequestKind::Reconcile { request: reconcile } => {
                let Some(binding) = &reconcile.binding else {
                    return Ok(HarnessServiceResponseKind::Reconciled {
                        response: HarnessReconciliation::Uncertain,
                    });
                };
                // Metadata-only read cannot establish whether an unacknowledged mutation was applied.
                if reconcile.submission_id.is_some() || reconcile.open_id.is_some() {
                    return Ok(HarnessServiceResponseKind::Reconciled {
                        response: HarnessReconciliation::Uncertain,
                    });
                }
                let status = self.session(instance, binding)?.reconcile()?;
                Ok(HarnessServiceResponseKind::Reconciled {
                    response: HarnessReconciliation::Known {
                        binding: binding.clone(),
                        receipt: None,
                        status,
                    },
                })
            }
            kind => self.handle_auth(instance, kind, context, &configuration),
        }
    }

    fn handle_auth(
        &mut self,
        instance: &HarnessInstance,
        kind: &HarnessRequestKind,
        context: &NativeServiceContext,
        configuration: &config::Config,
    ) -> Result<HarnessServiceResponseKind, CodexError> {
        match kind {
            HarnessRequestKind::AuthStatus { verify } => {
                if *verify {
                    return Err(CodexError::Unsupported);
                }
                if self.has_connected_session(instance) {
                    return Ok(HarnessServiceResponseKind::AuthStatus {
                        response: bcode_provider_auth_models::managed::ManagedAuthStatus {
                            namespace: bcode_provider_auth_models::managed::AuthNamespace {
                                plugin_id: PLUGIN_ID.to_owned(),
                                credential_namespace: instance.auth.credential_namespace.clone(),
                            },
                            custody: instance.auth.custody,
                            readiness: bcode_provider_auth_models::managed::AuthReadiness::Ready,
                        },
                        admission: None,
                    });
                }
                Ok(HarnessServiceResponseKind::AuthStatus {
                    response: self.auth_owner(instance, configuration)?.status()?,
                    admission: None,
                })
            }
            HarnessRequestKind::AuthBegin { request: auth }
            | HarnessRequestKind::AuthContinue { request: auth }
            | HarnessRequestKind::AuthCancel { request: auth }
                if auth.method_id == terminal_auth::NATIVE_LOGIN_METHOD =>
            {
                self.terminal_login_step(instance, kind, auth, configuration)
            }
            HarnessRequestKind::AuthBegin { request: auth } if auth.method_id == "api_key" => {
                let key = context
                    .credentials()
                    .get(&instance.auth.provider_id, "api_key")
                    .ok_or(CodexError::Configuration)?;
                let status = self.auth_owner(instance, configuration)?.vault_key(key)?;
                Ok(HarnessServiceResponseKind::AuthStep {
                    response: HarnessAuthStep {
                        flow_id: auth.flow_id.clone(),
                        status,
                        interaction: None,
                        complete: true,
                    },
                })
            }
            HarnessRequestKind::AuthBegin { request: auth } => {
                Ok(HarnessServiceResponseKind::AuthStep {
                    response: self
                        .auth_owner(instance, configuration)?
                        .begin(&auth.flow_id, &auth.method_id)?,
                })
            }
            HarnessRequestKind::AuthContinue { request: auth } => {
                let owner = self
                    .auth
                    .get_mut(&instance.instance_id)
                    .ok_or(CodexError::Stale)?;
                if owner.instance != *instance || auth.input.is_some() {
                    return Err(CodexError::Unsupported);
                }
                Ok(HarnessServiceResponseKind::AuthStep {
                    response: owner.auth.poll(&auth.flow_id)?,
                })
            }
            HarnessRequestKind::AuthCancel { request: auth } => {
                let owner = self
                    .auth
                    .get_mut(&instance.instance_id)
                    .ok_or(CodexError::Stale)?;
                if owner.instance != *instance {
                    return Err(CodexError::Stale);
                }
                Ok(HarnessServiceResponseKind::AuthStep {
                    response: owner.auth.cancel(&auth.flow_id)?,
                })
            }
            _ => Err(CodexError::Unsupported),
        }
    }

    /// Client-terminal login flow: the client runs the prepared `codex login` plan and the
    /// plugin only reinspects native readiness. Exit of the native process is not readiness.
    fn terminal_login_step(
        &mut self,
        instance: &HarnessInstance,
        kind: &HarnessRequestKind,
        auth: &bcode_harness_models::HarnessAuthRequest,
        configuration: &config::Config,
    ) -> Result<HarnessServiceResponseKind, CodexError> {
        use bcode_provider_auth_models::managed::{
            AuthNamespace, AuthReadiness, ManagedAuthStatus, SensitiveAuthInteraction,
        };
        if auth.input.is_some() || instance.auth.custody != AuthCustodyMode::NativeManaged {
            return Err(CodexError::Unsupported);
        }
        match kind {
            HarnessRequestKind::AuthBegin { .. } => {
                if let Some(retained) = self.terminal_flows.get(&auth.flow_id) {
                    if retained != instance {
                        return Err(CodexError::Stale);
                    }
                } else {
                    if self.terminal_flows.len() >= 32 {
                        return Err(CodexError::Bounds);
                    }
                    self.terminal_flows
                        .insert(auth.flow_id.clone(), instance.clone());
                }
            }
            HarnessRequestKind::AuthCancel { .. } => {
                if self.terminal_flows.get(&auth.flow_id) != Some(instance) {
                    return Err(CodexError::Stale);
                }
                self.terminal_flows.remove(&auth.flow_id);
                // Cancels this local flow only, never shared native credentials.
                return Ok(HarnessServiceResponseKind::AuthStep {
                    response: HarnessAuthStep {
                        flow_id: auth.flow_id.clone(),
                        complete: true,
                        interaction: None,
                        status: ManagedAuthStatus {
                            namespace: AuthNamespace {
                                plugin_id: PLUGIN_ID.to_owned(),
                                credential_namespace: instance.auth.credential_namespace.clone(),
                            },
                            custody: AuthCustodyMode::NativeManaged,
                            readiness: AuthReadiness::Unknown,
                        },
                    },
                });
            }
            _ => {
                if self.terminal_flows.get(&auth.flow_id) != Some(instance) {
                    return Err(CodexError::Stale);
                }
            }
        }
        // A fresh inspection process: the native login wrote credentials outside this one.
        self.auth.remove(&instance.instance_id);
        let status = self.auth_owner(instance, configuration)?.status()?;
        let complete = status.readiness == AuthReadiness::Ready;
        if complete {
            self.terminal_flows.remove(&auth.flow_id);
        }
        Ok(HarnessServiceResponseKind::AuthStep {
            response: HarnessAuthStep {
                flow_id: auth.flow_id.clone(),
                status,
                complete,
                interaction: (!complete).then(|| SensitiveAuthInteraction::NativeHandoff {
                    request_id: auth.flow_id.clone(),
                }),
            },
        })
    }

    pub(crate) fn handle_open(
        &mut self,
        instance: &HarnessInstance,
        open: &HarnessOpenRequest,
        context: &NativeServiceContext,
        selection: Option<&bcode_harness_models::HarnessModelSelection>,
    ) -> Result<HarnessServiceResponseKind, CodexError> {
        if let Some(owner) = self.owners.get(&open.session_id) {
            if owner.instance != *instance
                || owner.open != *open
                || owner.selection.as_ref() != selection
            {
                return Err(CodexError::Stale);
            }
            return owner
                .session
                .as_ref()
                .map(|session| HarnessServiceResponseKind::Opened {
                    response: session.binding().clone(),
                })
                .ok_or(CodexError::Uncertain);
        }
        if self.owners.len() >= 32 {
            // Fully released owners are physical history only; evict them before refusing.
            self.owners
                .retain(|_, owner| owner.session.is_some() || owner.released.is_none());
            if self.owners.len() >= 32 {
                return Err(CodexError::Bounds);
            }
        }
        let mut launch = launch(instance, &open.working_directory)?;
        // Bcode's instructions, given on every start and resume: native keeps them per process.
        launch.developer_instructions = open.context.as_ref().map(|context| context.text.clone());
        let binding = open
            .resume
            .clone()
            .unwrap_or_else(|| HarnessSessionBinding {
                schema_version: HARNESS_SCHEMA_VERSION,
                session_id: open.session_id.clone(),
                instance_id: instance.instance_id.clone(),
                native_session_id: open.open_id.clone(),
                native_version: "unverified-app-server-v2".to_owned(),
                generation: open.generation,
            });
        let key = if instance.auth.custody == AuthCustodyMode::VaultManaged {
            Some(
                context
                    .credentials()
                    .get(&instance.auth.provider_id, "api_key")
                    .ok_or(CodexError::Configuration)?,
            )
        } else {
            None
        };
        // Retain an uncertain open before any native mutation; identical retry never spawns again.
        let mut owner = Owner::new(instance, open);
        owner.selection = selection.cloned();
        self.owners.insert(open.session_id.clone(), owner);
        let session = CodexSession::open_with_tools(
            &launch,
            binding,
            open.resume.is_some(),
            key,
            open.parent_assistance.as_ref(),
            selection.map(|selection| selection.model_id.as_str()),
            &open.bridged_tools,
        )?;
        let binding = session.binding().clone();
        let owner = self
            .owners
            .get_mut(&open.session_id)
            .ok_or(CodexError::Stale)?;
        owner.effective_model = session.model().map(str::to_owned);
        owner.session = Some(session);
        Ok(HarnessServiceResponseKind::Opened { response: binding })
    }

    fn tool_queue_service(&mut self, context: &NativeServiceContext) -> ServiceResponse {
        use bcode_harness_models::{
            MAX_MANAGED_TOOL_MESSAGE_BYTES, ManagedToolQueueRequest as Request,
            ManagedToolQueueResponse as Response,
        };
        if context.request.payload.len() > MAX_MANAGED_TOOL_MESSAGE_BYTES
            || context.cancellation.is_cancelled()
        {
            return bcode_plugin_sdk::harness::harness_frame(&Response::Rejected)
                .unwrap_or_else(|_| ServiceResponse::error("invalid_request", "Queue rejected"));
        }
        let result = (|| {
            let request = bcode_harness_models::decode_tool_queue_request(
                &context.request.operation,
                &context.request.payload,
            )
            .ok()?;
            if request.validate().is_err() || request.operation() != context.request.operation {
                return None;
            }
            let scope = request.scope();
            let owner = self.owners.get_mut(&scope.session_id)?;
            if owner.open.generation != scope.generation {
                return None;
            }
            let session = owner.session.as_mut()?;
            match request {
                Request::Bind { scope } => {
                    session.bind_tool_queue(scope).then_some(Response::Bound)
                }
                Request::Drain { scope } => session
                    .drain_tool_queue(&scope)
                    .map(|requests| Response::Requests { requests }),
                Request::Complete { scope, response } => session
                    .complete_tool_queue(&scope, response)
                    .map(|()| Response::Completed),
                Request::Revoke { scope } => session
                    .revoke_tool_queue(&scope)
                    .then_some(Response::Revoked),
            }
        })()
        .unwrap_or(Response::Rejected);
        bcode_plugin_sdk::harness::harness_frame(&result)
            .unwrap_or_else(|_| ServiceResponse::error("invalid_request", "Queue rejected"))
    }

    fn handle_close(
        &mut self,
        instance: &HarnessInstance,
        control: &HarnessControlRequest,
    ) -> Result<HarnessServiceResponseKind, CodexError> {
        let binding = confirmed(&control.target)?;
        let owner = self
            .owners
            .get_mut(&binding.session_id)
            .ok_or(CodexError::Uncertain)?;
        if owner.instance != *instance {
            return Err(CodexError::Stale);
        }
        if let Some((released, _)) = &owner.released {
            // An identical retry returns the recorded acknowledgement; never close twice.
            return if released == control {
                Ok(HarnessServiceResponseKind::Acknowledged {
                    mutation_id: control.mutation_id.clone(),
                })
            } else {
                Err(CodexError::Stale)
            };
        }
        let session = owner.session.as_ref().ok_or(CodexError::Uncertain)?;
        if session.binding() != binding {
            return Err(CodexError::Stale);
        }
        // Closing transport is not cancellation, settlement, or permission to repeat mutations.
        // Dropping the session fences the transport; its supervisor kills and reaps the child.
        let reaped = session.reap_flag();
        owner.session.take();
        owner.released = Some((control.clone(), reaped));
        Ok(HarnessServiceResponseKind::Acknowledged {
            mutation_id: control.mutation_id.clone(),
        })
    }

    fn handle_configure(
        &mut self,
        instance: &HarnessInstance,
        configure: &HarnessConfigureRequest,
    ) -> Result<HarnessServiceResponseKind, CodexError> {
        let binding = confirmed(&configure.target)?;
        self.session(instance, binding)?;
        let owner = self
            .owners
            .get_mut(&binding.session_id)
            .ok_or(CodexError::Stale)?;
        if let Some((retained, result)) = owner.configures.get(&configure.mutation_id) {
            if retained != configure {
                return Err(CodexError::Stale);
            }
            (*result)?;
            return Ok(HarnessServiceResponseKind::Acknowledged {
                mutation_id: configure.mutation_id.clone(),
            });
        }
        if owner.configures.len() >= MAX_RETAINED_CONFIGURES {
            owner.configures.pop_first();
        }
        // Retain uncertainty before delivery; an identical retry never re-sends.
        owner.configures.insert(
            configure.mutation_id.clone(),
            (configure.clone(), Err(CodexError::Uncertain)),
        );
        let result = owner
            .session
            .as_mut()
            .ok_or(CodexError::Uncertain)?
            .configure(&configure.setting);
        owner
            .configures
            .insert(configure.mutation_id.clone(), (configure.clone(), result));
        result?;
        Ok(HarnessServiceResponseKind::Acknowledged {
            mutation_id: configure.mutation_id.clone(),
        })
    }

    fn handle_interrupt(
        &mut self,
        instance: &HarnessInstance,
        control: &HarnessControlRequest,
    ) -> Result<HarnessServiceResponseKind, CodexError> {
        let binding = confirmed(&control.target)?;
        self.session(instance, binding)?;
        let owner = self
            .owners
            .get_mut(&binding.session_id)
            .ok_or(CodexError::Stale)?;
        if let Some((mutation_id, result)) = &owner.interrupt {
            if *mutation_id == control.mutation_id {
                (*result)?;
                return Ok(HarnessServiceResponseKind::Acknowledged {
                    mutation_id: control.mutation_id.clone(),
                });
            }
            // A later interrupt identity targets whatever turn is active now; a still-running
            // previous attempt with an uncertain outcome keeps fencing.
            if result.is_err_and(|error| error == CodexError::Uncertain) {
                return Err(CodexError::Uncertain);
            }
        }
        owner.interrupt = Some((control.mutation_id.clone(), Err(CodexError::Uncertain)));
        let result = owner
            .session
            .as_mut()
            .ok_or(CodexError::Uncertain)?
            .interrupt_active(binding.generation);
        owner.interrupt = Some((control.mutation_id.clone(), result));
        result?;
        Ok(HarnessServiceResponseKind::Acknowledged {
            mutation_id: control.mutation_id.clone(),
        })
    }

    fn handle_observe(
        &mut self,
        instance: &HarnessInstance,
        observe: &HarnessObserveRequest,
    ) -> Result<HarnessServiceResponseKind, CodexError> {
        let binding = confirmed(&observe.target)?;
        self.session(instance, binding)?;
        let owner = self
            .owners
            .get_mut(&binding.session_id)
            .ok_or(CodexError::Stale)?;
        if let Some((after, page)) = &owner.previous
            && observe.after == *after
            && observe.after != owner.next
        {
            // Exact retry of the last retained page.
            return Ok(HarnessServiceResponseKind::Observations {
                response: page.clone(),
            });
        }
        if observe.after != owner.next {
            return Err(CodexError::Uncertain);
        }
        let session = owner.session.as_mut().ok_or(CodexError::Uncertain)?;
        if let Some(retention) = &observe.retention {
            session.apply_retention(retention)?;
        }
        let (observations, completeness) = session.observe(usize::from(observe.limit.min(32)))?;
        let status = session.status();
        let hydration_requests = session.hydration_requests();
        let inventory_page = session.take_inventory_page();
        let live = session.take_live();
        if !live.is_empty() {
            owner.last_live_flush = Some(Instant::now());
        }
        // A page with nothing to transfer (idle waits and live-only streaming pages) carries
        // no retention page and keeps the existing cursor, so identical empty pages need no
        // canonical commit. Evidence, requests and gaps keep the exact retention protocol.
        let transfers = !observations.is_empty()
            || !hydration_requests.is_empty()
            || inventory_page.is_some()
            || completeness == bcode_harness_models::HarnessCompleteness::Gap;
        if !transfers {
            return Ok(HarnessServiceResponseKind::Observations {
                response: HarnessObservationPage {
                    live,
                    retention: None,
                    hydration_requests,
                    inventory_page,
                    observations,
                    next_after: owner.next.clone(),
                    completeness,
                    status,
                },
            });
        }
        let retention = Some(session.retention_page(&observations)?);
        owner.page_number = owner.page_number.checked_add(1).ok_or(CodexError::Bounds)?;
        let next_after = Some(format!(
            "codex-page-{}-{}",
            binding.generation, owner.page_number
        ));
        let page = HarnessObservationPage {
            live,
            retention,
            hydration_requests,
            inventory_page,
            observations,
            next_after: next_after.clone(),
            completeness,
            status,
        };
        // Retries re-deliver durable content only; live text is offered once.
        let mut retained = page.clone();
        retained.live = Vec::new();
        owner.previous = Some((observe.after.clone(), retained));
        owner.next = next_after;
        Ok(HarnessServiceResponseKind::Observations { response: page })
    }

    fn has_connected_session(&self, instance: &HarnessInstance) -> bool {
        self.owners.values().any(|owner| {
            owner.instance.executable == instance.executable
                && owner.instance.config_namespace == instance.config_namespace
                && owner.instance.auth == instance.auth
                && owner
                    .session
                    .as_ref()
                    .is_some_and(CodexSession::is_connected)
        })
    }

    fn cached_inspect_version(&self, instance: &HarnessInstance) -> Option<String> {
        if let Some(version) = self.owners.values().find_map(|owner| {
            if owner.instance.executable == instance.executable
                && owner.instance.config_namespace == instance.config_namespace
            {
                owner
                    .session
                    .as_ref()
                    .filter(|session| session.is_connected())
                    .map(|session| session.binding().native_version.clone())
            } else {
                None
            }
        }) {
            return Some(version);
        }
        let key = (
            instance.executable.clone(),
            instance.config_namespace.clone(),
        );
        self.cached_inspect
            .get(&key)
            .filter(|(at, _)| at.elapsed() < INSPECT_CACHE_TTL)
            .map(|(_, version)| version.clone())
    }

    fn record_inspect_version(&mut self, instance: &HarnessInstance, version: String) {
        if self.cached_inspect.len() >= 32 {
            self.cached_inspect.pop_first();
        }
        self.cached_inspect.insert(
            (
                instance.executable.clone(),
                instance.config_namespace.clone(),
            ),
            (Instant::now(), version),
        );
    }

    fn session(
        &mut self,
        instance: &HarnessInstance,
        binding: &HarnessSessionBinding,
    ) -> Result<&mut CodexSession, CodexError> {
        let owner = self
            .owners
            .get_mut(&binding.session_id)
            .ok_or(CodexError::Uncertain)?;
        if owner.instance != *instance {
            return Err(CodexError::Stale);
        }
        let session = owner.session.as_mut().ok_or(CodexError::Uncertain)?;
        if session.binding() != binding {
            return Err(CodexError::Stale);
        }
        Ok(session)
    }

    fn auth_owner(
        &mut self,
        instance: &HarnessInstance,
        configuration: &config::Config,
    ) -> Result<&mut CodexAuth, CodexError> {
        if !self.auth.contains_key(&instance.instance_id) {
            if self.auth.len() >= 16 {
                return Err(CodexError::Bounds);
            }
            // Never inherit the plugin process cwd.
            let cwd = configuration.auth_working_directory(instance);
            let auth = CodexAuth::open(&launch(instance, cwd)?, instance.auth.clone())?;
            self.auth.insert(
                instance.instance_id.clone(),
                AuthOwner {
                    instance: instance.clone(),
                    auth,
                },
            );
        }
        let owner = self
            .auth
            .get_mut(&instance.instance_id)
            .ok_or(CodexError::Stale)?;
        if owner.instance != *instance {
            return Err(CodexError::Stale);
        }
        Ok(&mut owner.auth)
    }
}

const fn failure(error: CodexError) -> HarnessFailure {
    match error {
        CodexError::Stale => HarnessFailure::StaleGeneration,
        CodexError::Unsupported => HarnessFailure::Unsupported,
        CodexError::Configuration | CodexError::Bounds | CodexError::Protocol => {
            HarnessFailure::InvalidRequest
        }
        CodexError::Rejected => HarnessFailure::Policy,
        CodexError::Disconnected => HarnessFailure::Unavailable,
        CodexError::Uncertain => HarnessFailure::Uncertain,
    }
}

const fn confirmed(target: &HarnessSessionTarget) -> Result<&HarnessSessionBinding, CodexError> {
    match target {
        HarnessSessionTarget::Confirmed { session: binding } => Ok(binding),
        HarnessSessionTarget::Prepared { .. } => Err(CodexError::Unsupported),
    }
}

pub(crate) fn launch(instance: &HarnessInstance, cwd: &str) -> Result<Launch, CodexError> {
    if instance.auth.provider_id != AUTH_PROVIDER_ID
        || instance.config_namespace != instance.auth.credential_namespace
        || instance.auth.custody == AuthCustodyMode::External
    {
        return Err(CodexError::Configuration);
    }
    Ok(Launch {
        executable: PathBuf::from(&instance.executable),
        codex_home: PathBuf::from(&instance.config_namespace),
        working_directory: PathBuf::from(cwd),
        ephemeral_credentials: instance.auth.custody == AuthCustodyMode::VaultManaged,
        timeout: Duration::from_secs(30),
        developer_instructions: None,
    })
}

pub(crate) fn capabilities() -> HarnessCapabilities {
    let constrained = |constraint: &str| HarnessCapability {
        support: HarnessSupportLevel::Constrained,
        constraints: vec![constraint.to_owned()],
    };
    let unsupported = || HarnessCapability {
        support: HarnessSupportLevel::Unsupported,
        constraints: Vec::new(),
    };
    HarnessCapabilities {
        model_switch: constrained(
            "Native thread/settings/update model key for subsequent turns; acknowledgement is the native response, not proof a later turn used it",
        ),
        permission_mode: constrained(
            "default=untrusted approval with the opening sandbox; accept_edits=on-request approval with workspace-write sandbox; plan=native plan collaboration mode; applies to subsequent turns",
        ),
        resume: constrained(
            "Exact binding and thread identity; recorded binding version retained across native CLI upgrades; native thread/resume without history replay",
        ),
        steering: constrained(
            "Expected native turn ID required; NextTurn admitted after observed completion of the previous accepted turn with no pending callback, or on an idle resumed thread",
        ),
        approval: constrained(
            "Exact generation callback; file approval requires retained bounded native diff; root/network/additional-permission grants declined",
        ),
        questions: constrained(
            "One question per callback; multiple-question responses unsupported",
        ),
        assistance: constrained(
            "Explicit bcode_parent_assistance native dynamic tool only; host authorizes response",
        ),
        interrupt: constrained("Requires retained active turn; acknowledgment is not settlement"),
        authoritative_settlement: constrained(
            "Exact correlated successful native turn, verified multi_agent=false and no gap; never assignment acceptance",
        ),
        background_continuation: unsupported(),
        authentication: constrained(
            "Native browser/device; scoped vault key requires verified ephemeral mode; no remote verification",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_harness_models::HarnessPreparedSession;
    #[test]
    fn prepared_target_is_not_promoted_to_an_invented_codex_thread() {
        let target = HarnessSessionTarget::Prepared {
            session: HarnessPreparedSession {
                open_id: "open".into(),
                session_id: "session".into(),
                instance_id: "instance".into(),
                generation: 1,
                native_version: "0.0.0".into(),
                requested_native_session_id: None,
            },
        };
        assert_eq!(confirmed(&target), Err(CodexError::Unsupported));
    }

    #[test]
    fn configuration_capabilities_are_declared_with_constraints() {
        let declared = capabilities();
        assert_eq!(
            declared.model_switch.support,
            HarnessSupportLevel::Constrained
        );
        assert_eq!(
            declared.permission_mode.support,
            HarnessSupportLevel::Constrained
        );
        assert_eq!(
            declared.background_continuation.support,
            HarnessSupportLevel::Unsupported
        );
    }

    #[test]
    fn manifest_declares_tool_queue_service_and_managed_tools_coverage() {
        let manifest = include_str!("../bcode-plugin.toml");
        let mut services = Vec::new();
        let mut in_service = false;
        let mut current_interface = None;
        let mut current_class = None;
        let mut in_managed_tools = false;
        let mut in_covered_tools = false;
        let mut covered_tools = Vec::new();
        let mut has_bridge_prefix = false;

        for raw_line in manifest.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') {
                if in_service && let Some(id) = current_interface.take() {
                    services.push((id, current_class.take()));
                }
                in_service = line == "[[services]]";
                in_managed_tools = line == "[managed_tools]";
                in_covered_tools = false;
                continue;
            }
            if in_service {
                if let Some(value) = line.strip_prefix("interface_id") {
                    current_interface = value
                        .split_once('=')
                        .map(|(_, rhs)| rhs.trim().trim_matches('"').to_owned());
                } else if let Some(value) = line.strip_prefix("class") {
                    current_class = value
                        .split_once('=')
                        .map(|(_, rhs)| rhs.trim().trim_matches('"').to_owned());
                }
            } else if in_managed_tools {
                if line.starts_with("bridge_tool_prefix") {
                    has_bridge_prefix = true;
                } else if let Some(rest) = line.strip_prefix("covered_tools") {
                    in_covered_tools = true;
                    if let Some((_, rhs)) = rest.split_once('=') {
                        for part in rhs.split('"').skip(1).step_by(2) {
                            covered_tools.push(part.to_owned());
                        }
                        if rhs.contains(']') {
                            in_covered_tools = false;
                        }
                    }
                } else if in_covered_tools {
                    for part in line.split('"').skip(1).step_by(2) {
                        covered_tools.push(part.to_owned());
                    }
                    if line.contains(']') {
                        in_covered_tools = false;
                    }
                }
            }
        }
        if in_service && let Some(id) = current_interface.take() {
            services.push((id, current_class.take()));
        }

        assert!(services.iter().any(|(id, class)| {
            id == bcode_harness_models::tool_queue_contract::INTERFACE_ID.as_str()
                && class.as_deref() == Some("service")
        }));
        assert!(!has_bridge_prefix);
        assert_eq!(
            covered_tools,
            vec![
                "shell.run",
                "filesystem.write",
                "filesystem.edit",
                "filesystem.multi_edit",
                "web.search",
            ]
        );
    }

    #[test]
    fn tool_queue_service_rejects_unknown_session_oversized_and_cancelled_requests() {
        use bcode_harness_models::{
            MAX_MANAGED_TOOL_MESSAGE_BYTES, ManagedToolQueueRequest, ManagedToolQueueResponse,
            ManagedToolQueueScope,
        };
        let plugin = CodexHarnessPlugin::default();
        let scope = ManagedToolQueueScope {
            session_id: "missing-session".into(),
            generation: 1,
            bridge_id: "bridge-1".into(),
        };
        let payload =
            bcode_harness_models::encode_tool_queue_request(&ManagedToolQueueRequest::Bind {
                scope,
            })
            .unwrap();
        let make_ctx = |operation: &str, payload: Vec<u8>, cancelled: bool| {
            let cancellation = bcode_plugin_sdk::ServiceCancellation::default();
            if cancelled {
                cancellation.cancel();
            }
            NativeServiceContext {
                plugin_id: PLUGIN_ID.into(),
                request: bcode_plugin_sdk::ServiceRequest {
                    interface_id: bcode_harness_models::tool_queue_contract::INTERFACE_ID
                        .as_str()
                        .into(),
                    operation: operation.into(),
                    payload,
                },
                config: bcode_plugin_sdk::PluginConfigContext::default(),
                events: bcode_plugin_sdk::ServiceEventEmitter::default(),
                cancellation,
                bridge: bcode_plugin_sdk::ServiceBridge::default(),
                transient_progress_limits: bcode_plugin_sdk::TransientProgressLimits::default(),
            }
        };
        for ctx in [
            make_ctx("bind", payload.clone(), false),
            make_ctx("drain", payload.clone(), false),
            make_ctx("bind", payload, true),
            make_ctx(
                "bind",
                vec![b'x'; MAX_MANAGED_TOOL_MESSAGE_BYTES + 1],
                false,
            ),
            make_ctx("bind", b"not-json".to_vec(), false),
        ] {
            let response = plugin.invoke_service_concurrent(ctx);
            assert!(response.error.is_none());
            let decoded: ManagedToolQueueResponse =
                bcode_harness_models::decode_response_frame(&response.payload).unwrap();
            assert_eq!(decoded, ManagedToolQueueResponse::Rejected);
        }
    }
}

// One declaration serves bundled and native packaging; implementations export no ABI symbols.
bcode_plugin_sdk::define_plugin!(concurrent CodexHarnessPlugin, include_str!("../bcode-plugin.toml"));
