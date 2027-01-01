#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Antigravity native ACP (`agy acp --stdio`) backend. This plugin never acts as a model
//! provider, dispatches observed native tools, or stores a recovery journal.
pub mod auth;
mod candidates;
pub mod config;
mod display;
mod language_server;
mod machine_sign_in;
mod models;
mod recovery;
mod retention;
pub mod session;
mod store;
mod subagents;
mod terminal_auth;
pub mod transport;

use bcode_harness_mcp_bridge::Queue as ToolQueue;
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
use bcode_plugin_sdk::definition::product_invocation;
use bcode_plugin_sdk::harness::{
    RetryMemory, ToolQueueAttempt, admit_harness_request, hold_tool_queue_drain,
};
use bcode_plugin_sdk::{ProductInvocationContext, ServiceCancellation};
use bcode_provider_auth_models::managed::{
    AuthCustodyMode, AuthNamespace, AuthReadiness, ManagedAuthStatus, SensitiveAuthInteraction,
};
use bmux_plugin_sdk::author::{self, Call, Declarations, Error, Plugin};
use session::{AcpSession, OpenFailure, PendingConfigure};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use transport::{AcpError, Clock, Launch};

pub(crate) const PLUGIN_ID: &str = "bcode.antigravity-harness";
/// Auth provider required on every instance binding.
pub(crate) const AUTH_PROVIDER_ID: &str = "bcode.antigravity";
/// Upper bound on one blocking observe wait slice, so cancellation is observed promptly.
const OBSERVE_WAIT_SLICE: Duration = Duration::from_millis(100);
/// When only streaming deltas are queued mid-stream, coalesce briefly (~100Hz) so nearby
/// token fragments share a page without visible lag.
const LIVE_COALESCE: Duration = Duration::from_millis(10);
/// Idle gap after which the next live chunk flushes immediately (0ms TTFT) instead of waiting.
const FIRST_TOKEN_IDLE_WINDOW: Duration = Duration::from_millis(80);
/// Short in-memory TTL for read-only native version inspection per `(executable, namespace)`.
const INSPECT_CACHE_TTL: Duration = Duration::from_secs(30);
/// Short in-memory TTL for read-only `agy models` discovery per `(executable, namespace)`.
const MODELS_CACHE_TTL: Duration = Duration::from_secs(15);
/// Retained configure replies per owner (identical retries return the recorded outcome).
const MAX_RETAINED_CONFIGURES: usize = 64;
/// Retained owners (live, opening, or released) before released ones are evicted.
const MAX_OWNERS: usize = 32;
/// Concurrent client-terminal login flows.
const MAX_TERMINAL_FLOWS: usize = 32;
/// Maximum retained ephemeral managed-tool queues.
const MAX_TOOL_QUEUES: usize = 128;

struct Owner {
    instance: HarnessInstance,
    open: HarnessOpenRequest,
    session: Option<AcpSession>,
    /// A native open for this owner is in progress outside the state lock.
    opening: bool,
    page_number: u64,
    next: Option<String>,
    previous: Option<(Option<String>, HarnessObservationPage)>,
    interrupt: Option<(String, Result<(), AcpError>)>,
    configures: RetryMemory<(HarnessConfigureRequest, Result<(), AcpError>)>,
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
            opening: false,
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

/// Retained plugin state. Bookkeeping serializes on it; native process launches, account
/// inspection, model discovery, configuration acknowledgements, reap waits and waiting
/// `observe` calls all run with the lock released.
#[derive(Default)]
pub(crate) struct PluginState {
    owners: BTreeMap<String, Owner>,
    /// Client-terminal `agy acp --login` flows begun by `AuthBegin`; never replayed.
    terminal_flows: BTreeMap<String, HarnessInstance>,
    /// Short-TTL cache for verified native versions, keyed by `(executable, config_namespace)`.
    cached_inspect: BTreeMap<(String, String), (Instant, String)>,
    /// Short-TTL cache for `agy models` discovery, keyed by `(executable, config_namespace)`.
    cached_models:
        BTreeMap<(String, String), (Instant, String, Vec<bcode_harness_models::HarnessModel>)>,
    /// Native sessions left behind by an open whose model `agy` refused, keyed by
    /// `(executable, config_namespace, working_directory)`. The next open there continues one.
    unused_sessions: BTreeMap<(String, String, String), String>,
    /// Per-session ephemeral host-issued managed-tool queues (`harness-tool-queue/v1`).
    tool_queues: BTreeMap<String, Arc<Mutex<ToolQueue>>>,
}

/// What an open request needs after the state lock is released.
enum OpenPlan {
    /// The exact open already completed.
    Existing(HarnessSessionBinding, Option<String>),
    /// Launch the native session, then call [`PluginState::finish_open`].
    Spawn(Launch, HarnessSessionBinding, Option<Arc<Mutex<ToolQueue>>>),
}

/// The synchronous owner of the native Antigravity processes.
///
/// The host must admit and retain
/// mutations and suppress sensitive traces before invoking this boundary. Serialization is not a
/// grant of execution authority.
///
/// Operations wait for native processes, so the plugin runs them off the host's executor.
#[derive(Default)]
pub struct AntigravityHarness {
    state: Mutex<PluginState>,
    /// Set once the plugin is released: waits end early and no operation starts anything.
    closed: AtomicBool,
    /// The clock every native process this harness launches judges its deadlines by.
    clock: Clock,
}

/// The Antigravity harness plugin.
#[derive(Default)]
pub struct AntigravityHarnessPlugin {
    harness: Arc<AntigravityHarness>,
    runtime: RetainedRuntime,
}

impl Plugin for AntigravityHarnessPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn bcode_harness_models::contract::v1::Harness>()
            .provide::<dyn bcode_harness_models::candidates_contract::v1::HarnessCandidates>()
            .provide::<dyn bcode_harness_models::models_contract::v1::HarnessModels>()
            .provide::<dyn bcode_machine_models::agent::v1::AgentSignIn>()
            .provide::<dyn bcode_machine_models::agent_check::v1::AgentSignInCheck>()
            .provide::<dyn bcode_machine_models::agent_share::v1::AgentSignInShare>()
            .provide::<dyn bcode_machine_models::agent_use::v1::AgentSignInUse>()
            .provide::<dyn bcode_harness_models::terminal_auth_contract::v1::HarnessTerminalAuth>()
            .provide::<dyn bcode_harness_models::tool_queue_contract::v1::HarnessToolQueue>()
            .provide::<dyn bcode_harness_models::recovery_contract::v1::HarnessRecovery>();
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

fn state_unavailable() -> Error {
    Error::service("unavailable", "Antigravity harness state unavailable")
}

bcode_plugin_sdk::harness_provider!(AntigravityHarnessPlugin, serve);

impl AntigravityHarnessPlugin {
    /// Run `work` off the host's executor with the settings, credentials and cancellation of
    /// the invocation `cx` serves.
    ///
    /// Work outlives an abandoned wait: a native mutation in progress is always recorded.
    async fn run<T: Send + 'static>(
        &self,
        cx: &Call,
        work: impl FnOnce(&AntigravityHarness, &ProductInvocationContext) -> author::Result<T>
        + Send
        + 'static,
    ) -> author::Result<T> {
        let context = product_invocation(cx)?;
        let harness = Arc::clone(&self.harness);
        self.runtime
            .run_blocking(move || work(&harness, &context))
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
        self.run(cx, move |harness, context| harness.serve(&request, context))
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
                        let look = tokio::task::spawn_blocking(move || {
                            harness.attempt_tool_queue(request)
                        });
                        async move { look.await.map_err(|_| state_unavailable()) }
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
        self.run(cx, move |harness, context| {
            harness.serve_models(&request, context)
        })
        .await
    }

    async fn serve_recovery(
        &self,
        cx: &Call,
        operation: bmux_plugin_sdk::OperationId,
        request: HarnessRecoveryRequest,
    ) -> author::Result<HarnessRecoveryResponse> {
        self.run(cx, move |harness, context| {
            harness
                .recovery_evidence(operation.as_str(), request, context)
                .map_err(|_| {
                    Error::service(
                        "recovery_unavailable",
                        "Exact recovery evidence unavailable",
                    )
                })
        })
        .await
    }
}

/// Discovery probes installations only; it reads no retained state.
impl bcode_harness_models::candidates_contract::v1::HarnessCandidates for AntigravityHarnessPlugin {
    async fn discover_candidates(
        &self,
        cx: &Call,
        request: HarnessCandidatesRequest,
    ) -> author::Result<HarnessCandidatesResponse> {
        self.run(cx, move |_, _| candidates::discover_response(&request))
            .await
    }

    async fn prepare_candidate(
        &self,
        cx: &Call,
        request: HarnessPrepareCandidateRequest,
    ) -> author::Result<HarnessPrepareCandidateResponse> {
        self.run(cx, move |_, _| candidates::prepare_response(&request))
            .await
    }
}

impl bcode_harness_models::models_contract::v1::HarnessModels for AntigravityHarnessPlugin {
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
impl bcode_harness_models::terminal_auth_contract::v1::HarnessTerminalAuth
    for AntigravityHarnessPlugin
{
    async fn prepare_login(
        &self,
        cx: &Call,
        request: HarnessLoginRequest,
    ) -> author::Result<HarnessLoginReply> {
        self.run(cx, move |_, context| {
            terminal_auth::prepare_login(request, context)
        })
        .await
    }
}

macro_rules! tool_queue_operations {
    ($($operation:ident),+ $(,)?) => {
        /// Every refusal is the same `Rejected`: the queue never says why.
        impl bcode_harness_models::tool_queue_contract::v1::HarnessToolQueue for AntigravityHarnessPlugin {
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

impl bcode_harness_models::recovery_contract::v1::HarnessRecovery for AntigravityHarnessPlugin {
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

enum ObservationReadiness {
    Run,
    LiveOnly(transport::Wake, u64),
    Waiting(transport::Wake, u64),
}

impl AntigravityHarness {
    /// A harness whose native processes judge their deadlines by `clock` (see [`Clock`]).
    #[must_use]
    pub fn with_clock(clock: Clock) -> Self {
        Self {
            clock,
            ..Self::default()
        }
    }

    /// [`launch`] judged by this harness's clock.
    pub(crate) fn native_launch(
        &self,
        instance: &HarnessInstance,
        cwd: &str,
    ) -> Result<Launch, AcpError> {
        let mut launch = launch(instance, cwd)?;
        launch.clock = self.clock.clone();
        Ok(launch)
    }

    fn lock(&self) -> Result<MutexGuard<'_, PluginState>, AcpError> {
        let state = self.state.lock().map_err(|_| AcpError::Disconnected)?;
        if self.closed.load(Ordering::SeqCst) {
            return Err(AcpError::Disconnected);
        }
        Ok(state)
    }

    /// Serve one admitted `harness/v1` request.
    ///
    /// # Errors
    /// Refuses a cancelled invocation, a released harness and a response that violates the
    /// contract. A native failure is a response.
    pub fn serve(
        &self,
        request: &HarnessRequest,
        context: &ProductInvocationContext,
    ) -> author::Result<HarnessServiceResponse> {
        if let HarnessRequestKind::Observe { request: observe } = &request.kind {
            self.wait_for_observations(&request.instance, observe, &context.cancellation);
        }
        self.refuse_released()?;
        if context.cancellation.is_cancelled() {
            return Err(Error::service(
                "invalid_request",
                "Antigravity harness invocation cancelled",
            ));
        }
        let kind = self.handle(request, context).unwrap_or_else(|error| {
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
                "Antigravity harness response failed contract validation",
            )
        })?;
        Ok(response)
    }

    /// Look once at the tool queue for one valid request the host may let the plugin hold.
    fn attempt_tool_queue(&self, request: ManagedToolQueueRequest) -> ToolQueueAttempt {
        let wait_millis = request.wait_millis();
        let changes = self.lock().ok().and_then(|state| {
            let queue = state.tool_queues.get(&request.scope().session_id)?;
            queue.lock().ok().map(|queue| queue.changes())
        });
        ToolQueueAttempt::new(self.tool_queue(request), wait_millis, changes)
    }

    /// Serve one valid tool queue request; every refusal is `Rejected`.
    pub fn tool_queue(&self, request: ManagedToolQueueRequest) -> ManagedToolQueueResponse {
        self.lock()
            .ok()
            .and_then(|mut state| state.handle_tool_queue(request))
            .unwrap_or(ManagedToolQueueResponse::Rejected)
    }

    /// Nothing native starts once the harness is released.
    pub(crate) fn refuse_released(&self) -> author::Result<()> {
        if self.closed.load(Ordering::SeqCst) {
            Err(state_unavailable())
        } else {
            Ok(())
        }
    }

    /// End waits and refuse operations from now on.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    /// End every native session and tool queue, and wait a bounded time for the processes to be
    /// reaped.
    ///
    /// A session still opening is ended by its `open`, once the launch finishes.
    pub fn release(&self) {
        self.close();
        let state = std::mem::take(&mut *self.state.lock().unwrap_or_else(PoisonError::into_inner));
        let processes = state.processes();
        for queue in state.tool_queues.values() {
            queue
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .shutdown();
        }
        // Dropping a session fences its transport; the supervisor kills and reaps the child.
        drop(state);
        let deadline = Instant::now() + recovery::REAP_WAIT;
        for reaped in processes {
            recovery::wait_reaped(&reaped, || Instant::now() >= deadline);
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
                .map(|mut state| state.observation_readiness(instance, observe));
            let (wake, seen) = match readiness {
                Some(ObservationReadiness::Waiting(wake, seen)) => (wake, seen),
                Some(ObservationReadiness::LiveOnly(wake, seen)) => {
                    let now = Instant::now();
                    let until =
                        *coalesce_until.get_or_insert_with(|| (now + LIVE_COALESCE).min(deadline));
                    if now >= until || ended() {
                        return;
                    }
                    let _ = wake.wait_changed(seen, until - now);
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

    fn handle(
        &self,
        request: &HarnessRequest,
        context: &ProductInvocationContext,
    ) -> Result<HarnessServiceResponseKind, AcpError> {
        let instance = &request.instance;
        let configuration = config::Config::from_context(context)?;
        configuration.validate_instance(instance)?;
        match &request.kind {
            HarnessRequestKind::Inspect => {
                let launch =
                    self.native_launch(instance, configuration.auth_working_directory(instance))?;
                let cached = self
                    .state
                    .lock()
                    .ok()
                    .and_then(|state| state.cached_inspect_version(instance));
                let native_version = if let Some(version) = cached {
                    version
                } else {
                    let mut server = transport::AcpServer::spawn(&launch)?;
                    let version = server.initialize(&launch)?;
                    if let Ok(mut state) = self.state.lock() {
                        state.record_inspect_version(instance, version.clone());
                    }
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
            HarnessRequestKind::Open { request: open } => self
                .open(instance, open, None)
                .map(|(binding, _)| HarnessServiceResponseKind::Opened { response: binding }),
            HarnessRequestKind::Submit { target, submission } => {
                let binding = confirmed(target)?;
                let pending = {
                    let mut state = self.lock()?;
                    let session = state.session(instance, binding)?;
                    let Some(call) = session.begin_selection(submission)? else {
                        return Ok(HarnessServiceResponseKind::Receipt {
                            response: session.send_prompt(submission)?,
                        });
                    };
                    drop(state);
                    call
                };
                let reply = pending.wait();
                let reply = if context.cancellation.is_cancelled() {
                    Err(AcpError::Uncertain)
                } else {
                    reply
                };
                let response = self
                    .lock()?
                    .session(instance, binding)?
                    .finish_selection(submission, reply)?;
                Ok(HarnessServiceResponseKind::Receipt { response })
            }
            HarnessRequestKind::Configure { request: configure } => {
                self.configure(instance, configure)
            }
            HarnessRequestKind::AuthStatus { verify } => {
                if *verify {
                    return Err(AcpError::Unsupported);
                }
                let launch =
                    self.native_launch(instance, configuration.auth_working_directory(instance))?;
                // If an active, connected ACP session is already running for this exact
                // instance and its namespace directory exists, native auth is already ready
                // without spawning a redundant short-lived `agy acp` subprocess.
                if launch.gemini_dir.is_dir()
                    && self
                        .state
                        .lock()
                        .is_ok_and(|state| state.has_connected_session(instance))
                {
                    return Ok(HarnessServiceResponseKind::AuthStatus {
                        response: ManagedAuthStatus {
                            namespace: AuthNamespace {
                                plugin_id: PLUGIN_ID.to_owned(),
                                credential_namespace: instance.auth.credential_namespace.clone(),
                            },
                            custody: AuthCustodyMode::NativeManaged,
                            readiness: AuthReadiness::Ready,
                        },
                        admission: None,
                    });
                }
                Ok(HarnessServiceResponseKind::AuthStatus {
                    response: auth::inspect_status(&launch, &instance.auth)?,
                    admission: None,
                })
            }
            HarnessRequestKind::AuthBegin { request: auth_req }
            | HarnessRequestKind::AuthContinue { request: auth_req }
            | HarnessRequestKind::AuthCancel { request: auth_req }
                if auth_req.method_id == terminal_auth::NATIVE_LOGIN_METHOD =>
            {
                self.terminal_login_step(instance, &request.kind, auth_req, &configuration)
            }
            kind => self.lock()?.handle_locked(instance, kind),
        }
    }

    /// Open (or return the completed exact open of) a native session. The native launch runs
    /// with the state lock released; the owner is retained as `opening` meanwhile so identical
    /// retries never spawn twice.
    pub(crate) fn open(
        &self,
        instance: &HarnessInstance,
        open: &HarnessOpenRequest,
        selection: Option<&bcode_harness_models::HarnessModelSelection>,
    ) -> Result<(HarnessSessionBinding, Option<String>), AcpError> {
        let place = (
            instance.executable.clone(),
            instance.config_namespace.clone(),
            open.working_directory.clone(),
        );
        let (plan, mut unused) = {
            let mut state = self.lock()?;
            let plan = state.prepare_open(instance, open, selection)?;
            // Taken, so that no two conversations continue the same native session.
            let unused = (open.resume.is_none() && matches!(plan, OpenPlan::Spawn(..)))
                .then(|| state.unused_sessions.remove(&place))
                .flatten();
            drop(state);
            (plan, unused)
        };
        let (mut launch, binding, tool_queue) = match plan {
            OpenPlan::Existing(binding, model) => return Ok((binding, model)),
            OpenPlan::Spawn(launch, binding, tool_queue) => (launch, binding, tool_queue),
        };
        launch.clock = self.clock.clone();
        let result = AcpSession::open_tracked(
            &launch,
            binding,
            open.resume.is_some(),
            selection.map(|selected| selected.model_id.as_str()),
            tool_queue,
            &mut unused,
        );
        if result.is_err() {
            // It may be for lack of a sign-in.
            store::forget(&launch);
        }
        match self.lock() {
            Ok(mut state) => {
                if let Some(unused) = unused {
                    if state.unused_sessions.len() >= MAX_OWNERS {
                        state.unused_sessions.pop_first();
                    }
                    state.unused_sessions.insert(place, unused);
                }
                state.finish_open(open, result)
            }
            Err(error) => {
                // Released while the session opened: this operation ends its process.
                if let Ok(session) = result {
                    let reaped = session.reap_flag();
                    drop(session);
                    let deadline = Instant::now() + recovery::REAP_WAIT;
                    recovery::wait_reaped(&reaped, || Instant::now() >= deadline);
                }
                Err(error)
            }
        }
    }

    /// Apply a configuration change, waiting for the native acknowledgement unlocked.
    fn configure(
        &self,
        instance: &HarnessInstance,
        configure: &HarnessConfigureRequest,
    ) -> Result<HarnessServiceResponseKind, AcpError> {
        let acknowledged = HarnessServiceResponseKind::Acknowledged {
            mutation_id: configure.mutation_id.clone(),
        };
        let Some(pending) = self.lock()?.begin_configure(instance, configure)? else {
            return Ok(acknowledged);
        };
        let result = pending.wait();
        self.lock()?.finish_configure(configure, &result)?;
        Ok(acknowledged)
    }

    fn terminal_login_step(
        &self,
        instance: &HarnessInstance,
        kind: &HarnessRequestKind,
        auth_req: &bcode_harness_models::HarnessAuthRequest,
        configuration: &config::Config,
    ) -> Result<HarnessServiceResponseKind, AcpError> {
        if auth_req.input.is_some() || instance.auth.custody != AuthCustodyMode::NativeManaged {
            return Err(AcpError::Unsupported);
        }
        {
            let mut state = self.lock()?;
            match kind {
                HarnessRequestKind::AuthBegin { .. } => {
                    if let Some(retained) = state.terminal_flows.get(&auth_req.flow_id) {
                        if retained != instance {
                            return Err(AcpError::Stale);
                        }
                    } else {
                        if state.terminal_flows.len() >= MAX_TERMINAL_FLOWS {
                            return Err(AcpError::Bounds);
                        }
                        state
                            .terminal_flows
                            .insert(auth_req.flow_id.clone(), instance.clone());
                    }
                }
                HarnessRequestKind::AuthCancel { .. } => {
                    if state.terminal_flows.get(&auth_req.flow_id) != Some(instance) {
                        return Err(AcpError::Stale);
                    }
                    state.terminal_flows.remove(&auth_req.flow_id);
                    return Ok(HarnessServiceResponseKind::AuthStep {
                        response: HarnessAuthStep {
                            flow_id: auth_req.flow_id.clone(),
                            complete: true,
                            interaction: None,
                            status: ManagedAuthStatus {
                                namespace: AuthNamespace {
                                    plugin_id: PLUGIN_ID.to_owned(),
                                    credential_namespace: instance
                                        .auth
                                        .credential_namespace
                                        .clone(),
                                },
                                custody: AuthCustodyMode::NativeManaged,
                                readiness: AuthReadiness::Unknown,
                            },
                        },
                    });
                }
                _ => {
                    if state.terminal_flows.get(&auth_req.flow_id) != Some(instance) {
                        return Err(AcpError::Stale);
                    }
                }
            }
        }
        let launch =
            self.native_launch(instance, configuration.auth_working_directory(instance))?;
        // The user signs in meanwhile.
        store::forget(&launch);
        let status = auth::inspect_status(&launch, &instance.auth)?;
        let complete = status.readiness == AuthReadiness::Ready;
        if complete {
            let mut state = self.lock()?;
            if state.terminal_flows.get(&auth_req.flow_id) == Some(instance) {
                state.terminal_flows.remove(&auth_req.flow_id);
            }
        }
        Ok(HarnessServiceResponseKind::AuthStep {
            response: HarnessAuthStep {
                flow_id: auth_req.flow_id.clone(),
                status,
                complete,
                interaction: (!complete).then(|| SensitiveAuthInteraction::NativeHandoff {
                    request_id: auth_req.flow_id.clone(),
                }),
            },
        })
    }
}

impl PluginState {
    /// The reap flags of every native process this state owns or has just closed.
    fn processes(&self) -> Vec<Arc<AtomicBool>> {
        self.owners
            .values()
            .filter_map(|owner| {
                owner
                    .session
                    .as_ref()
                    .map(AcpSession::reap_flag)
                    .or_else(|| {
                        owner
                            .released
                            .as_ref()
                            .map(|(_, reaped)| Arc::clone(reaped))
                    })
            })
            .collect()
    }

    fn handle_tool_queue(
        &mut self,
        request: bcode_harness_models::ManagedToolQueueRequest,
    ) -> Option<bcode_harness_models::ManagedToolQueueResponse> {
        use bcode_harness_models::{
            ManagedToolQueueRequest as Request, ManagedToolQueueResponse as Response,
        };
        let scope = request.scope().clone();
        match request {
            Request::Bind { .. } => {
                if let Some(owner) = self.owners.get(&scope.session_id) {
                    if owner.released.is_some()
                        || owner.session.is_none()
                        || owner.open.generation != scope.generation
                    {
                        return None;
                    }
                    let current = self.tool_queues.get(&scope.session_id)?;
                    let bound = {
                        let mut queue = current.lock().ok()?;
                        queue.scope() == Some(&scope)
                            || (queue.scope().is_none() && queue.bind(scope))
                    };
                    return bound.then_some(Response::Bound);
                }
                let owners = &self.owners;
                self.tool_queues.retain(|id, queue| {
                    owners.contains_key(id)
                        || queue.lock().is_ok_and(|queue| queue.scope().is_some())
                });
                if self.tool_queues.len() >= MAX_TOOL_QUEUES {
                    return None;
                }
                let queue = self
                    .tool_queues
                    .entry(scope.session_id.clone())
                    .or_default();
                let bound = queue.lock().ok()?.bind(scope);
                bound.then_some(Response::Bound)
            }
            Request::Drain { .. } => {
                if !self.owner_allows_queue_scope(&scope) {
                    return None;
                }
                let requests = self
                    .tool_queues
                    .get(&scope.session_id)?
                    .lock()
                    .ok()?
                    .drain(&scope)?;
                Some(Response::Requests { requests })
            }
            Request::Complete { response, .. } => {
                if !self.owner_allows_queue_scope(&scope) {
                    return None;
                }
                self.tool_queues
                    .get(&scope.session_id)?
                    .lock()
                    .ok()?
                    .complete(&scope, response)
                    .ok()?;
                Some(Response::Completed)
            }
            Request::Revoke { .. } => {
                let revoked = self
                    .tool_queues
                    .get(&scope.session_id)?
                    .lock()
                    .ok()?
                    .revoke(&scope);
                revoked.then_some(Response::Revoked)
            }
        }
    }

    fn owner_allows_queue_scope(
        &self,
        scope: &bcode_harness_models::ManagedToolQueueScope,
    ) -> bool {
        self.owners.get(&scope.session_id).is_none_or(|owner| {
            owner.released.is_none()
                && owner.session.is_some()
                && owner.open.generation == scope.generation
        })
    }

    fn has_connected_session(&self, instance: &HarnessInstance) -> bool {
        self.owners.values().any(|owner| {
            owner.instance.executable == instance.executable
                && owner.instance.config_namespace == instance.config_namespace
                && owner.instance.auth == instance.auth
                && owner.session.as_ref().is_some_and(AcpSession::is_connected)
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
        if self.cached_inspect.len() >= MAX_OWNERS {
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

    pub(crate) fn cached_models(
        &self,
        instance: &HarnessInstance,
    ) -> Option<(String, Vec<bcode_harness_models::HarnessModel>)> {
        let key = (
            instance.executable.clone(),
            instance.config_namespace.clone(),
        );
        self.cached_models
            .get(&key)
            .filter(|(at, _, _)| at.elapsed() < MODELS_CACHE_TTL)
            .map(|(_, version, models)| (version.clone(), models.clone()))
    }

    pub(crate) fn record_models(
        &mut self,
        instance: &HarnessInstance,
        version: String,
        models: Vec<bcode_harness_models::HarnessModel>,
    ) {
        if self.cached_models.len() >= MAX_OWNERS {
            self.cached_models.pop_first();
        }
        self.cached_models.insert(
            (
                instance.executable.clone(),
                instance.config_namespace.clone(),
            ),
            (Instant::now(), version, models),
        );
    }

    fn observation_readiness(
        &mut self,
        instance: &HarnessInstance,
        observe: &HarnessObserveRequest,
    ) -> ObservationReadiness {
        let HarnessSessionTarget::Confirmed { session: binding } = &observe.target else {
            return ObservationReadiness::Run;
        };
        let Some(owner) = self.owners.get_mut(&binding.session_id) else {
            return ObservationReadiness::Run;
        };
        if owner.instance != *instance
            || observe.after != owner.next
            || observe.retention.as_ref().is_some_and(|retention| {
                retention.acknowledgment.is_some() || !retention.hydration.is_empty()
            })
        {
            return ObservationReadiness::Run;
        }
        let Some(session) = owner.session.as_mut() else {
            return ObservationReadiness::Run;
        };
        if session.binding() != binding {
            return ObservationReadiness::Run;
        }
        // Snapshot wake counter before pumping so any frame arriving concurrently triggers
        // an immediate retry instead of sleeping past it.
        let wake = session.transport_wake();
        let seen = wake.seen();
        session.pump_inbound_for_wait();
        if session.locally_ready() {
            return ObservationReadiness::Run;
        }
        if session.live_pending() {
            // Deliver the first chunk after idle immediately (0ms TTFT); coalesce rapid
            // subsequent chunks briefly so they share a frame without noticeable latency.
            let flush_immediately = owner
                .last_live_flush
                .is_none_or(|last| last.elapsed() >= FIRST_TOKEN_IDLE_WINDOW);
            return if flush_immediately {
                ObservationReadiness::Run
            } else {
                ObservationReadiness::LiveOnly(wake, seen)
            };
        }
        ObservationReadiness::Waiting(wake, seen)
    }

    /// Operations that only touch retained state and write to an already-running transport.
    fn handle_locked(
        &mut self,
        instance: &HarnessInstance,
        kind: &HarnessRequestKind,
    ) -> Result<HarnessServiceResponseKind, AcpError> {
        match kind {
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
            HarnessRequestKind::Observe { request: observe } => {
                self.handle_observe(instance, observe)
            }
            HarnessRequestKind::Reconcile { request: reconcile } => {
                let Some(binding) = &reconcile.binding else {
                    return Ok(HarnessServiceResponseKind::Reconciled {
                        response: HarnessReconciliation::Uncertain,
                    });
                };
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
            _ => Err(AcpError::Unsupported),
        }
    }

    fn prepare_open(
        &mut self,
        instance: &HarnessInstance,
        open: &HarnessOpenRequest,
        selection: Option<&bcode_harness_models::HarnessModelSelection>,
    ) -> Result<OpenPlan, AcpError> {
        if let Some(owner) = self.owners.get(&open.session_id) {
            // A later generation may replace an owner without a live or in-progress native
            // session (released by Close, or left uncertain by a failed open).
            let superseded = owner.instance == *instance
                && owner.session.is_none()
                && !owner.opening
                && open.generation > owner.open.generation;
            if !superseded {
                if owner.instance != *instance
                    || owner.open != *open
                    || owner.selection.as_ref() != selection
                {
                    return Err(AcpError::Stale);
                }
                return owner
                    .session
                    .as_ref()
                    .map(|session| {
                        OpenPlan::Existing(session.binding().clone(), owner.effective_model.clone())
                    })
                    .ok_or(AcpError::Uncertain);
            }
            self.owners.remove(&open.session_id);
        }
        if self.owners.len() >= MAX_OWNERS {
            self.owners
                .retain(|_, owner| owner.session.is_some() || owner.released.is_none());
            if self.owners.len() >= MAX_OWNERS {
                return Err(AcpError::Bounds);
            }
        }
        let mut launch = launch(instance, &open.working_directory)?;
        // Bcode's instructions, given to every new or resumed process before its first prompt.
        launch.instructions = open.context.as_ref().map(|context| context.text.clone());
        let binding = open
            .resume
            .clone()
            .unwrap_or_else(|| HarnessSessionBinding {
                schema_version: HARNESS_SCHEMA_VERSION,
                session_id: open.session_id.clone(),
                instance_id: instance.instance_id.clone(),
                native_session_id: open.open_id.clone(),
                native_version: "unverified-acp-v1".to_owned(),
                generation: open.generation,
            });
        // Retain the open before any native mutation; identical retries never spawn again.
        let mut owner = Owner::new(instance, open);
        owner.selection = selection.cloned();
        owner.opening = true;
        self.owners.insert(open.session_id.clone(), owner);
        let queue = self.prepare_tool_queue(&open.session_id, open.generation, &open.bridged_tools);
        let bridge_queue = (!open.bridged_tools.is_empty()).then_some(queue);
        Ok(OpenPlan::Spawn(launch, binding, bridge_queue))
    }

    fn prepare_tool_queue(
        &mut self,
        session_id: &str,
        generation: u64,
        bridged_tools: &[bcode_harness_models::ManagedToolAdvertisement],
    ) -> Arc<Mutex<ToolQueue>> {
        if let Some(existing) = self.tool_queues.get(session_id)
            && let Ok(mut guard) = existing.lock()
        {
            if guard
                .scope()
                .is_some_and(|scope| scope.generation == generation)
            {
                guard.set_advertisements(bridged_tools);
                return Arc::clone(existing);
            }
            guard.shutdown();
        }
        let queue = Arc::new(Mutex::new(ToolQueue::with_advertisements(bridged_tools)));
        self.tool_queues
            .insert(session_id.to_owned(), Arc::clone(&queue));
        queue
    }

    fn finish_open(
        &mut self,
        open: &HarnessOpenRequest,
        result: Result<AcpSession, OpenFailure>,
    ) -> Result<(HarnessSessionBinding, Option<String>), AcpError> {
        let Some(owner) = self
            .owners
            .get_mut(&open.session_id)
            .filter(|owner| owner.opening && owner.open == *open)
        else {
            // Deactivated or replaced meanwhile; a launched session is dropped and reaped.
            return Err(AcpError::Stale);
        };
        owner.opening = false;
        match result {
            Ok(session) => {
                let binding = session.binding().clone();
                let model = session.reported_model().map(str::to_owned);
                let instance = owner.instance.clone();
                owner.effective_model.clone_from(&model);
                owner.session = Some(session);
                self.record_inspect_version(&instance, binding.native_version.clone());
                Ok((binding, model))
            }
            Err(failure) => {
                if let Some(queue) = self.tool_queues.remove(&open.session_id)
                    && let Ok(mut guard) = queue.lock()
                {
                    guard.shutdown();
                }
                // Only failures that provably created nothing release the owner for a retry;
                // otherwise the open stays uncertain so a retry cannot duplicate a session.
                if !failure.native_session_possible {
                    self.owners.remove(&open.session_id);
                }
                Err(failure.error)
            }
        }
    }

    fn handle_close(
        &mut self,
        instance: &HarnessInstance,
        control: &HarnessControlRequest,
    ) -> Result<HarnessServiceResponseKind, AcpError> {
        let binding = confirmed(&control.target)?;
        let owner = self
            .owners
            .get_mut(&binding.session_id)
            .ok_or(AcpError::Uncertain)?;
        if owner.instance != *instance {
            return Err(AcpError::Stale);
        }
        if let Some((released, _)) = &owner.released {
            return if released == control {
                Ok(HarnessServiceResponseKind::Acknowledged {
                    mutation_id: control.mutation_id.clone(),
                })
            } else {
                Err(AcpError::Stale)
            };
        }
        let session = owner.session.as_mut().ok_or(AcpError::Uncertain)?;
        if session.binding() != binding {
            return Err(AcpError::Stale);
        }
        let reaped = session.reap_flag();
        session.send_close();
        owner.session.take();
        owner.released = Some((control.clone(), reaped));
        if let Some(queue) = self.tool_queues.remove(&binding.session_id)
            && let Ok(mut guard) = queue.lock()
        {
            guard.shutdown();
        }
        Ok(HarnessServiceResponseKind::Acknowledged {
            mutation_id: control.mutation_id.clone(),
        })
    }

    /// Record and write a configure mutation. `None` means an identical retry already
    /// succeeded.
    fn begin_configure(
        &mut self,
        instance: &HarnessInstance,
        configure: &HarnessConfigureRequest,
    ) -> Result<Option<PendingConfigure>, AcpError> {
        let binding = confirmed(&configure.target)?;
        self.session(instance, binding)?;
        let owner = self
            .owners
            .get_mut(&binding.session_id)
            .ok_or(AcpError::Stale)?;
        if let Some((retained, result)) = owner.configures.get(&configure.mutation_id) {
            if retained != configure {
                return Err(AcpError::Stale);
            }
            (*result)?;
            return Ok(None);
        }
        let session = owner.session.as_mut().ok_or(AcpError::Uncertain)?;
        // In flight until the acknowledgement is recorded; a retry meanwhile is uncertain.
        if !owner.configures.begin(
            &configure.mutation_id,
            (configure.clone(), Err(AcpError::Uncertain)),
        ) {
            return Err(AcpError::Uncertain);
        }
        let begun = session.begin_configure(&configure.setting);
        if let Err(error) = &begun {
            owner
                .configures
                .settle(&configure.mutation_id, (configure.clone(), Err(*error)));
        }
        begun.map(Some)
    }

    fn finish_configure(
        &mut self,
        configure: &HarnessConfigureRequest,
        result: &Result<Option<String>, AcpError>,
    ) -> Result<(), AcpError> {
        let binding = confirmed(&configure.target)?;
        let outcome = result.as_ref().map(|_| ()).map_err(|error| *error);
        if let Some(owner) = self.owners.get_mut(&binding.session_id) {
            if outcome != Err(AcpError::Uncertain)
                && owner
                    .configures
                    .get(&configure.mutation_id)
                    .is_some_and(|(retained, _)| retained == configure)
            {
                owner
                    .configures
                    .settle(&configure.mutation_id, (configure.clone(), outcome));
            }
            if let (Ok(model), Some(session)) = (result, owner.session.as_mut())
                && session.binding() == binding
            {
                session.finish_configure(model.as_deref());
            }
        }
        outcome
    }

    fn handle_interrupt(
        &mut self,
        instance: &HarnessInstance,
        control: &HarnessControlRequest,
    ) -> Result<HarnessServiceResponseKind, AcpError> {
        let binding = confirmed(&control.target)?;
        self.session(instance, binding)?;
        let owner = self
            .owners
            .get_mut(&binding.session_id)
            .ok_or(AcpError::Stale)?;
        if let Some((mutation_id, result)) = &owner.interrupt {
            if *mutation_id == control.mutation_id {
                (*result)?;
                return Ok(HarnessServiceResponseKind::Acknowledged {
                    mutation_id: control.mutation_id.clone(),
                });
            }
            if result.is_err_and(|error| error == AcpError::Uncertain) {
                return Err(AcpError::Uncertain);
            }
        }
        owner.interrupt = Some((control.mutation_id.clone(), Err(AcpError::Uncertain)));
        // Without a matching active turn nothing is sent; that is still an acknowledgement
        // (interrupt acknowledgement never proved settlement).
        let result = owner
            .session
            .as_mut()
            .ok_or(AcpError::Uncertain)?
            .interrupt_active(
                binding.generation,
                control.expected_submission_id.as_deref(),
            )
            .map(|_| ());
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
    ) -> Result<HarnessServiceResponseKind, AcpError> {
        let binding = confirmed(&observe.target)?;
        self.session(instance, binding)?;
        let owner = self
            .owners
            .get_mut(&binding.session_id)
            .ok_or(AcpError::Stale)?;
        if let Some((after, page)) = &owner.previous
            && observe.after == *after
            && observe.after != owner.next
        {
            return Ok(HarnessServiceResponseKind::Observations {
                response: page.clone(),
            });
        }
        if observe.after != owner.next {
            return Err(AcpError::Uncertain);
        }
        let session = owner.session.as_mut().ok_or(AcpError::Uncertain)?;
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
        owner.page_number = owner.page_number.checked_add(1).ok_or(AcpError::Bounds)?;
        let next_after = Some(format!(
            "antigravity-page-{}-{}",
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
        let mut retained = page.clone();
        retained.live = Vec::new();
        owner.previous = Some((observe.after.clone(), retained));
        owner.next = next_after;
        Ok(HarnessServiceResponseKind::Observations { response: page })
    }

    fn session(
        &mut self,
        instance: &HarnessInstance,
        binding: &HarnessSessionBinding,
    ) -> Result<&mut AcpSession, AcpError> {
        let owner = self
            .owners
            .get_mut(&binding.session_id)
            .ok_or(AcpError::Uncertain)?;
        if owner.instance != *instance {
            return Err(AcpError::Stale);
        }
        let session = owner.session.as_mut().ok_or(AcpError::Uncertain)?;
        if session.binding() != binding {
            return Err(AcpError::Stale);
        }
        Ok(session)
    }
}

const fn failure(error: AcpError) -> HarnessFailure {
    match error {
        AcpError::Stale => HarnessFailure::StaleGeneration,
        AcpError::Unsupported => HarnessFailure::Unsupported,
        AcpError::Configuration | AcpError::Bounds | AcpError::Protocol => {
            HarnessFailure::InvalidRequest
        }
        AcpError::Busy => HarnessFailure::Conflict,
        AcpError::Rejected => HarnessFailure::Policy,
        AcpError::Disconnected => HarnessFailure::Unavailable,
        AcpError::Uncertain => HarnessFailure::Uncertain,
    }
}

const fn confirmed(target: &HarnessSessionTarget) -> Result<&HarnessSessionBinding, AcpError> {
    match target {
        HarnessSessionTarget::Confirmed { session: binding } => Ok(binding),
        HarnessSessionTarget::Prepared { .. } => Err(AcpError::Unsupported),
    }
}

pub(crate) fn launch(instance: &HarnessInstance, cwd: &str) -> Result<Launch, AcpError> {
    if instance.auth.provider_id != AUTH_PROVIDER_ID
        || instance.config_namespace != instance.auth.credential_namespace
        || instance.auth.custody != AuthCustodyMode::NativeManaged
    {
        return Err(AcpError::Configuration);
    }
    Ok(Launch {
        executable: PathBuf::from(&instance.executable),
        gemini_dir: PathBuf::from(&instance.config_namespace),
        working_directory: PathBuf::from(cwd),
        timeout: Duration::from_secs(30),
        clock: Clock::system(),
        instructions: None,
    })
}

/// Capabilities declared by the Antigravity ACP harness backend.
#[must_use]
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
            "Native ACP session/set_model for subsequent turns; acknowledgement is the native response, not proof a later turn used it",
        ),
        permission_mode: constrained(
            "default=default, accept_edits=accept-edits, plan=plan via ACP session/set_mode; applies to subsequent turns",
        ),
        resume: constrained(
            "Exact binding and ACP sessionId via session/resume without history replay; requires matching native CLI version",
        ),
        // ACP has no mid-turn input: a running prompt cannot be steered. Next-turn input is
        // admitted only after the foreground prompt completes (see `submit`).
        steering: HarnessCapability {
            support: HarnessSupportLevel::Unsupported,
            constraints: vec![
                "ACP has no mid-turn input; queue a follow-up for after the running prompt completes".to_owned(),
            ],
        },
        approval: constrained("Exact generation ACP session/request_permission callback"),
        questions: unsupported(),
        assistance: unsupported(),
        interrupt: constrained(
            "ACP session/cancel notification sent only while the expected submission's turn runs; acknowledgement is not authoritative settlement",
        ),
        authoritative_settlement: unsupported(),
        background_continuation: unsupported(),
        authentication: constrained(
            "Native Google OAuth via client-terminal agy acp --login; no remote verification",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_harness_models::HarnessPreparedSession;

    #[test]
    fn prepared_target_is_not_promoted_to_an_invented_acp_session() {
        let target = HarnessSessionTarget::Prepared {
            session: HarnessPreparedSession {
                open_id: "open".into(),
                session_id: "session".into(),
                instance_id: "instance".into(),
                generation: 1,
                native_version: "1.5.15".into(),
                requested_native_session_id: None,
            },
        };
        assert_eq!(confirmed(&target), Err(AcpError::Unsupported));
    }

    pub fn instance() -> HarnessInstance {
        HarnessInstance {
            instance_id: "antigravity".into(),
            plugin_id: PLUGIN_ID.into(),
            executable: "/bin/agy".into(),
            config_namespace: "/home/user/.gemini".into(),
            auth: bcode_harness_models::HarnessAuthBinding {
                provider_id: AUTH_PROVIDER_ID.into(),
                profile: "native".into(),
                credential_namespace: "/home/user/.gemini".into(),
                custody: AuthCustodyMode::NativeManaged,
            },
        }
    }

    fn open_request(generation: u64) -> HarnessOpenRequest {
        HarnessOpenRequest {
            context: None,
            open_id: format!("open-{generation}"),
            session_id: "session".into(),
            generation,
            working_directory: "/work".into(),
            resume: None,
            parent_assistance: None,
            bridged_tools: Vec::new(),
        }
    }

    #[test]
    fn only_definite_open_failures_release_the_owner_for_a_retry() {
        let mut state = PluginState::default();
        let instance = instance();
        let first = open_request(1);
        assert!(matches!(
            state.prepare_open(&instance, &first, None),
            Ok(OpenPlan::Spawn(..))
        ));
        // An identical retry while the native open runs never spawns a second process.
        assert!(matches!(
            state.prepare_open(&instance, &first, None),
            Err(AcpError::Uncertain)
        ));

        // A rejected `session/new` created nothing: the same open may be retried.
        let rejected = OpenFailure {
            error: AcpError::Rejected,
            native_session_possible: false,
        };
        assert_eq!(
            state.finish_open(&first, Err(rejected)),
            Err(AcpError::Rejected)
        );
        assert!(matches!(
            state.prepare_open(&instance, &first, None),
            Ok(OpenPlan::Spawn(..))
        ));

        // A timeout may have created a native session: retries stay uncertain...
        let timed_out = OpenFailure {
            error: AcpError::Uncertain,
            native_session_possible: true,
        };
        assert_eq!(
            state.finish_open(&first, Err(timed_out)),
            Err(AcpError::Uncertain)
        );
        assert!(matches!(
            state.prepare_open(&instance, &first, None),
            Err(AcpError::Uncertain)
        ));
        // ...until a later generation supersedes the abandoned open.
        assert!(matches!(
            state.prepare_open(&instance, &open_request(2), None),
            Ok(OpenPlan::Spawn(..))
        ));
        // A stale generation cannot replace the newer owner.
        assert!(matches!(
            state.prepare_open(&instance, &first, None),
            Err(AcpError::Stale)
        ));
    }

    #[test]
    fn capabilities_are_explicit_and_valid() {
        let declared = capabilities();
        assert!(declared.validate().is_ok());
        assert_eq!(
            declared.model_switch.support,
            HarnessSupportLevel::Constrained
        );
        assert_eq!(
            declared.permission_mode.support,
            HarnessSupportLevel::Constrained
        );
        assert_eq!(
            declared.authoritative_settlement.support,
            HarnessSupportLevel::Unsupported
        );
        assert_eq!(
            declared.background_continuation.support,
            HarnessSupportLevel::Unsupported
        );
        // `submit` rejects every steer placement, so the host must refuse mid-turn input
        // before delivery instead of routing it here; the reason is shown to the user.
        assert_eq!(declared.steering.support, HarnessSupportLevel::Unsupported);
        assert_eq!(declared.steering.constraints.len(), 1);
    }

    #[test]
    fn manifest_declares_managed_tool_queue_service_and_metadata() {
        let definition = plugin_definition();
        let manifest_toml = definition
            .metadata
            .manifest_toml
            .as_deref()
            .expect("embedded manifest");
        assert!(
            manifest_toml.contains(bcode_harness_models::tool_queue_contract::INTERFACE_ID_STR)
        );
        assert!(manifest_toml.contains("bridge_tool_prefix = \"mcp__bcode-tools__\""));
        assert!(manifest_toml.contains("shell.run"));
    }

    #[test]
    fn a_held_drain_answers_once_a_call_is_queued_or_the_binding_is_revoked() {
        use bcode_harness_mcp_bridge::McpBridgeServer;
        use bcode_harness_models::ManagedToolQueueScope;
        use bcode_harness_models::tool_queue_contract::v1::HarnessToolQueue as _;
        use std::io::Write as _;
        let scope = || ManagedToolQueueScope {
            session_id: "session-1".into(),
            generation: 1,
            bridge_id: "bridge-1".into(),
        };
        let plugin = AntigravityHarnessPlugin::default();
        let cx = Call::detached();
        let drain = || ManagedToolQueueRequest::Drain {
            scope: scope(),
            wait_millis: bcode_harness_models::MAX_MANAGED_TOOL_DRAIN_WAIT_MILLIS,
        };
        futures::executor::block_on(async {
            let bind = ManagedToolQueueRequest::Bind { scope: scope() };
            assert_eq!(
                plugin.bind(&cx, bind).await.unwrap(),
                ManagedToolQueueResponse::Bound
            );
            let queue = Arc::clone(&plugin.harness.lock().unwrap().tool_queues["session-1"]);
            let bridge = McpBridgeServer::start(queue).unwrap();
            let call = async {
                let body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"ocr_extract","arguments":{"path":"a.png"}}}"#;
                let mut client = std::net::TcpStream::connect(bridge.addr()).unwrap();
                write!(
                    client,
                    "POST /mcp HTTP/1.1\r\nAuthorization: {}\r\nContent-Length: {}\r\n\r\n{body}",
                    bridge.authorization(),
                    body.len()
                )
                .unwrap();
                client
            };
            let (drained, _client) = futures::join!(plugin.drain(&cx, drain()), call);
            let ManagedToolQueueResponse::Requests { requests } = drained.unwrap() else {
                panic!("a queued call must be drained");
            };
            assert_eq!(requests.len(), 1);

            let revoke = ManagedToolQueueRequest::Revoke { scope: scope() };
            let (drained, revoked) =
                futures::join!(plugin.drain(&cx, drain()), plugin.revoke(&cx, revoke));
            assert_eq!(revoked.unwrap(), ManagedToolQueueResponse::Revoked);
            assert_eq!(drained.unwrap(), ManagedToolQueueResponse::Rejected);
        });
    }

    #[test]
    fn the_tool_queue_enforces_scope_and_operation_matching() {
        use bcode_harness_models::ManagedToolQueueScope;
        use bcode_harness_models::tool_queue_contract::v1::HarnessToolQueue as _;
        let harness = AntigravityHarness::default();
        let invoke_queue = |request: ManagedToolQueueRequest| harness.tool_queue(request);

        let scope = ManagedToolQueueScope {
            session_id: "sess-1".into(),
            generation: 1,
            bridge_id: "bridge-1".into(),
        };
        // Operation mismatch fails closed.
        assert_eq!(
            futures::executor::block_on(AntigravityHarnessPlugin::default().drain(
                &Call::detached(),
                ManagedToolQueueRequest::Bind {
                    scope: scope.clone()
                }
            ))
            .unwrap(),
            ManagedToolQueueResponse::Rejected
        );
        // Bind -> idempotent Bind -> Drain -> Revoke -> Drain rejected.
        assert_eq!(
            invoke_queue(ManagedToolQueueRequest::Bind {
                scope: scope.clone()
            }),
            ManagedToolQueueResponse::Bound
        );
        assert_eq!(
            invoke_queue(ManagedToolQueueRequest::Bind {
                scope: scope.clone()
            }),
            ManagedToolQueueResponse::Bound
        );
        assert_eq!(
            invoke_queue(ManagedToolQueueRequest::Drain {
                scope: scope.clone(),
                wait_millis: 0
            }),
            ManagedToolQueueResponse::Requests {
                requests: Vec::new()
            }
        );
        assert_eq!(
            invoke_queue(ManagedToolQueueRequest::Revoke {
                scope: scope.clone()
            }),
            ManagedToolQueueResponse::Revoked
        );
        assert_eq!(
            invoke_queue(ManagedToolQueueRequest::Drain {
                scope,
                wait_millis: 0
            }),
            ManagedToolQueueResponse::Rejected
        );
    }
}

// Identity and service declarations come from the embedded manifest only.
bcode_plugin_sdk::declared_plugin!(
    AntigravityHarnessPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            bcode_machine_models::agent::SERVICE_DESCRIPTOR,
            bcode_machine_models::agent_bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_machine_models::agent_check::SERVICE_DESCRIPTOR,
            bcode_machine_models::agent_bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_machine_models::agent_share::SERVICE_DESCRIPTOR,
            bcode_machine_models::agent_bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_machine_models::agent_use::SERVICE_DESCRIPTOR,
            bcode_machine_models::agent_bpdl::SERVICE_PACKAGES
        ),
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
