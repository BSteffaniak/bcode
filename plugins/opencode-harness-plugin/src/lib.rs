#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! `OpenCode` sessions in Bcode, over the HTTP API of a private `opencode serve` process for each
//! session. This plugin is no model provider and runs no tools: `OpenCode` does.
mod auth;
mod candidates;
pub mod config;
mod display;
mod edits;
mod forms;
mod models;
mod permissions;
mod recovery;
mod retention;
pub mod server;
pub mod session;

use auth::Offer;
use bcode_harness_mcp_bridge::Queue as ToolQueue;
use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HarnessAuthRequest, HarnessAuthStep, HarnessCandidatesRequest,
    HarnessCandidatesResponse, HarnessCapabilities, HarnessCapability, HarnessCompleteness,
    HarnessConfigureRequest, HarnessControlRequest, HarnessFailure, HarnessInspection,
    HarnessInstance, HarnessLoginReply, HarnessLoginRequest, HarnessModelSelection,
    HarnessModelsRequest, HarnessModelsResponse, HarnessObservationPage, HarnessObserveRequest,
    HarnessOpenRequest, HarnessOperation, HarnessPrepareCandidateRequest,
    HarnessPrepareCandidateResponse, HarnessReconciliation, HarnessRecoveryRequest,
    HarnessRecoveryResponse, HarnessRequest, HarnessRequestKind, HarnessServiceResponse,
    HarnessServiceResponseKind, HarnessSessionBinding, HarnessSessionTarget, HarnessSupportLevel,
    ManagedToolQueueRequest, ManagedToolQueueResponse, ManagedToolQueueScope,
};
use bcode_model_provider_runtime::RetainedRuntime;
use bcode_plugin_sdk::definition::product_service_context;
use bcode_plugin_sdk::harness::{
    RetryMemory, ToolQueueAttempt, admit_harness_request, hold_tool_queue_drain,
};
use bcode_plugin_sdk::{NativeServiceContext, ServiceCancellation, ServiceEventEmitter};
use bcode_provider_auth_models::managed::{AuthReadiness, SensitiveAuthInteraction};
use bmux_plugin_sdk::author::{self, Call, Declarations, Error, Plugin};
use config::Config;
use server::{OpenCodeError, Wake};
use session::{Opening, Session};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};

pub(crate) const PLUGIN_ID: &str = "bcode.opencode-harness";
/// Sign-in provider of every instance.
pub(crate) const AUTH_PROVIDER_ID: &str = "bcode.opencode";
/// How `OpenCode` calls the tools of Bcode's MCP server. The manifest names the same prefix.
pub(crate) const BRIDGE_TOOL_PREFIX: &str = "bcode-tools_";
/// How often a waiting `observe` looks whether it was cancelled.
const OBSERVE_WAIT_SLICE: Duration = Duration::from_millis(100);
/// How long live text waits for more, so that a burst shares a page.
const LIVE_COALESCE: Duration = Duration::from_millis(10);
/// Live text after a pause this long is shown at once.
const FIRST_TOKEN_IDLE_WINDOW: Duration = Duration::from_millis(80);
/// How long a list of models counts as current.
const OFFER_TTL: Duration = Duration::from_secs(15);
/// Mutations that are remembered for a retry, per session.
const MAX_REMEMBERED: usize = 64;
/// Sessions kept, running or closed.
const MAX_SESSIONS: usize = 32;
/// Sign-ins in progress.
const MAX_TERMINAL_FLOWS: usize = 32;
/// Tool queues kept.
const MAX_TOOL_QUEUES: usize = 128;

/// How long a release waits for an operation that uses a session.
const RELEASE_LOCK_WAIT: Duration = Duration::from_secs(1);
/// How long a release takes at most. With [`RELEASE_LOCK_WAIT`], it leaves room for the end of the
/// turns and of the processes.
const RELEASE_WAIT: Duration = Duration::from_millis(4_500);

/// One conversation. Its own lock lets others go on while `OpenCode` answers.
struct Entry {
    instance: HarnessInstance,
    open: HarnessOpenRequest,
    selection: Option<HarnessModelSelection>,
    queue: Arc<Mutex<ToolQueue>>,
    /// It could not be opened. Opening it again is safe.
    failed: AtomicBool,
    /// It was closed.
    released: AtomicBool,
    owner: Mutex<Owner>,
}

struct Owner {
    /// Why opening failed.
    failure: OpenCodeError,
    session: Option<Session>,
    page_number: u64,
    next: Option<String>,
    previous: Option<(Option<String>, HarnessObservationPage)>,
    interrupts: RetryMemory<(HarnessControlRequest, Result<(), OpenCodeError>)>,
    configures: RetryMemory<(HarnessConfigureRequest, Result<(), OpenCodeError>)>,
    /// The close that ended the server, and whether the process is gone.
    released: Option<(HarnessControlRequest, Arc<AtomicBool>)>,
    last_live: Option<Instant>,
}

impl Owner {
    /// The session that `binding` names.
    fn session(&mut self, binding: &HarnessSessionBinding) -> Result<&mut Session, OpenCodeError> {
        let session = self.session.as_mut().ok_or(OpenCodeError::Uncertain)?;
        if session.binding() == binding {
            Ok(session)
        } else {
            Err(OpenCodeError::Stale)
        }
    }
}

impl Entry {
    fn lock(&self) -> Result<MutexGuard<'_, Owner>, OpenCodeError> {
        self.owner.lock().map_err(|_| OpenCodeError::Uncertain)
    }

    fn is_over(&self) -> bool {
        self.failed.load(Ordering::SeqCst) || self.released.load(Ordering::SeqCst)
    }

    fn end_queue(&self) {
        self.queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .shutdown();
    }
}

/// Bookkeeping of the plugin. Nothing waits while it is locked.
#[derive(Default)]
pub(crate) struct PluginState {
    entries: BTreeMap<String, Arc<Entry>>,
    tool_queues: BTreeMap<String, Arc<Mutex<ToolQueue>>>,
    terminal_flows: BTreeMap<String, HarnessInstance>,
    /// What `OpenCode` offers, by program, data directory and whether the database is Bcode's own.
    offers: BTreeMap<(String, String, bool), (Instant, Offer)>,
}

/// The sessions with `OpenCode` and their servers.
///
/// Operations wait for `OpenCode`, so the plugin runs them off the host's executor.
#[derive(Default)]
pub struct OpenCodeHarness {
    state: Mutex<PluginState>,
    /// The plugin is released: waits end and nothing starts any more.
    closed: AtomicBool,
}

/// The `OpenCode` harness plugin.
#[derive(Default)]
pub struct OpenCodeHarnessPlugin {
    harness: Arc<OpenCodeHarness>,
    runtime: RetainedRuntime,
}

impl Plugin for OpenCodeHarnessPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn bcode_harness_models::contract::v1::Harness>()
            .provide::<dyn bcode_harness_models::candidates_contract::v1::HarnessCandidates>()
            .provide::<dyn bcode_harness_models::models_contract::v1::HarnessModels>()
            .provide::<dyn bcode_harness_models::terminal_auth_contract::v1::HarnessTerminalAuth>()
            .provide::<dyn bcode_harness_models::tool_queue_contract::v1::HarnessToolQueue>()
            .provide::<dyn bcode_harness_models::recovery_contract::v1::HarnessRecovery>();
    }

    async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
        self.harness.close();
        let harness = Arc::clone(&self.harness);
        self.runtime
            .release_after(
                move || harness.release(),
                RELEASE_WAIT + Duration::from_millis(500),
            )
            .await
            .map_err(|error| Error::failed(error.to_string()))
    }
}

fn state_unavailable() -> Error {
    Error::service("unavailable", "OpenCode harness state unavailable")
}

bcode_plugin_sdk::harness_provider!(OpenCodeHarnessPlugin, serve);

impl OpenCodeHarnessPlugin {
    /// Run `work` off the host's executor with the settings, credentials and cancellation of
    /// the invocation `cx` serves.
    ///
    /// Work outlives an abandoned wait: a native mutation in progress is always recorded.
    async fn run<T: Send + 'static>(
        &self,
        cx: &Call,
        interface_id: &str,
        operation: &str,
        work: impl FnOnce(&OpenCodeHarness, &NativeServiceContext) -> author::Result<T> + Send + 'static,
    ) -> author::Result<T> {
        let context = product_service_context(
            cx,
            PLUGIN_ID,
            interface_id,
            operation,
            ServiceEventEmitter::default(),
        )?;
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
        self.run(
            cx,
            bcode_harness_models::contract::INTERFACE_ID_STR,
            operation.as_str(),
            move |harness, context| harness.serve(&request, context),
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
        self.run(
            cx,
            bcode_harness_models::models_contract::INTERFACE_ID_STR,
            operation,
            move |harness, context| harness.serve_models(&request, context),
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
            move |harness, context| {
                harness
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

/// Discovery looks at installations only; it reads no state.
impl bcode_harness_models::candidates_contract::v1::HarnessCandidates for OpenCodeHarnessPlugin {
    async fn discover_candidates(
        &self,
        cx: &Call,
        request: HarnessCandidatesRequest,
    ) -> author::Result<HarnessCandidatesResponse> {
        self.run(
            cx,
            bcode_harness_models::candidates_contract::INTERFACE_ID_STR,
            bcode_harness_models::candidates_contract::OP_DISCOVER_CANDIDATES.as_str(),
            move |_, context| {
                candidates::discover_response(&request, context.config.state_root.as_deref())
            },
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
            move |_, context| {
                candidates::prepare_response(&request, context.config.state_root.as_deref())
            },
        )
        .await
    }
}

impl bcode_harness_models::models_contract::v1::HarnessModels for OpenCodeHarnessPlugin {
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
    for OpenCodeHarnessPlugin
{
    async fn prepare_login(
        &self,
        cx: &Call,
        request: HarnessLoginRequest,
    ) -> author::Result<HarnessLoginReply> {
        self.run(
            cx,
            bcode_harness_models::terminal_auth_contract::INTERFACE_ID_STR,
            bcode_harness_models::terminal_auth_contract::OP_PREPARE_LOGIN.as_str(),
            move |_, context| auth::prepare_login(&request, context),
        )
        .await
    }
}

macro_rules! tool_queue_operations {
    ($($operation:ident),+ $(,)?) => {
        /// Every refusal is the same `Rejected`: the queue never says why.
        impl bcode_harness_models::tool_queue_contract::v1::HarnessToolQueue for OpenCodeHarnessPlugin {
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

impl bcode_harness_models::recovery_contract::v1::HarnessRecovery for OpenCodeHarnessPlugin {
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

/// End the session of `entry`, unless an operation still uses it at `deadline`.
fn end_session(entry: &Entry, deadline: Instant) -> Option<Arc<AtomicBool>> {
    let mut session = loop {
        match entry.owner.try_lock() {
            Ok(mut owner) => break owner.session.take(),
            Err(TryLockError::Poisoned(owner)) => break owner.into_inner().session.take(),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(TryLockError::WouldBlock) => break None,
        }
    }?;
    session.close();
    Some(session.reap_flag())
}

/// Whether a waiting `observe` has something to return.
enum Observable {
    Now,
    /// Only live text, which may wait for more.
    Live(Wake, u64),
    Nothing(Wake, u64),
}

impl OpenCodeHarness {
    fn lock(&self) -> Result<MutexGuard<'_, PluginState>, OpenCodeError> {
        let state = self.state.lock().map_err(|_| OpenCodeError::Disconnected)?;
        if self.closed.load(Ordering::SeqCst) {
            return Err(OpenCodeError::Disconnected);
        }
        Ok(state)
    }

    /// Serve one admitted `harness/v1` request.
    ///
    /// # Errors
    /// * Refuses a cancelled invocation, a released plugin and a response that would violate the
    ///   contract. A native failure is a response.
    pub fn serve(
        &self,
        request: &HarnessRequest,
        context: &NativeServiceContext,
    ) -> author::Result<HarnessServiceResponse> {
        if let HarnessRequestKind::Observe { request: observe } = &request.kind {
            self.judge_edits(&request.instance, observe);
            self.wait_for_observations(&request.instance, observe, &context.cancellation);
        }
        self.refuse_released()?;
        if context.cancellation.is_cancelled() {
            return Err(Error::service(
                "invalid_request",
                "OpenCode harness invocation cancelled",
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
                "OpenCode harness response failed contract validation",
            )
        })?;
        Ok(response)
    }

    /// Nothing starts once the plugin is released.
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

    /// Stop what runs and end every server, and wait a bounded time for the processes to be gone. A
    /// session that is still opening is ended by its `open`.
    pub fn release(&self) {
        self.close();
        let state = std::mem::take(&mut *self.state.lock().unwrap_or_else(PoisonError::into_inner));
        for queue in state.tool_queues.values() {
            queue
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .shutdown();
        }
        let started = Instant::now();
        // At once, because each turn may take a moment to stop.
        let processes: Vec<_> = std::thread::scope(|scope| {
            let mut ending = Vec::new();
            for entry in state.entries.values() {
                ending.push(scope.spawn(|| end_session(entry, started + RELEASE_LOCK_WAIT)));
            }
            ending
                .into_iter()
                .filter_map(|ended| ended.join().ok().flatten())
                .collect()
        });
        let deadline = started + RELEASE_WAIT;
        for reaped in processes {
            recovery::wait_reaped(&reaped, deadline);
        }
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

    /// The conversation that `binding` names, if it is one of `instance`.
    fn entry(
        &self,
        instance: &HarnessInstance,
        binding: &HarnessSessionBinding,
    ) -> Result<Arc<Entry>, OpenCodeError> {
        let entry = self
            .lock()?
            .entries
            .get(&binding.session_id)
            .cloned()
            .ok_or(OpenCodeError::Uncertain)?;
        if entry.instance == *instance {
            Ok(entry)
        } else {
            Err(OpenCodeError::Stale)
        }
    }

    /// Take the verdicts that `observe` carries. The agent waits for them, so this comes before any
    /// wait of the request itself.
    fn judge_edits(&self, instance: &HarnessInstance, observe: &HarnessObserveRequest) {
        if let HarnessSessionTarget::Confirmed { session: binding } = &observe.target
            && let Ok(entry) = self.entry(instance, binding)
            && let Ok(mut owner) = entry.lock()
            && let Ok(session) = owner.session(binding)
        {
            session.judge(&observe.native_verdicts);
        }
    }

    /// Wait until the observed session has something to say, the wait is over or cancelled.
    fn wait_for_observations(
        &self,
        instance: &HarnessInstance,
        observe: &HarnessObserveRequest,
        cancellation: &ServiceCancellation,
    ) {
        let HarnessSessionTarget::Confirmed { session: binding } = &observe.target else {
            return;
        };
        if observe.wait_millis == 0 {
            return;
        }
        let deadline = Instant::now() + Duration::from_millis(u64::from(observe.wait_millis));
        let mut live_until = None;
        loop {
            let (wake, seen, until) = match self.observable(instance, observe, binding) {
                Observable::Now => return,
                Observable::Live(wake, seen) => {
                    let until = *live_until
                        .get_or_insert_with(|| (Instant::now() + LIVE_COALESCE).min(deadline));
                    (wake, seen, until)
                }
                Observable::Nothing(wake, seen) => (wake, seen, deadline),
            };
            loop {
                let now = Instant::now();
                if now >= until || cancellation.is_cancelled() || self.closed.load(Ordering::SeqCst)
                {
                    return;
                }
                if wake.wait_changed(seen, (until - now).min(OBSERVE_WAIT_SLICE)) {
                    break;
                }
            }
        }
    }

    fn observable(
        &self,
        instance: &HarnessInstance,
        observe: &HarnessObserveRequest,
        binding: &HarnessSessionBinding,
    ) -> Observable {
        let Ok(entry) = self.entry(instance, binding) else {
            return Observable::Now;
        };
        let Ok(mut owner) = entry.lock() else {
            return Observable::Now;
        };
        if observe.after != owner.next {
            return Observable::Now;
        }
        let last_live = owner.last_live;
        let Ok(session) = owner.session(binding) else {
            return Observable::Now;
        };
        // Counted before the look, so that nothing that comes meanwhile is slept through.
        let wake = session.wake();
        let seen = wake.seen();
        session.pump();
        if session.is_ready() {
            Observable::Now
        } else if session.live_pending() {
            if last_live.is_none_or(|last| last.elapsed() >= FIRST_TOKEN_IDLE_WINDOW) {
                Observable::Now
            } else {
                Observable::Live(wake, seen)
            }
        } else {
            Observable::Nothing(wake, seen)
        }
    }

    fn handle(
        &self,
        request: &HarnessRequest,
        context: &NativeServiceContext,
    ) -> Result<HarnessServiceResponseKind, OpenCodeError> {
        let instance = &request.instance;
        let config = Config::from_context(context)?;
        config.validate_instance(instance)?;
        match &request.kind {
            HarnessRequestKind::Inspect => {
                let launch = config.launch(instance, &instance.config_namespace)?;
                Ok(HarnessServiceResponseKind::Inspection {
                    response: HarnessInspection {
                        native_version: launch.somewhere().supported_version()?.to_string(),
                        executable_identity: instance.executable.clone(),
                        config_namespace: instance.config_namespace.clone(),
                        capabilities: capabilities(),
                    },
                })
            }
            HarnessRequestKind::Open { request: open } => self
                .open(instance, open, None, &config)
                .map(|(binding, _)| HarnessServiceResponseKind::Opened { response: binding }),
            HarnessRequestKind::Submit { target, submission } => {
                let binding = confirmed(target)?;
                let entry = self.entry(instance, binding)?;
                let receipt = entry.lock()?.session(binding)?.submit(submission)?;
                Ok(HarnessServiceResponseKind::Receipt { response: receipt })
            }
            HarnessRequestKind::Respond { target, response } => {
                let binding = confirmed(target)?;
                let entry = self.entry(instance, binding)?;
                entry.lock()?.session(binding)?.respond(response)?;
                Ok(acknowledged(&response.response_id))
            }
            HarnessRequestKind::Observe { request: observe } => self.observe(instance, observe),
            HarnessRequestKind::Interrupt { request: control } => self.interrupt(instance, control),
            HarnessRequestKind::Configure { request: configure } => {
                self.configure(instance, configure)
            }
            HarnessRequestKind::Close { request: control } => self.close_session(instance, control),
            HarnessRequestKind::Reconcile { request: reconcile } => {
                let Some(binding) = reconcile
                    .binding
                    .as_ref()
                    .filter(|_| reconcile.submission_id.is_none() && reconcile.open_id.is_none())
                else {
                    return Ok(HarnessServiceResponseKind::Reconciled {
                        response: HarnessReconciliation::Uncertain,
                    });
                };
                let entry = self.entry(instance, binding)?;
                let mut owner = entry.lock()?;
                let session = owner.session(binding)?;
                session.pump();
                let status = session.status();
                drop(owner);
                Ok(HarnessServiceResponseKind::Reconciled {
                    response: HarnessReconciliation::Known {
                        binding: binding.clone(),
                        receipt: None,
                        status,
                    },
                })
            }
            HarnessRequestKind::AuthStatus { verify: true } => Err(OpenCodeError::Unsupported),
            HarnessRequestKind::AuthStatus { verify: false } => {
                Ok(HarnessServiceResponseKind::AuthStatus {
                    response: auth::status(instance, self.readiness(instance, &config)?),
                    admission: None,
                })
            }
            HarnessRequestKind::AuthBegin { request: step }
            | HarnessRequestKind::AuthContinue { request: step }
            | HarnessRequestKind::AuthCancel { request: step } => {
                self.sign_in_step(instance, &request.kind, step, &config)
            }
        }
    }

    /// Whether `OpenCode` has a model to work with.
    fn readiness(
        &self,
        instance: &HarnessInstance,
        config: &Config,
    ) -> Result<AuthReadiness, OpenCodeError> {
        if !std::path::Path::new(&instance.config_namespace).is_dir() {
            // Looking would create it.
            config.launch(instance, &instance.config_namespace)?;
            return Ok(AuthReadiness::Unknown);
        }
        Ok(self.offer(instance, config)?.readiness())
    }

    /// The models and accounts that `OpenCode` has, asked a moment ago or now.
    pub(crate) fn offer(
        &self,
        instance: &HarnessInstance,
        config: &Config,
    ) -> Result<Offer, OpenCodeError> {
        let launch = config.launch(instance, &instance.config_namespace)?;
        let key = (
            instance.executable.clone(),
            instance.config_namespace.clone(),
            launch.own_database,
        );
        if let Some((_, offer)) = self
            .lock()?
            .offers
            .get(&key)
            .filter(|(at, _)| at.elapsed() < OFFER_TTL)
        {
            return Ok(offer.clone());
        }
        let offer = Offer::ask(&launch.somewhere())?;
        let mut state = self.lock()?;
        if state.offers.len() >= MAX_SESSIONS {
            state.offers.pop_first();
        }
        state.offers.insert(key, (Instant::now(), offer.clone()));
        drop(state);
        Ok(offer)
    }

    /// Open a conversation, or return it if the same request opened it before. A repeated request
    /// waits for the first one.
    pub(crate) fn open(
        &self,
        instance: &HarnessInstance,
        open: &HarnessOpenRequest,
        selection: Option<&HarnessModelSelection>,
        config: &Config,
    ) -> Result<(HarnessSessionBinding, Option<String>), OpenCodeError> {
        let launch = config.launch(instance, &open.working_directory)?;
        let entry = self.lock()?.admit_open(instance, open, selection)?;
        let mut owner = entry.lock()?;
        if let Some(session) = &owner.session {
            return Ok((
                session.binding().clone(),
                session.model().map(str::to_owned),
            ));
        }
        if entry.is_over() {
            return Err(owner.failure);
        }
        let opened = Session::open(&Opening {
            launch: &launch,
            instance,
            open,
            agent: config.agent(instance),
            model: selection.map(|selected| selected.model_id.as_str()),
            queue: Arc::clone(&entry.queue),
        });
        // Released meanwhile: the session ends here.
        let opened = opened.and_then(|session| {
            if self.closed.load(Ordering::SeqCst) {
                Err(OpenCodeError::Disconnected)
            } else {
                Ok(session)
            }
        });
        let opened = match opened {
            Ok(session) => {
                let answer = (
                    session.binding().clone(),
                    session.model().map(str::to_owned),
                );
                owner.session = Some(session);
                Ok(answer)
            }
            Err(error) => {
                owner.failure = error;
                entry.failed.store(true, Ordering::SeqCst);
                entry.end_queue();
                Err(error)
            }
        };
        drop(owner);
        opened
    }

    fn interrupt(
        &self,
        instance: &HarnessInstance,
        control: &HarnessControlRequest,
    ) -> Result<HarnessServiceResponseKind, OpenCodeError> {
        let binding = confirmed(&control.target)?;
        let entry = self.entry(instance, binding)?;
        let mut owner = entry.lock()?;
        owner.session(binding)?;
        if let Some((known, outcome)) = owner.interrupts.get(&control.mutation_id) {
            if known != control {
                return Err(OpenCodeError::Stale);
            }
            (*outcome)?;
            return Ok(acknowledged(&control.mutation_id));
        }
        let open = (control.clone(), Err(OpenCodeError::Uncertain));
        if !owner.interrupts.begin(&control.mutation_id, open) {
            return Err(OpenCodeError::Bounds);
        }
        let outcome = owner
            .session(binding)?
            .interrupt(control.expected_submission_id.as_deref());
        owner
            .interrupts
            .settle(&control.mutation_id, (control.clone(), outcome));
        drop(owner);
        outcome.map(|()| acknowledged(&control.mutation_id))
    }

    fn configure(
        &self,
        instance: &HarnessInstance,
        configure: &HarnessConfigureRequest,
    ) -> Result<HarnessServiceResponseKind, OpenCodeError> {
        let binding = confirmed(&configure.target)?;
        let entry = self.entry(instance, binding)?;
        let mut owner = entry.lock()?;
        owner.session(binding)?;
        if let Some((known, outcome)) = owner.configures.get(&configure.mutation_id) {
            if known != configure {
                return Err(OpenCodeError::Stale);
            }
            (*outcome)?;
            return Ok(acknowledged(&configure.mutation_id));
        }
        let open = (configure.clone(), Err(OpenCodeError::Uncertain));
        if !owner.configures.begin(&configure.mutation_id, open) {
            return Err(OpenCodeError::Bounds);
        }
        let outcome = owner.session(binding)?.configure(&configure.setting);
        owner
            .configures
            .settle(&configure.mutation_id, (configure.clone(), outcome));
        drop(owner);
        outcome.map(|()| acknowledged(&configure.mutation_id))
    }

    fn close_session(
        &self,
        instance: &HarnessInstance,
        control: &HarnessControlRequest,
    ) -> Result<HarnessServiceResponseKind, OpenCodeError> {
        let binding = confirmed(&control.target)?;
        let entry = self.entry(instance, binding)?;
        let mut owner = entry.lock()?;
        if let Some((released, _)) = &owner.released {
            return if released == control {
                Ok(acknowledged(&control.mutation_id))
            } else {
                Err(OpenCodeError::Stale)
            };
        }
        let session = owner.session(binding)?;
        let reaped = session.reap_flag();
        session.close();
        owner.session = None;
        owner.released = Some((control.clone(), reaped));
        entry.released.store(true, Ordering::SeqCst);
        drop(owner);
        entry.end_queue();
        Ok(acknowledged(&control.mutation_id))
    }

    fn observe(
        &self,
        instance: &HarnessInstance,
        observe: &HarnessObserveRequest,
    ) -> Result<HarnessServiceResponseKind, OpenCodeError> {
        let binding = confirmed(&observe.target)?;
        let entry = self.entry(instance, binding)?;
        let mut owner = entry.lock()?;
        owner.session(binding)?;
        if observe.after != owner.next {
            // The answer to the last request was lost.
            return match &owner.previous {
                Some((after, page)) if *after == observe.after => {
                    Ok(HarnessServiceResponseKind::Observations {
                        response: page.clone(),
                    })
                }
                _ => Err(OpenCodeError::Uncertain),
            };
        }
        let session = owner.session(binding)?;
        if let Some(retention) = &observe.retention {
            session.apply_retention(retention)?;
        }
        let (observations, completeness) = session.observe(usize::from(observe.limit.min(32)))?;
        let mut page = HarnessObservationPage {
            approval_inputs: session.approval_inputs(&observations),
            native_calls: session.native_calls(),
            live: session.take_live(),
            retention: None,
            hydration_requests: Vec::new(),
            inventory_page: None,
            next_after: observe.after.clone(),
            completeness,
            status: session.status(),
            observations,
        };
        let transfers =
            !page.observations.is_empty() || page.completeness == HarnessCompleteness::Gap;
        if transfers {
            page.retention = Some(session.retention_page(&page.observations)?);
        }
        if !page.live.is_empty() {
            owner.last_live = Some(Instant::now());
        }
        if transfers {
            owner.page_number += 1;
            page.next_after = Some(format!(
                "opencode-page-{}-{}",
                binding.generation, owner.page_number
            ));
            let mut kept = page.clone();
            kept.live = Vec::new();
            // Offered again as long as they wait.
            kept.native_calls = Vec::new();
            owner.previous = Some((observe.after.clone(), kept));
            owner.next.clone_from(&page.next_after);
        }
        drop(owner);
        Ok(HarnessServiceResponseKind::Observations { response: page })
    }

    /// One step of a sign-in that the user does in a terminal.
    fn sign_in_step(
        &self,
        instance: &HarnessInstance,
        kind: &HarnessRequestKind,
        step: &HarnessAuthRequest,
        config: &Config,
    ) -> Result<HarnessServiceResponseKind, OpenCodeError> {
        if step.method_id != auth::NATIVE_LOGIN_METHOD || step.input.is_some() {
            return Err(OpenCodeError::Unsupported);
        }
        config.launch(instance, &instance.config_namespace)?;
        let flow = &step.flow_id;
        let mut state = self.lock()?;
        let known = state.terminal_flows.get(flow);
        if matches!(kind, HarnessRequestKind::AuthBegin { .. }) && known.is_none() {
            if state.terminal_flows.len() >= MAX_TERMINAL_FLOWS {
                return Err(OpenCodeError::Bounds);
            }
            state.terminal_flows.insert(flow.clone(), instance.clone());
        } else if known != Some(instance) {
            return Err(OpenCodeError::Stale);
        }
        let cancelled = matches!(kind, HarnessRequestKind::AuthCancel { .. });
        // The user may have signed in since the last look.
        state.offers.clear();
        drop(state);
        let readiness = if cancelled {
            AuthReadiness::Unknown
        } else {
            self.readiness(instance, config)?
        };
        let complete = cancelled || readiness == AuthReadiness::Ready;
        if complete {
            self.lock()?.terminal_flows.remove(flow);
        }
        Ok(HarnessServiceResponseKind::AuthStep {
            response: HarnessAuthStep {
                flow_id: flow.clone(),
                status: auth::status(instance, readiness),
                complete,
                interaction: (!complete).then(|| SensitiveAuthInteraction::NativeHandoff {
                    request_id: flow.clone(),
                }),
            },
        })
    }
}

impl PluginState {
    /// The conversation that `open` opens: the one that the same request made, or a new one.
    fn admit_open(
        &mut self,
        instance: &HarnessInstance,
        open: &HarnessOpenRequest,
        selection: Option<&HarnessModelSelection>,
    ) -> Result<Arc<Entry>, OpenCodeError> {
        if let Some(entry) = self.entries.get(&open.session_id) {
            // One that never opened can be tried again, also with corrected settings.
            let failed = entry.failed.load(Ordering::SeqCst);
            let same = entry.instance == *instance
                && entry.open == *open
                && entry.selection.as_ref() == selection;
            if same && !failed {
                return Ok(Arc::clone(entry));
            }
            let current = entry.open.generation;
            let next = open.generation > current || (failed && open.generation == current);
            if !entry.is_over() || !next {
                return Err(OpenCodeError::Stale);
            }
        }
        if self.entries.len() >= MAX_SESSIONS {
            self.entries.retain(|_, entry| !entry.is_over());
            if self.entries.len() >= MAX_SESSIONS {
                return Err(OpenCodeError::Bounds);
            }
        }
        let entry = Arc::new(Entry {
            instance: instance.clone(),
            open: open.clone(),
            selection: selection.cloned(),
            queue: self.prepare_tool_queue(open),
            failed: AtomicBool::new(false),
            released: AtomicBool::new(false),
            owner: Mutex::new(Owner {
                failure: OpenCodeError::Uncertain,
                session: None,
                page_number: 0,
                next: None,
                previous: None,
                interrupts: RetryMemory::new(MAX_REMEMBERED),
                configures: RetryMemory::new(MAX_REMEMBERED),
                released: None,
                last_live: None,
            }),
        });
        self.entries
            .insert(open.session_id.clone(), Arc::clone(&entry));
        Ok(entry)
    }

    /// The queue for the tools of `open`. The host may have bound it already.
    fn prepare_tool_queue(&mut self, open: &HarnessOpenRequest) -> Arc<Mutex<ToolQueue>> {
        if let Some(existing) = self.tool_queues.get(&open.session_id)
            && let Ok(mut queue) = existing.lock()
        {
            if queue
                .scope()
                .is_some_and(|scope| scope.generation == open.generation)
            {
                queue.set_advertisements(&open.bridged_tools);
                return Arc::clone(existing);
            }
            queue.shutdown();
        }
        let queue = Arc::new(Mutex::new(ToolQueue::with_advertisements(
            &open.bridged_tools,
        )));
        self.tool_queues
            .insert(open.session_id.clone(), Arc::clone(&queue));
        queue
    }

    fn handle_tool_queue(
        &mut self,
        request: ManagedToolQueueRequest,
    ) -> Option<ManagedToolQueueResponse> {
        use ManagedToolQueueRequest as Request;
        use ManagedToolQueueResponse as Response;
        let scope = request.scope().clone();
        if let Request::Bind { .. } = request {
            if !self.tool_queues.contains_key(&scope.session_id) {
                let entries = &self.entries;
                self.tool_queues.retain(|id, queue| {
                    entries.get(id).is_some_and(|entry| !entry.is_over())
                        || queue.lock().is_ok_and(|queue| queue.scope().is_some())
                });
                if self.tool_queues.len() >= MAX_TOOL_QUEUES {
                    return None;
                }
            }
            if !self.allows_scope(&scope) {
                return None;
            }
            let queue = self
                .tool_queues
                .entry(scope.session_id.clone())
                .or_default();
            let mut queue = queue.lock().ok()?;
            let bound = queue.scope() == Some(&scope) || queue.bind(scope);
            drop(queue);
            return bound.then_some(Response::Bound);
        }
        if !matches!(request, Request::Revoke { .. }) && !self.allows_scope(&scope) {
            return None;
        }
        let mut queue = self.tool_queues.get(&scope.session_id)?.lock().ok()?;
        match request {
            Request::Bind { .. } => None,
            Request::Drain { .. } => queue
                .drain(&scope)
                .map(|requests| Response::Requests { requests }),
            Request::Complete { response, .. } => queue
                .complete(&scope, response)
                .ok()
                .map(|()| Response::Completed),
            Request::Revoke { .. } => queue.revoke(&scope).then_some(Response::Revoked),
        }
    }

    /// Whether `scope` may use its session's queue: there is no conversation yet, or it is the
    /// running one.
    fn allows_scope(&self, scope: &ManagedToolQueueScope) -> bool {
        self.entries
            .get(&scope.session_id)
            .is_none_or(|entry| !entry.is_over() && entry.open.generation == scope.generation)
    }
}

fn acknowledged(mutation_id: &str) -> HarnessServiceResponseKind {
    HarnessServiceResponseKind::Acknowledged {
        mutation_id: mutation_id.to_owned(),
    }
}

const fn failure(error: OpenCodeError) -> HarnessFailure {
    match error {
        OpenCodeError::Stale => HarnessFailure::StaleGeneration,
        OpenCodeError::Unsupported => HarnessFailure::Unsupported,
        OpenCodeError::Busy => HarnessFailure::Conflict,
        OpenCodeError::Configuration | OpenCodeError::Bounds | OpenCodeError::Protocol => {
            HarnessFailure::InvalidRequest
        }
        OpenCodeError::Rejected => HarnessFailure::Policy,
        OpenCodeError::Disconnected => HarnessFailure::Unavailable,
        OpenCodeError::Uncertain => HarnessFailure::Uncertain,
    }
}

const fn confirmed(target: &HarnessSessionTarget) -> Result<&HarnessSessionBinding, OpenCodeError> {
    match target {
        HarnessSessionTarget::Confirmed { session: binding } => Ok(binding),
        HarnessSessionTarget::Prepared { .. } => Err(OpenCodeError::Unsupported),
    }
}

/// What this adapter can do with `OpenCode`.
#[must_use]
pub fn capabilities() -> HarnessCapabilities {
    let constrained = |constraint: &str| HarnessCapability {
        support: HarnessSupportLevel::Constrained,
        constraints: vec![constraint.to_owned()],
    };
    let unsupported = |reason: &str| HarnessCapability {
        support: HarnessSupportLevel::Unsupported,
        constraints: vec![reason.to_owned()],
    };
    HarnessCapabilities {
        model_switch: constrained(
            "From the next model call on; only models that OpenCode lists for the project",
        ),
        permission_mode: constrained(
            "From the next model call on; plan mode needs OpenCode's plan agent",
        ),
        resume: constrained(
            "The exact conversation in the same project, with the same or a newer OpenCode version. After a crash, OpenCode's own service may have gone on with the turn",
        ),
        steering: constrained("The named turn while it runs; read at the next model call"),
        approval: constrained(
            "One call at a time, also where OpenCode itself would not ask, unless a policy in the user's OpenCode configuration lifts the question. A project's own OpenCode configuration, whose plugins, MCP servers and formatters start without a question, is loaded only if the settings allow it",
        ),
        questions: constrained("Text and choices; other form fields are cancelled and reported"),
        assistance: unsupported("OpenCode has no request for help from a parent agent"),
        interrupt: constrained(
            "The running turn and its subagents; messages that were not delivered are withdrawn",
        ),
        authoritative_settlement: unsupported(
            "The end of a turn is observed; OpenCode does not confirm that everything has settled",
        ),
        background_continuation: constrained(
            "Subagents and the turns that OpenCode starts for their results, while its server runs",
        ),
        authentication: constrained(
            "In the user's terminal with opencode auth login; shared with the user's OpenCode unless the settings give Bcode its own database; not verified with the provider",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_harness_models::{HarnessAuthBinding, HarnessPreparedSession};
    use bcode_provider_auth_models::managed::AuthCustodyMode;

    pub fn instance() -> HarnessInstance {
        let data = "/home/user/.local/share/opencode";
        HarnessInstance {
            instance_id: "opencode".into(),
            plugin_id: PLUGIN_ID.into(),
            executable: "/bin/opencode".into(),
            config_namespace: data.into(),
            auth: HarnessAuthBinding {
                provider_id: AUTH_PROVIDER_ID.into(),
                profile: "native".into(),
                credential_namespace: data.into(),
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
    fn a_prepared_target_is_not_a_session() {
        let target = HarnessSessionTarget::Prepared {
            session: HarnessPreparedSession {
                open_id: "open".into(),
                session_id: "session".into(),
                instance_id: "instance".into(),
                generation: 1,
                native_version: "2.6.7".into(),
                requested_native_session_id: None,
            },
        };
        assert_eq!(confirmed(&target), Err(OpenCodeError::Unsupported));
    }

    #[test]
    fn one_open_request_makes_one_conversation_until_it_fails_or_ends() {
        let mut state = PluginState::default();
        let instance = instance();
        let first = state.admit_open(&instance, &open_request(1), None).unwrap();
        let again = state.admit_open(&instance, &open_request(1), None).unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        // Not while the first one runs.
        assert!(state.admit_open(&instance, &open_request(2), None).is_err());

        first.failed.store(true, Ordering::SeqCst);
        let retried = state.admit_open(&instance, &open_request(1), None).unwrap();
        assert!(!Arc::ptr_eq(&first, &retried));

        retried.released.store(true, Ordering::SeqCst);
        let closed = state.admit_open(&instance, &open_request(1), None).unwrap();
        assert!(closed.is_over(), "a closed conversation is not reopened");
        let later = state.admit_open(&instance, &open_request(2), None).unwrap();
        assert!(!later.is_over());
        assert!(state.admit_open(&instance, &open_request(1), None).is_err());
    }

    #[test]
    fn capabilities_fit_the_contract() {
        let response = HarnessServiceResponse {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: "request".into(),
            operation: HarnessOperation::Inspect,
            kind: HarnessServiceResponseKind::Inspection {
                response: HarnessInspection {
                    native_version: "2.6.7".into(),
                    executable_identity: "/bin/opencode".into(),
                    config_namespace: "/data/opencode".into(),
                    capabilities: capabilities(),
                },
            },
        };
        response.validate().unwrap();
    }
}

bcode_plugin_sdk::declared_plugin!(
    OpenCodeHarnessPlugin,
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
