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

pub use display::approval_display;

use auth::CodexAuth;
use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HarnessAuthStep, HarnessCandidatesRequest, HarnessCandidatesResponse,
    HarnessCapabilities, HarnessCapability, HarnessConfigureRequest, HarnessControlRequest,
    HarnessFailure, HarnessInspection, HarnessInstance, HarnessLoginReply, HarnessLoginRequest,
    HarnessModelsRequest, HarnessModelsResponse, HarnessObservationPage, HarnessObserveRequest,
    HarnessOpenRequest, HarnessOperation, HarnessPrepareCandidateRequest,
    HarnessPrepareCandidateResponse, HarnessReconciliation, HarnessRecoveryRequest,
    HarnessRecoveryResponse, HarnessRequest, HarnessRequestKind, HarnessServiceResponse,
    HarnessServiceResponseKind, HarnessSessionBinding, HarnessSessionTarget, HarnessSupportLevel,
    ManagedToolQueueRequest, ManagedToolQueueResponse,
};
use bcode_model_provider_runtime::RetainedRuntime;
use bcode_plugin_sdk::activation;
use bcode_plugin_sdk::definition::invocation_services::ConfiguredCredentials;
use bcode_plugin_sdk::definition::product_service_context;
use bcode_plugin_sdk::harness::{
    RetryMemory, ToolQueueAttempt, admit_harness_request, hold_tool_queue_drain,
};
use bcode_plugin_sdk::{
    NativeServiceContext, PluginCredentialError, ServiceCancellation, ServiceEventEmitter,
};
use bcode_provider_auth_models::managed::AuthCustodyMode;
use bmux_plugin_sdk::author::{self, Call, Declarations, Error, Plugin};
use session::CodexSession;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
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
/// Time allowed for all native calls of one sign-in step together, including the start of its
/// app-server. With the wait for a lost app-server to end ([`recovery::REAP_WAIT`]) it stays below
/// the 30 seconds the host allows, so that the host still learns how the step ended.
const AUTH_STEP_TIMEOUT: Duration = Duration::from_secs(25);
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
    configures: RetryMemory<(HarnessConfigureRequest, Result<(), CodexError>)>,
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
            configures: RetryMemory::new(MAX_RETAINED_CONFIGURES),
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

/// The synchronous owner of the native Codex processes.
///
/// The host must admit and retain
/// mutations and suppress sensitive traces before invoking this boundary. Serialization is not a
/// grant of execution authority.
///
/// Operations wait for native processes, so the plugin runs them off the host's executor.
#[derive(Default)]
pub struct CodexHarness {
    state: Mutex<PluginState>,
    /// Set once the plugin is released: waits end early and no operation starts anything.
    closed: AtomicBool,
}

/// The Codex harness plugin.
#[derive(Default)]
pub struct CodexHarnessPlugin {
    harness: Arc<CodexHarness>,
    runtime: RetainedRuntime,
}

impl Plugin for CodexHarnessPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn bcode_harness_models::contract::v1::Harness>()
            .provide::<dyn bcode_harness_models::candidates_contract::v1::HarnessCandidates>()
            .provide::<dyn bcode_harness_models::models_contract::v1::HarnessModels>()
            .provide::<dyn bcode_harness_models::terminal_auth_contract::v1::HarnessTerminalAuth>()
            .provide::<dyn bcode_harness_models::tool_queue_contract::v1::HarnessToolQueue>()
            .provide::<dyn bcode_harness_models::recovery_contract::v1::HarnessRecovery>()
            .extend::<activation::point::Point>();
    }

    async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
        self.harness.close();
        let harness = Arc::clone(&self.harness);
        self.runtime
            .release_after(move || harness.release(), Duration::from_secs(5))
            .await
            .map_err(|error| Error::failed(error.to_string()))
    }
}

/// The Codex API key an instance may use, contributed at activation.
impl activation::point::Behavior for CodexHarnessPlugin {
    fn contributions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<activation::ActivationContributions>> + Send {
        std::future::ready(activation::contributions(&[], &[auth_contribution()]))
    }
}

/// Native custody is handled by managed auth, not an empty vault enrollment.
fn auth_contribution() -> bcode_provider_auth_models::AuthProviderContribution {
    use bcode_provider_auth_models::{
        AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION, AuthMethodContribution,
        AuthProviderContribution, AuthSecretField, AuthSecretValidation,
    };
    AuthProviderContribution {
        purpose: bcode_provider_auth_models::AuthProviderPurpose::Bcode,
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
    }
}

/// Whether `instance` signs in with a key Bcode keeps.
fn uses_key(instance: &HarnessInstance) -> bool {
    instance.auth.custody == AuthCustodyMode::VaultManaged
}

/// Whether serving `request` hands the native process a key.
fn needs_key(request: &HarnessRequest) -> bool {
    match &request.kind {
        HarnessRequestKind::Open { .. } => uses_key(&request.instance),
        HarnessRequestKind::AuthBegin { request } => request.method_id == "api_key",
        _ => false,
    }
}

/// The key a request hands the native process, or why there is none.
pub type Key<'a> = Result<&'a str, CodexError>;

/// The credentials configured for `instance`'s provider, and which provider it is.
///
/// A key that did not resolve is told apart from one nobody configured: the user has to mend the
/// first, and it is not the fault of the request.
async fn configured_key(
    context: &NativeServiceContext,
    instance: &HarnessInstance,
) -> Result<(String, ConfiguredCredentials), CodexError> {
    let provider = instance.auth.provider_id.clone();
    let credentials = context
        .host
        .configured_credentials([(provider.as_str(), "api_key")])
        .await
        .map_err(|error| match error {
            PluginCredentialError::Unresolved { .. } => CodexError::Credential,
            PluginCredentialError::Unavailable
            | PluginCredentialError::InvalidIdentifier { .. } => CodexError::Configuration,
        })?;
    Ok((provider, credentials))
}

fn state_unavailable() -> Error {
    Error::service("unavailable", "Codex harness state unavailable")
}

bcode_plugin_sdk::harness_provider!(CodexHarnessPlugin, serve);

impl CodexHarnessPlugin {
    /// Run `work` off the host's executor with the settings, credentials and cancellation of
    /// the invocation `cx` serves.
    ///
    /// The work gets the configured key of `key_of`'s provider: it is read from the host here,
    /// before the work takes a thread and the plugin's state.
    ///
    /// Work outlives an abandoned wait: a native mutation in progress is always recorded.
    async fn run<T: Send + 'static>(
        &self,
        cx: &Call,
        interface_id: &str,
        operation: &str,
        key_of: Option<&HarnessInstance>,
        work: impl FnOnce(&CodexHarness, &NativeServiceContext, Key<'_>) -> author::Result<T>
        + Send
        + 'static,
    ) -> author::Result<T> {
        let context = product_service_context(
            cx,
            PLUGIN_ID,
            interface_id,
            operation,
            ServiceEventEmitter::default(),
        )?;
        let key = match key_of {
            Some(instance) => configured_key(&context, instance).await,
            None => Err(CodexError::Configuration),
        };
        let harness = Arc::clone(&self.harness);
        self.runtime
            .run_blocking(move || {
                work(
                    &harness,
                    &context,
                    key.as_ref()
                        .map_err(|error| *error)
                        .and_then(|(provider, key)| {
                            key.get(provider, "api_key")
                                .ok_or(CodexError::Configuration)
                        }),
                )
            })
            .await
            .map_err(|_| state_unavailable())?
    }

    async fn serve(
        &self,
        cx: &Call,
        operation: HarnessOperation,
        request: HarnessRequest,
    ) -> author::Result<HarnessServiceResponse> {
        admit_harness_request(&request, operation, PLUGIN_ID)?;
        self.run(
            cx,
            bcode_harness_models::contract::INTERFACE_ID_STR,
            operation.as_str(),
            needs_key(&request).then_some(&request.instance.clone()),
            move |harness, context, key| harness.serve(&request, context, key),
        )
        .await
    }

    /// Serve one tool queue request; a drain the host lets wait is held, without a thread or the
    /// state lock, until a request is queued or the binding ends.
    async fn serve_tool_queue(
        &self,
        cx: &Call,
        operation: &str,
        request: ManagedToolQueueRequest,
    ) -> author::Result<ManagedToolQueueResponse> {
        if request.validate().is_err() || request.operation() != operation {
            return Ok(ManagedToolQueueResponse::Rejected);
        }
        let context = product_service_context(
            cx,
            PLUGIN_ID,
            bcode_harness_models::tool_queue_contract::INTERFACE_ID_STR,
            operation,
            ServiceEventEmitter::default(),
        )?;
        let harness = Arc::clone(&self.harness);
        let cancellation = cx.cancellation().cloned().unwrap_or_default();
        let hold = Duration::from_millis(u64::from(request.wait_millis()));
        self.runtime
            .get()
            .map_err(|_| state_unavailable())?
            .execute(async move {
                hold_tool_queue_drain(
                    || {
                        let (harness, request) = (Arc::clone(&harness), request.clone());
                        let invocation = context.cancellation.clone();
                        let look = tokio::task::spawn_blocking(move || {
                            harness.attempt_tool_queue(request, &invocation)
                        });
                        async move { look.await.map_err(|_| state_unavailable())? }
                    },
                    tokio::time::sleep(hold),
                    &cancellation,
                )
                .await
            })
            .await
            .map_err(|_| state_unavailable())?
    }

    async fn serve_models(
        &self,
        cx: &Call,
        operation: &str,
        request: HarnessModelsRequest,
    ) -> author::Result<HarnessModelsResponse> {
        if request.validate().is_err()
            || request.instance.plugin_id != PLUGIN_ID
            || request.kind.operation() != operation
        {
            return Err(Error::service(
                "invalid_request",
                "Model contract or operation mismatch",
            ));
        }
        self.run(
            cx,
            bcode_harness_models::models_contract::INTERFACE_ID_STR,
            operation,
            (matches!(
                request.kind,
                bcode_harness_models::HarnessModelsRequestKind::OpenSelected { .. }
            ) && uses_key(&request.instance))
            .then_some(&request.instance.clone()),
            move |harness, context, key| harness.lock()?.serve_models(&request, context, key),
        )
        .await
    }

    async fn serve_recovery(
        &self,
        cx: &Call,
        operation: bmux_plugin_sdk::OperationId,
        request: HarnessRecoveryRequest,
    ) -> author::Result<HarnessRecoveryResponse> {
        self.run(
            cx,
            bcode_harness_models::recovery_contract::INTERFACE_ID_STR,
            operation.clone().as_str(),
            None,
            move |harness, context, _| {
                harness
                    .lock()?
                    .recovery_evidence(operation.as_str(), request, context)
                    .map_err(|_| {
                        Error::service(
                            "recovery_unavailable",
                            "Exact recovery evidence unavailable",
                        )
                    })
            },
        )
        .await
    }
}

/// Discovery probes installations only; it neither reads nor waits for the retained sessions.
impl bcode_harness_models::candidates_contract::v1::HarnessCandidates for CodexHarnessPlugin {
    async fn discover_candidates(
        &self,
        cx: &Call,
        request: HarnessCandidatesRequest,
    ) -> author::Result<HarnessCandidatesResponse> {
        self.run(
            cx,
            bcode_harness_models::candidates_contract::INTERFACE_ID_STR,
            bcode_harness_models::candidates_contract::OP_DISCOVER_CANDIDATES.as_str(),
            None,
            move |_, _, _| candidates::discover_response(&request),
        )
        .await
    }

    async fn prepare_candidate(
        &self,
        cx: &Call,
        request: HarnessPrepareCandidateRequest,
    ) -> author::Result<HarnessPrepareCandidateResponse> {
        self.run(
            cx,
            bcode_harness_models::candidates_contract::INTERFACE_ID_STR,
            bcode_harness_models::candidates_contract::OP_PREPARE_CANDIDATE.as_str(),
            None,
            move |_, _, _| candidates::prepare_response(&request),
        )
        .await
    }
}

impl bcode_harness_models::models_contract::v1::HarnessModels for CodexHarnessPlugin {
    async fn discover_models(
        &self,
        cx: &Call,
        request: HarnessModelsRequest,
    ) -> author::Result<HarnessModelsResponse> {
        self.serve_models(
            cx,
            bcode_harness_models::models_contract::OP_DISCOVER_MODELS.as_str(),
            request,
        )
        .await
    }

    async fn open_selected(
        &self,
        cx: &Call,
        request: HarnessModelsRequest,
    ) -> author::Result<HarnessModelsResponse> {
        self.serve_models(
            cx,
            bcode_harness_models::models_contract::OP_OPEN_SELECTED.as_str(),
            request,
        )
        .await
    }
}

/// Explicit native login preparation; it logs nothing in and needs no plugin state.
impl bcode_harness_models::terminal_auth_contract::v1::HarnessTerminalAuth for CodexHarnessPlugin {
    async fn prepare_login(
        &self,
        cx: &Call,
        request: HarnessLoginRequest,
    ) -> author::Result<HarnessLoginReply> {
        self.run(
            cx,
            bcode_harness_models::terminal_auth_contract::INTERFACE_ID_STR,
            bcode_harness_models::terminal_auth_contract::OP_PREPARE_LOGIN.as_str(),
            None,
            move |_, context, _| terminal_auth::prepare_login(request, context),
        )
        .await
    }
}

macro_rules! tool_queue_operations {
    ($($operation:ident),+ $(,)?) => {
        /// Every refusal is the same `Rejected`: the queue never says why.
        impl bcode_harness_models::tool_queue_contract::v1::HarnessToolQueue for CodexHarnessPlugin {
            $(async fn $operation(
                &self,
                cx: &Call,
                request: ManagedToolQueueRequest,
            ) -> author::Result<ManagedToolQueueResponse> {
                self.serve_tool_queue(cx, stringify!($operation), request).await
            })+
        }
    };
}
tool_queue_operations!(bind, drain, complete, revoke);

impl bcode_harness_models::recovery_contract::v1::HarnessRecovery for CodexHarnessPlugin {
    async fn prepare_resume(
        &self,
        cx: &Call,
        request: HarnessRecoveryRequest,
    ) -> author::Result<HarnessRecoveryResponse> {
        self.serve_recovery(
            cx,
            bcode_harness_models::recovery_contract::OP_PREPARE_RESUME,
            request,
        )
        .await
    }

    async fn release_transport(
        &self,
        cx: &Call,
        request: HarnessRecoveryRequest,
    ) -> author::Result<HarnessRecoveryResponse> {
        self.serve_recovery(
            cx,
            bcode_harness_models::recovery_contract::OP_RELEASE_TRANSPORT,
            request,
        )
        .await
    }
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

impl CodexHarness {
    fn lock(&self) -> author::Result<MutexGuard<'_, PluginState>> {
        let state = self.state.lock().map_err(|_| state_unavailable())?;
        if self.closed.load(Ordering::SeqCst) {
            return Err(state_unavailable());
        }
        Ok(state)
    }

    /// Serve one admitted `harness/v1` request.
    ///
    /// # Errors
    /// Refuses a cancelled invocation, an unavailable state and a response that violates the
    /// contract. A native failure is a response.
    pub fn serve(
        &self,
        request: &HarnessRequest,
        context: &NativeServiceContext,
        key: Key<'_>,
    ) -> author::Result<HarnessServiceResponse> {
        if let HarnessRequestKind::Observe { request: observe } = &request.kind {
            self.wait_for_observations(&request.instance, observe, &context.cancellation);
        }
        self.lock()?.serve(request, context, key)
    }

    /// Look once at the tool queue for one valid request the host may let the plugin hold.
    fn attempt_tool_queue(
        &self,
        request: ManagedToolQueueRequest,
        cancellation: &ServiceCancellation,
    ) -> author::Result<ToolQueueAttempt> {
        let wait_millis = request.wait_millis();
        let changes = self
            .lock()?
            .owners
            .get(&request.scope().session_id)
            .and_then(|owner| owner.session.as_ref())
            .map(CodexSession::tool_queue_changes);
        let response = self.tool_queue(request, cancellation)?;
        Ok(ToolQueueAttempt::new(response, wait_millis, changes))
    }

    /// Serve one valid tool queue request.
    ///
    /// # Errors
    /// Refuses only an unavailable state; every other refusal is `Rejected`.
    pub fn tool_queue(
        &self,
        request: ManagedToolQueueRequest,
        cancellation: &ServiceCancellation,
    ) -> author::Result<ManagedToolQueueResponse> {
        let mut state = self.lock()?;
        if cancellation.is_cancelled() {
            return Ok(ManagedToolQueueResponse::Rejected);
        }
        Ok(state
            .tool_queue(request)
            .unwrap_or(ManagedToolQueueResponse::Rejected))
    }

    /// End waits and refuse operations from now on.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    /// End every native session and login, and wait a bounded time for their processes to be
    /// reaped.
    ///
    /// An operation still running finishes first, so whatever it started is ended too.
    pub fn release(&self) {
        self.close();
        let state = std::mem::take(&mut *self.state.lock().unwrap_or_else(PoisonError::into_inner));
        let processes = state.processes();
        // Dropping a session or login fences its transport; the supervisor kills and reaps it.
        drop(state);
        let deadline = Instant::now() + recovery::REAP_WAIT;
        for reaped in processes {
            recovery::wait_reaped(&reaped, deadline);
        }
    }

    /// Wait outside the state lock until the observed session has something to offer, the
    /// bounded wait elapses, or the invocation is cancelled.
    fn wait_for_observations(
        &self,
        instance: &HarnessInstance,
        observe: &HarnessObserveRequest,
        cancellation: &ServiceCancellation,
    ) {
        if observe.wait_millis == 0 {
            return;
        }
        let ended = || cancellation.is_cancelled() || self.closed.load(Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_millis(u64::from(observe.wait_millis));
        let mut coalesce_until: Option<Instant> = None;
        loop {
            let readiness = self
                .state
                .lock()
                .ok()
                .map(|state| state.observation_readiness(instance, observe));
            let (wake, seen) = match readiness {
                Some(ObservationReadiness::Waiting(wake, seen)) => (wake, seen),
                Some(ObservationReadiness::LiveOnly(wake, seen)) => {
                    let now = Instant::now();
                    let until =
                        *coalesce_until.get_or_insert_with(|| (now + LIVE_COALESCE).min(deadline));
                    if now >= until || ended() {
                        return;
                    }
                    wake.wait_changed(seen, until - now);
                    continue;
                }
                _ => return,
            };
            loop {
                let now = Instant::now();
                if now >= deadline || ended() {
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

    /// The reap flags of every native process this state owns or has just closed.
    fn processes(&self) -> Vec<Arc<AtomicBool>> {
        let sessions = self.owners.values().filter_map(|owner| {
            owner
                .session
                .as_ref()
                .map(CodexSession::reap_flag)
                .or_else(|| {
                    owner
                        .released
                        .as_ref()
                        .map(|(_, reaped)| Arc::clone(reaped))
                })
        });
        let logins = self.auth.values().map(|owner| owner.auth.reap_flag());
        sessions.chain(logins).collect()
    }

    fn serve(
        &mut self,
        request: &HarnessRequest,
        context: &NativeServiceContext,
        key: Key<'_>,
    ) -> author::Result<HarnessServiceResponse> {
        if context.cancellation.is_cancelled() {
            return Err(Error::service(
                "invalid_request",
                "Codex harness invocation cancelled",
            ));
        }
        let kind = self.handle(request, context, key).unwrap_or_else(|error| {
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
        response.validate_for(request).map_err(|_| {
            Error::service(
                "invalid_response",
                "Codex harness response failed contract validation",
            )
        })?;
        Ok(response)
    }

    fn handle(
        &mut self,
        request: &HarnessRequest,
        context: &NativeServiceContext,
        key: Key<'_>,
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
                self.handle_open(instance, open, key, None)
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
            kind => self.handle_auth(instance, kind, key, &configuration),
        }
    }

    fn handle_auth(
        &mut self,
        instance: &HarnessInstance,
        kind: &HarnessRequestKind,
        key: Key<'_>,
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
                let key = key?;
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
                owner.auth.end_by(Instant::now() + AUTH_STEP_TIMEOUT);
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
                owner.auth.end_by(Instant::now() + AUTH_STEP_TIMEOUT);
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
        key: Key<'_>,
        selection: Option<&bcode_harness_models::HarnessModelSelection>,
    ) -> Result<HarnessServiceResponseKind, CodexError> {
        // Without a native session (closed, or its open failed) the owner is only a record of its
        // generation, which a later one replaces.
        if self.owners.get(&open.session_id).is_some_and(|owner| {
            owner.instance == *instance
                && owner.session.is_none()
                && owner.open.generation < open.generation
        }) {
            self.owners.remove(&open.session_id);
        }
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
        let key = if uses_key(instance) { Some(key?) } else { None };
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

    fn tool_queue(&mut self, request: ManagedToolQueueRequest) -> Option<ManagedToolQueueResponse> {
        use bcode_harness_models::{
            ManagedToolQueueRequest as Request, ManagedToolQueueResponse as Response,
        };
        let scope = request.scope();
        let owner = self.owners.get_mut(&scope.session_id)?;
        if owner.open.generation != scope.generation {
            return None;
        }
        let session = owner.session.as_mut()?;
        match request {
            Request::Bind { scope } => session.bind_tool_queue(scope).then_some(Response::Bound),
            Request::Drain { scope, .. } => session
                .drain_tool_queue(&scope)
                .map(|requests| Response::Requests { requests }),
            Request::Complete { scope, response } => session
                .complete_tool_queue(&scope, response)
                .map(|()| Response::Completed),
            Request::Revoke { scope } => session
                .revoke_tool_queue(&scope)
                .then_some(Response::Revoked),
        }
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
        let session = owner.session.as_mut().ok_or(CodexError::Uncertain)?;
        // Retain uncertainty before delivery; an identical retry never re-sends.
        if !owner.configures.begin(
            &configure.mutation_id,
            (configure.clone(), Err(CodexError::Uncertain)),
        ) {
            return Err(CodexError::Uncertain);
        }
        let result = session.configure(&configure.setting);
        if result != Err(CodexError::Uncertain) {
            owner
                .configures
                .settle(&configure.mutation_id, (configure.clone(), result));
        }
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
                    approval_inputs: Vec::new(),
                    native_calls: Vec::new(),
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
            approval_inputs: Vec::new(),
            native_calls: Vec::new(),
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
        let deadline = Instant::now() + AUTH_STEP_TIMEOUT;
        if !self.auth.contains_key(&instance.instance_id) {
            if self.auth.len() >= 16 {
                return Err(CodexError::Bounds);
            }
            // Never inherit the plugin process cwd.
            let cwd = configuration.auth_working_directory(instance);
            let auth = CodexAuth::open_until(
                &launch(instance, cwd)?,
                instance.auth.clone(),
                Some(deadline),
            )?;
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
        owner.auth.end_by(deadline);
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
        CodexError::Busy => HarnessFailure::Conflict,
        CodexError::Rejected => HarnessFailure::Policy,
        CodexError::Credential => HarnessFailure::Authentication,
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
            "The questions of one callback are asked one after another; secret input unsupported",
        ),
        assistance: constrained(
            "Explicit bcode_parent_assistance native dynamic tool only; host authorizes response",
        ),
        interrupt: constrained("Requires retained active turn; acknowledgment is not settlement"),
        // Native turn completion does not end background terminals, so no `Settlement` is emitted.
        authoritative_settlement: unsupported(),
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
    use bcode_plugin_sdk::InvocationHostPort;
    use bcode_plugin_sdk::definition::invocation_services::{ConfiguredName, HostAnswer};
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
        assert_eq!(
            declared.authoritative_settlement.support,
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
            id == bcode_harness_models::tool_queue_contract::INTERFACE_ID_STR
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

    pub fn context(cancellation: ServiceCancellation) -> NativeServiceContext {
        NativeServiceContext {
            plugin_id: PLUGIN_ID.into(),
            request: bcode_plugin_sdk::ServiceRequest {
                interface_id: String::new(),
                operation: String::new(),
                payload: Vec::new(),
            },
            config: bcode_plugin_sdk::PluginConfigContext::default(),
            events: ServiceEventEmitter::default(),
            cancellation,
            bridge: bcode_plugin_sdk::ServiceBridge::default(),
            host: bcode_plugin_sdk::InvocationHostPort::default(),
            transient_progress_limits: bcode_plugin_sdk::TransientProgressLimits::default(),
        }
    }

    /// A conversation goes on in a new app-server after the old one was closed, without a restart
    /// of the daemon.
    #[cfg(unix)]
    #[test]
    fn a_later_generation_reopens_a_closed_session() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("fake-codex");
        std::fs::write(&executable, include_str!("../tests/fixtures/app_server.py")).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let home = directory.path().join("home").to_str().unwrap().to_owned();
        let mut instance = inspect().instance;
        instance.executable = executable.to_str().unwrap().to_owned();
        instance.config_namespace.clone_from(&home);
        instance.auth.credential_namespace = home;
        let open = |generation: u64, resume: Option<HarnessSessionBinding>| HarnessOpenRequest {
            context: None,
            open_id: format!("open-{generation}"),
            session_id: "session".into(),
            generation,
            working_directory: directory.path().to_str().unwrap().to_owned(),
            resume,
            parent_assistance: None,
            bridged_tools: Vec::new(),
        };
        let mut state = PluginState::default();
        let opened = |state: &mut PluginState, open: &HarnessOpenRequest| match state.handle_open(
            &instance,
            open,
            Err(CodexError::Configuration),
            None,
        )? {
            HarnessServiceResponseKind::Opened { response } => Ok(response),
            other => panic!("expected Opened, got {other:?}"),
        };
        let first = open(1, None);
        let binding = opened(&mut state, &first).unwrap();
        let resumed = HarnessSessionBinding {
            generation: 2,
            ..binding.clone()
        };
        let second = open(2, Some(resumed.clone()));
        // Not while the first app-server is in use.
        assert_eq!(opened(&mut state, &second), Err(CodexError::Stale));

        let close = HarnessControlRequest {
            target: HarnessSessionTarget::Confirmed { session: binding },
            mutation_id: "close".into(),
            expected_submission_id: None,
        };
        state.handle_close(&instance, &close).unwrap();
        assert_eq!(opened(&mut state, &first), Err(CodexError::Uncertain));
        assert_eq!(opened(&mut state, &second), Ok(resumed.clone()));
        assert_eq!(opened(&mut state, &second), Ok(resumed));
        assert_eq!(opened(&mut state, &first), Err(CodexError::Stale));
    }

    fn inspect() -> HarnessRequest {
        HarnessRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: "inspect".into(),
            instance: HarnessInstance {
                instance_id: "codex".into(),
                plugin_id: PLUGIN_ID.into(),
                executable: "/bin/codex".into(),
                config_namespace: "/home/user/.codex".into(),
                auth: bcode_harness_models::HarnessAuthBinding {
                    provider_id: AUTH_PROVIDER_ID.into(),
                    profile: "native".into(),
                    credential_namespace: "/home/user/.codex".into(),
                    custody: AuthCustodyMode::NativeManaged,
                },
            },
            kind: HarnessRequestKind::Inspect,
        }
    }

    fn code<T: std::fmt::Debug>(answer: author::Result<T>) -> String {
        let refused = answer.expect_err("refused");
        refused.service_code().unwrap_or_default().to_owned()
    }

    #[test]
    fn the_tool_queue_rejects_unknown_sessions_and_mismatched_operations() {
        use bcode_harness_models::ManagedToolQueueScope;
        use bcode_harness_models::tool_queue_contract::v1::HarnessToolQueue as _;
        let bind = || ManagedToolQueueRequest::Bind {
            scope: ManagedToolQueueScope {
                session_id: "missing-session".into(),
                generation: 1,
                bridge_id: "bridge-1".into(),
            },
        };
        let harness = CodexHarness::default();
        let cancelled = ServiceCancellation::default();
        cancelled.cancel();
        for cancellation in [ServiceCancellation::default(), cancelled] {
            assert_eq!(
                harness.tool_queue(bind(), &cancellation).unwrap(),
                ManagedToolQueueResponse::Rejected
            );
        }
        let plugin = CodexHarnessPlugin::default();
        let mismatched = futures::executor::block_on(plugin.drain(&Call::detached(), bind()));
        assert_eq!(mismatched.unwrap(), ManagedToolQueueResponse::Rejected);
    }

    /// A host whose user configured a key in this way.
    struct KeyHost(Result<Option<&'static str>, PluginCredentialError>);

    impl bcode_plugin_sdk::InvocationHost for KeyHost {
        fn configured_credentials(
            &self,
            names: Vec<ConfiguredName>,
        ) -> HostAnswer<Result<ConfiguredCredentials, PluginCredentialError>> {
            let answer = self.0.clone().map(|key| {
                let mut found = ConfiguredCredentials::default();
                for name in names {
                    if let Some(key) = key {
                        found.insert(name, key.to_owned()).unwrap();
                    }
                }
                found
            });
            Box::pin(std::future::ready(answer))
        }
    }

    #[test]
    fn a_key_that_did_not_resolve_is_a_sign_in_failure() {
        let key = |answer| {
            let mut context = context(ServiceCancellation::default());
            context.host = InvocationHostPort::serving(
                Arc::new(KeyHost(answer)),
                ServiceCancellation::default(),
            );
            futures::executor::block_on(configured_key(&context, &inspect().instance))
                .map(|(provider, key)| key.get(&provider, "api_key").map(str::to_owned))
        };
        assert_eq!(key(Ok(Some("secret"))).unwrap().as_deref(), Some("secret"));
        assert_eq!(key(Ok(None)).unwrap(), None);
        let unresolved = PluginCredentialError::Unresolved {
            message: "sshenv profile work is locked".into(),
        };
        let error = key(Err(unresolved)).unwrap_err();
        assert_eq!(error, CodexError::Credential);
        assert_eq!(failure(error), HarnessFailure::Authentication);
        // No key is offered at all: the request cannot be served as it is.
        let error = key(Err(PluginCredentialError::Unavailable)).unwrap_err();
        assert_eq!(failure(error), HarnessFailure::InvalidRequest);
    }

    #[test]
    fn refusals_keep_their_codes() {
        use bcode_harness_models::contract::v1::Harness as _;
        let plugin = CodexHarnessPlugin::default();
        let cx = Call::detached();
        // An operation mismatch and a foreign instance are refused before any host is needed.
        assert_eq!(
            code(futures::executor::block_on(plugin.open(&cx, inspect()))),
            "invalid_request"
        );
        let mut foreign = inspect();
        foreign.instance.plugin_id = "other".into();
        assert_eq!(
            code(futures::executor::block_on(plugin.inspect(&cx, foreign))),
            "invalid_request"
        );
        assert_eq!(
            code(futures::executor::block_on(plugin.inspect(&cx, inspect()))),
            "unavailable"
        );

        let harness = CodexHarness::default();
        let cancelled = ServiceCancellation::default();
        cancelled.cancel();
        assert_eq!(
            code(harness.serve(
                &inspect(),
                &context(cancelled),
                Err(CodexError::Configuration)
            )),
            "invalid_request"
        );
        // Nothing is launched after a release.
        harness.release();
        assert_eq!(
            code(harness.serve(
                &inspect(),
                &context(ServiceCancellation::default()),
                Err(CodexError::Configuration)
            )),
            "unavailable"
        );
    }
}

// Identity and service declarations come from the embedded manifest only.
bcode_plugin_sdk::declared_plugin!(
    CodexHarnessPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            bcode_harness_models::contract::SERVICE_DESCRIPTOR,
            bcode_harness_models::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_harness_models::candidates_contract::SERVICE_DESCRIPTOR,
            bcode_harness_models::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_harness_models::models_contract::SERVICE_DESCRIPTOR,
            bcode_harness_models::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_harness_models::terminal_auth_contract::SERVICE_DESCRIPTOR,
            bcode_harness_models::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_harness_models::tool_queue_contract::SERVICE_DESCRIPTOR,
            bcode_harness_models::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_harness_models::recovery_contract::SERVICE_DESCRIPTOR,
            bcode_harness_models::bpdl::SERVICE_PACKAGES
        ),
    ],
);
