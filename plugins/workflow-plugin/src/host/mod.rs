//! The engine as the daemon hosts it.
//!
//! [`WorkflowHost::start`] spawns one thread with its own Tokio runtime. After the start delay
//! (or as soon as a service call needs it) the thread opens the store, builds the engine from
//! the [`Registrations`](crate::registration::Registrations), and then until
//! [`WorkflowHost::stop`]:
//!
//! * drives runs with [`Engine::drive`], whose heartbeat renews every held run lease on its
//!   own schedule, independently of scheduling passes;
//! * supervises trigger bindings with [`Engine::run_triggers`];
//! * rediscovers the trigger roots periodically and rebinds their triggers when they change;
//! * runs the loopback webhook listener when the configuration enables it.
//!
//! What the registrations left out (disabled plugins, skipped contributions) is logged when the
//! engine starts and reported with every catalog as catalog-level diagnostics.
//!
//! Stopping releases every run and binding lease, so another daemon takes the runs over at
//! once instead of waiting for the leases to expire.
//!
//! Service calls reach the engine through [`WorkflowHost::call`] (blocking, for the plugin's
//! service threads) or [`WorkflowHost::call_async`]. Both run the operation on the host's
//! runtime.

pub mod approvals;
pub(crate) mod service;
pub mod snapshot;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bcode_workflow::catalog::{self, DiscoveryRequest};
use bcode_workflow::hash::content_hash;
use bcode_workflow::models::{
    Catalog, Diagnostic, DiscoveryRoot, OwnerId, RootKind, Template, WebhookDelivery,
};
use bcode_workflow::webhook::WebhookListener;
use bcode_workflow::{
    CelEvaluator, EmittedEvent, Engine, EngineConfig, ScriptRuntimes, SqliteStorage, Storage,
    TriggerError, TriggerKinds,
};
use bcode_workflow_plugin_models::error;
use bcode_workflow_ui_models::CatalogSnapshot;
use serde_json::Value;
use tokio::sync::{Notify, watch};

use crate::config::WorkflowConfig;
use crate::registration::Registrations;

pub use service::ServiceFailure;

/// How often the trigger roots are rediscovered.
const TRIGGER_REDISCOVERY: Duration = Duration::from_secs(30);

/// How long a service call waits for the engine to come up.
const READY_TIMEOUT: Duration = Duration::from_secs(30);

/// How long stopping waits for the host thread to release its leases.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// Where the store lives.
pub enum HostStorage {
    /// `workflows.db` in this directory.
    Directory(PathBuf),
    /// An already open store, for tests and embedding.
    Open(Arc<dyn Storage>),
}

impl std::fmt::Debug for HostStorage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Directory(path) => formatter.debug_tuple("Directory").field(path).finish(),
            Self::Open(_) => formatter.write_str("Open(..)"),
        }
    }
}

/// Builds the registrations once the host thread runs, on the host's runtime.
pub type RegistrationsFactory =
    Box<dyn FnOnce() -> futures::future::BoxFuture<'static, Registrations> + Send>;

/// When the engine starts without a service call asking for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Autostart {
    /// After the start delay.
    Always,
    /// After the start delay, once this process is the registered bcode daemon of its state
    /// directory. Other processes load every enabled plugin too (command-line tools answering
    /// one question, interactive logins); they host the engine only when a service call
    /// reaches them, so they never take over runs by accident.
    WhenDaemon,
    /// Only when a service call asks for it.
    Never,
}

/// How long [`Autostart::WhenDaemon`] keeps looking for this process's daemon record.
const DAEMON_RECORD_WAIT: Duration = Duration::from_secs(60);

/// Whether this process is a registered bcode daemon.
fn is_registered_daemon() -> bool {
    let pid = std::process::id();
    bcode_daemon_lifecycle::read_records(&bcode_config::default_state_dir())
        .into_iter()
        .any(|(_, record)| record.pid == Some(pid))
}

/// Everything a host is started with.
pub struct HostOptions {
    /// The plugin's configuration.
    pub config: WorkflowConfig,
    /// The store.
    pub storage: HostStorage,
    /// The engine's kinds, runtimes and triggers.
    pub registrations: RegistrationsFactory,
    /// This engine's lease identity; unique per live host.
    pub owner: OwnerId,
    /// The user configuration directory (`<config_dir>/workflows` is a discovery root).
    pub config_dir: Option<PathBuf>,
    /// The bcode state directory (`<state_dir>/workflows` is a discovery root).
    pub state_dir: Option<PathBuf>,
    /// When the engine starts on its own.
    pub autostart: Autostart,
}

impl std::fmt::Debug for HostOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostOptions")
            .field("config", &self.config)
            .field("storage", &self.storage)
            .field("owner", &self.owner)
            .finish_non_exhaustive()
    }
}

/// A lease identity unique to this process and host instance.
#[must_use]
pub fn process_owner() -> OwnerId {
    let instance = uuid::Uuid::new_v4().simple().to_string();
    OwnerId::from(format!(
        "bcode-{}-{}-{}",
        bcode_ipc::daemon_namespace(),
        std::process::id(),
        &instance[..8]
    ))
}

/// The running engine and what the service needs beside it.
pub(crate) struct Hosted {
    pub(crate) engine: Engine,
    pub(crate) runtime: tokio::runtime::Handle,
    pub(crate) config: WorkflowConfig,
    pub(crate) runtimes: ScriptRuntimes,
    pub(crate) triggers: Arc<TriggerKinds>,
    /// Templates contributed by enabled plugins, cataloged after every root.
    pub(crate) templates: Vec<Template>,
    /// What the registrations left out, and why.
    pub(crate) registration_diagnostics: Vec<Diagnostic>,
    /// The daemon's plugins, for read-only questions to their owners.
    pub(crate) plugin_services: Option<Arc<dyn bcode_workflow::PluginServices>>,
    pub(crate) config_dir: Option<PathBuf>,
    pub(crate) state_dir: Option<PathBuf>,
}

impl Hosted {
    /// The discovery roots seen from `workspace`.
    pub(crate) fn roots(&self, workspace: Option<&Path>) -> Vec<DiscoveryRoot> {
        catalog::standard_roots(
            workspace,
            &self.config.repositories,
            self.config_dir.as_deref(),
            self.state_dir.as_deref(),
        )
    }

    /// The roots whose triggers this host binds: every standard root without a workspace,
    /// plus the configured trigger workspaces' own roots.
    fn trigger_roots(&self) -> Vec<DiscoveryRoot> {
        let mut roots = self.roots(None);
        for workspace in &self.config.trigger_workspaces {
            roots.push(DiscoveryRoot {
                path: workspace
                    .join(".bcode")
                    .join("workflows")
                    .to_string_lossy()
                    .into_owned(),
                kind: RootKind::WorkspaceBcode,
                tier: 0,
            });
            roots.push(DiscoveryRoot {
                path: workspace.join("workflows").to_string_lossy().into_owned(),
                kind: RootKind::Workspace,
                tier: 1,
            });
        }
        roots
    }

    /// Discover the catalog over `roots`, off the runtime's worker threads.
    pub(crate) async fn discover(&self, roots: Vec<DiscoveryRoot>) -> CatalogSnapshot {
        let request = DiscoveryRequest {
            roots: roots.clone(),
            triggers: Some(Arc::clone(&self.triggers)),
            scripts: self.runtimes.clone(),
            templates: self.templates.clone(),
            ..DiscoveryRequest::default()
        };
        let mut catalog = tokio::task::spawn_blocking(move || {
            catalog::discover(&request, &CelEvaluator::default())
        })
        .await
        .unwrap_or_else(|_| Catalog::default());
        catalog
            .diagnostics
            .extend(self.registration_diagnostics.iter().cloned());
        CatalogSnapshot::new(catalog).with_roots(roots)
    }

    /// Bind the trigger roots' triggers whenever their catalog changes, until `shutdown`.
    async fn bind_triggers(&self, shutdown: impl std::future::Future<Output = ()>) {
        let mut shutdown = std::pin::pin!(shutdown);
        let mut bound = None;
        loop {
            let snapshot = self.discover(self.trigger_roots()).await;
            let revision =
                content_hash(&serde_json::to_value(&snapshot.catalog).unwrap_or(Value::Null));
            if bound.as_ref() != Some(&revision) {
                match self
                    .engine
                    .bind_catalog_triggers(&snapshot.catalog, &self.config.bindings)
                    .await
                {
                    Ok(diagnostics) => {
                        for diagnostic in diagnostics {
                            tracing::debug!(?diagnostic, "workflow: trigger binding diagnostic");
                        }
                        bound = Some(revision);
                    }
                    Err(error) => tracing::warn!(%error, "workflow: cannot bind triggers"),
                }
            }
            tokio::select! {
                () = &mut shutdown => return,
                () = tokio::time::sleep(TRIGGER_REDISCOVERY) => {}
            }
        }
    }
}

/// An external event source's way into the hosted engine: signals and webhooks.
///
/// The opt-in loopback webhook listener holds one of these. It verifies a delivery's token
/// itself and passes the result as [`WebhookDelivery::token_verified`]; the engine admits
/// each event exactly once per binding.
#[derive(Clone)]
pub struct Ingress {
    engine: Engine,
}

impl std::fmt::Debug for Ingress {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Ingress").finish_non_exhaustive()
    }
}

impl Ingress {
    /// Emit a named event to the `signal` bindings `target` names.
    ///
    /// # Errors
    ///
    /// * As [`Engine::emit_trigger_event`].
    pub async fn emit_signal(
        &self,
        target: &str,
        event_id: &str,
        payload: Value,
    ) -> Result<Vec<EmittedEvent>, TriggerError> {
        self.engine
            .emit_trigger_event(target, event_id, payload)
            .await
    }

    /// Deliver a webhook to the bindings `target` names that accept webhooks.
    ///
    /// # Errors
    ///
    /// * As [`Engine::emit_webhook`].
    pub async fn emit_webhook(
        &self,
        target: &str,
        delivery: WebhookDelivery,
    ) -> Result<Vec<EmittedEvent>, TriggerError> {
        self.engine.emit_webhook(target, delivery).await
    }
}

enum State {
    Starting,
    Running(Arc<Hosted>),
    Failed(String),
    Stopped,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    start_now: Notify,
    stop: watch::Sender<bool>,
    webhook_addr: Mutex<Option<std::net::SocketAddr>>,
}

impl Shared {
    fn set(&self, state: State) {
        *self.state.lock().unwrap_or_else(PoisonError::into_inner) = state;
        self.changed.notify_all();
    }

    fn current(&self) -> Result<Option<Arc<Hosted>>, ServiceFailure> {
        match &*self.state.lock().unwrap_or_else(PoisonError::into_inner) {
            State::Starting => Ok(None),
            State::Running(hosted) => Ok(Some(Arc::clone(hosted))),
            State::Failed(reason) => Err(ServiceFailure::new(
                error::UNAVAILABLE,
                format!("the workflow engine did not start: {reason}"),
            )),
            State::Stopped => Err(ServiceFailure::new(
                error::UNAVAILABLE,
                "the workflow engine has stopped",
            )),
        }
    }
}

/// The hosted engine's thread. Dropping it stops the engine.
pub struct WorkflowHost {
    shared: Arc<Shared>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl std::fmt::Debug for WorkflowHost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkflowHost")
            .finish_non_exhaustive()
    }
}

impl WorkflowHost {
    /// Start the host thread. The engine comes up after the configured start delay, or at
    /// once when a call needs it.
    ///
    /// # Errors
    ///
    /// * When the thread cannot be spawned.
    pub fn start(options: HostOptions) -> Result<Self, String> {
        let (stop, _) = watch::channel(false);
        let shared = Arc::new(Shared {
            state: Mutex::new(State::Starting),
            changed: Condvar::new(),
            start_now: Notify::new(),
            stop,
            webhook_addr: Mutex::new(None),
        });
        let thread = std::thread::Builder::new()
            .name("bcode-workflow-engine".into())
            .spawn({
                let shared = Arc::clone(&shared);
                move || host_thread(&shared, options)
            })
            .map_err(|error| error.to_string())?;
        Ok(Self {
            shared,
            thread: Mutex::new(Some(thread)),
        })
    }

    /// The running engine, starting it now if it is still waiting. Blocks the calling thread
    /// until the engine is up.
    fn hosted_blocking(&self) -> Result<Arc<Hosted>, ServiceFailure> {
        self.shared.start_now.notify_one();
        let deadline = Instant::now() + READY_TIMEOUT;
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        loop {
            if !matches!(*state, State::Starting) {
                drop(state);
                return self.shared.current()?.ok_or_else(|| {
                    ServiceFailure::new(error::UNAVAILABLE, "the workflow engine is starting")
                });
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(ServiceFailure::new(
                    error::UNAVAILABLE,
                    "the workflow engine is still starting",
                ));
            }
            state = self
                .shared
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// The running engine, starting it now if it is still waiting.
    async fn hosted(&self) -> Result<Arc<Hosted>, ServiceFailure> {
        self.shared.start_now.notify_one();
        let deadline = Instant::now() + READY_TIMEOUT;
        loop {
            if let Some(hosted) = self.shared.current()? {
                return Ok(hosted);
            }
            if Instant::now() >= deadline {
                return Err(ServiceFailure::new(
                    error::UNAVAILABLE,
                    "the workflow engine is still starting",
                ));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Run service `operation` with its checked request frame `payload`, blocking the calling
    /// thread, and answer its checked response frame. Call it from a thread that is not driving
    /// an async runtime.
    ///
    /// # Errors
    ///
    /// * [`ServiceFailure`] with a code from [`bcode_workflow_plugin_models::error`].
    pub fn call(&self, operation: &str, payload: &[u8]) -> Result<Vec<u8>, ServiceFailure> {
        let hosted = self.hosted_blocking()?;
        let task = hosted.runtime.spawn(service::dispatch(
            Arc::clone(&hosted),
            operation.to_owned(),
            payload.to_vec(),
        ));
        futures::executor::block_on(task)
            .map_err(|join| ServiceFailure::new(error::FAILED, join.to_string()))?
    }

    /// Call `E` with `request`, blocking the calling thread, through its checked frames. Call
    /// it from a thread that is not driving an async runtime.
    ///
    /// # Errors
    ///
    /// * As [`Self::call`], and `invalid_request` or `invalid_response` for a frame `E` does not
    ///   describe.
    pub fn call_endpoint<E: bcode_workflow::models::contract::TypedServiceEndpoint>(
        &self,
        request: &E::Request,
    ) -> Result<E::Response, ServiceFailure> {
        let payload = bcode_plugin_sdk::endpoint_request_payload::<E>(request)
            .map_err(|failure| ServiceFailure::new(error::INVALID_REQUEST, failure.to_string()))?;
        let response = self.call(E::OPERATION.as_str(), &payload)?;
        bcode_plugin_sdk::decode_endpoint_response_payload::<E>(&response)
            .map_err(|failure| ServiceFailure::new("invalid_response", failure.to_string()))
    }

    /// Run `future` on the engine's runtime, blocking the calling thread until it finishes.
    /// Call it from a thread that is not driving an async runtime.
    ///
    /// # Errors
    ///
    /// * [`ServiceFailure`] when the engine is unavailable or the task fails.
    pub fn run_blocking<T: Send + 'static>(
        &self,
        future: impl std::future::Future<Output = T> + Send + 'static,
    ) -> Result<T, ServiceFailure> {
        let hosted = self.hosted_blocking()?;
        futures::executor::block_on(hosted.runtime.spawn(future))
            .map_err(|join| ServiceFailure::new(error::FAILED, join.to_string()))
    }

    /// Run service `operation` with its checked request frame `payload`.
    ///
    /// # Errors
    ///
    /// * As [`Self::call`].
    pub async fn call_async(
        &self,
        operation: &str,
        payload: &[u8],
    ) -> Result<Vec<u8>, ServiceFailure> {
        let hosted = self.hosted().await?;
        let task = hosted.runtime.spawn(service::dispatch(
            Arc::clone(&hosted),
            operation.to_owned(),
            payload.to_vec(),
        ));
        task.await
            .map_err(|join| ServiceFailure::new(error::FAILED, join.to_string()))?
    }

    /// Run agent tool `call`, blocking the calling thread until it answers or `cancellation`
    /// is requested. Call it from a thread that is not driving an async runtime.
    #[must_use]
    pub fn call_tool(
        &self,
        call: crate::tools::ToolCall,
        cancellation: bcode_plugin_sdk::ServiceCancellation,
    ) -> bcode_tool::ToolInvocationResponse {
        let hosted = match self.hosted_blocking() {
            Ok(hosted) => hosted,
            Err(failure) => return crate::tools::failure(failure.message),
        };
        let runtime = hosted.runtime.clone();
        let task = runtime.spawn(async move { crate::tools::run(&hosted, call).await });
        let abort = task.abort_handle();
        let cancelled = async move {
            while !cancellation.is_cancelled() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        let answer = runtime.spawn(async move {
            tokio::select! {
                result = task => result.unwrap_or_else(|join| crate::tools::failure(join.to_string())),
                () = cancelled => {
                    abort.abort();
                    crate::tools::failure("cancelled")
                }
            }
        });
        futures::executor::block_on(answer)
            .unwrap_or_else(|join| crate::tools::failure(join.to_string()))
    }

    /// The running engine's ingress for external events; `None` until it is up.
    #[must_use]
    pub fn ingress(&self) -> Option<Ingress> {
        self.shared.current().ok().flatten().map(|hosted| Ingress {
            engine: hosted.engine.clone(),
        })
    }

    /// The address the webhook listener is bound to; `None` until the engine is up, or when the
    /// listener is off or failed to start.
    #[must_use]
    pub fn webhook_addr(&self) -> Option<std::net::SocketAddr> {
        *self
            .shared
            .webhook_addr
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The running engine, for embedding and tests; `None` until it is up.
    #[must_use]
    pub fn engine(&self) -> Option<Engine> {
        self.shared
            .current()
            .ok()
            .flatten()
            .map(|hosted| hosted.engine.clone())
    }

    /// Stop driving runs and triggers, release every lease and wait (bounded) for the thread.
    /// Later calls answer [`unavailable`](bcode_workflow_plugin_models::error::UNAVAILABLE).
    pub fn stop(&self) {
        self.shared.stop.send_replace(true);
        self.shared.start_now.notify_one();
        let thread = self
            .thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(thread) = thread {
            let deadline = Instant::now() + STOP_TIMEOUT;
            while !thread.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            if thread.is_finished() {
                let _ = thread.join();
            } else {
                tracing::warn!("workflow: the engine did not stop in time");
            }
        }
    }
}

impl Drop for WorkflowHost {
    fn drop(&mut self) {
        self.stop();
    }
}

fn host_thread(shared: &Arc<Shared>, options: HostOptions) {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("bcode-workflow")
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            shared.set(State::Failed(error.to_string()));
            return;
        }
    };
    runtime.block_on(run_host(Arc::clone(shared), options));
    shared.set(State::Stopped);
    runtime.shutdown_timeout(Duration::from_secs(1));
}

fn shutdown_signal(shared: &Shared) -> impl std::future::Future<Output = ()> + use<> {
    let mut stop = shared.stop.subscribe();
    async move {
        let _ = stop.wait_for(|stopped| *stopped).await;
    }
}

/// Wait until the engine should start; false when the host stops first.
async fn await_start(shared: &Shared, start_delay_ms: u64, autostart: Autostart) -> bool {
    let autostart = async {
        tokio::time::sleep(Duration::from_millis(start_delay_ms)).await;
        match autostart {
            Autostart::Always => {}
            Autostart::Never => std::future::pending().await,
            Autostart::WhenDaemon => {
                let deadline = Instant::now() + DAEMON_RECORD_WAIT;
                while !tokio::task::spawn_blocking(is_registered_daemon)
                    .await
                    .unwrap_or(false)
                {
                    if Instant::now() >= deadline {
                        std::future::pending::<()>().await;
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        }
    };
    tokio::select! {
        () = autostart => {}
        () = shared.start_now.notified() => {}
        () = shutdown_signal(shared) => return false,
    }
    !*shared.stop.borrow()
}

async fn run_host(shared: Arc<Shared>, options: HostOptions) {
    if !await_start(&shared, options.config.start_delay_ms, options.autostart).await {
        return;
    }
    let storage: Arc<dyn Storage> = match options.storage {
        HostStorage::Open(storage) => storage,
        HostStorage::Directory(directory) => {
            let opened = async {
                std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
                SqliteStorage::open(&directory.join("workflows.db"))
                    .await
                    .map_err(|error| error.to_string())
            }
            .await;
            match opened {
                Ok(storage) => Arc::new(storage),
                Err(error) => {
                    tracing::warn!(%error, "workflow: cannot open the workflow store");
                    shared.set(State::Failed(error));
                    return;
                }
            }
        }
    };
    let registrations = (options.registrations)().await;
    let templates = registrations.templates().to_vec();
    let plugin_services = registrations.services();
    let (registry, runtimes, triggers, registration_diagnostics) = registrations.into_parts();
    for diagnostic in &registration_diagnostics {
        tracing::warn!(
            code = %diagnostic.code,
            message = %diagnostic.message,
            "workflow: registration diagnostic"
        );
    }
    let mut engine_config = EngineConfig::new(options.owner);
    engine_config.lease_ttl_ms = options.config.lease_ttl_ms.max(1);
    let engine = Engine::builder(storage, engine_config)
        .registry(registry)
        .triggers(triggers.clone())
        .build();
    let hosted = Arc::new(Hosted {
        engine: engine.clone(),
        runtime: tokio::runtime::Handle::current(),
        config: options.config,
        runtimes,
        triggers: Arc::new(triggers),
        templates,
        registration_diagnostics,
        plugin_services,
        config_dir: options.config_dir,
        state_dir: options.state_dir,
    });
    let webhook = match WebhookListener::start(engine.clone(), &hosted.config.webhook).await {
        Ok(listener) => listener,
        Err(error) => {
            tracing::warn!(%error, "workflow: webhook listener not started");
            None
        }
    };
    *shared
        .webhook_addr
        .lock()
        .unwrap_or_else(PoisonError::into_inner) =
        webhook.as_ref().map(WebhookListener::local_addr);
    shared.set(State::Running(Arc::clone(&hosted)));
    tracing::debug!("workflow: engine started");
    let drive = async {
        while let Err(error) = engine.drive(shutdown_signal(&shared)).await {
            tracing::warn!(%error, "workflow: driving runs failed; restarting");
            if pause_or_stop(&shared).await {
                break;
            }
        }
    };
    let supervise = async {
        while let Err(error) = engine.run_triggers(shutdown_signal(&shared)).await {
            tracing::warn!(%error, "workflow: supervising triggers failed; restarting");
            if pause_or_stop(&shared).await {
                break;
            }
        }
    };
    tokio::join!(
        drive,
        supervise,
        hosted.bind_triggers(shutdown_signal(&shared))
    );
    if let Some(webhook) = webhook {
        webhook.stop().await;
    }
    *shared
        .webhook_addr
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = None;
    tracing::debug!("workflow: engine stopped");
}

/// Wait before restarting a failed loop; true when the host is stopping instead.
async fn pause_or_stop(shared: &Shared) -> bool {
    tokio::select! {
        () = tokio::time::sleep(Duration::from_secs(1)) => *shared.stop.borrow(),
        () = shutdown_signal(shared) => true,
    }
}

/// The workflow service answered in this process, for embedding the host without a daemon
/// and for tests: a [`WorkflowService`](bcode_workflow_ui_client::WorkflowService) over a
/// [`WorkflowHost`].
#[derive(Debug, Clone)]
pub struct InProcessService {
    host: Arc<WorkflowHost>,
}

impl InProcessService {
    /// Answer calls with `host`.
    #[must_use]
    pub const fn new(host: Arc<WorkflowHost>) -> Self {
        Self { host }
    }
}

#[async_trait::async_trait]
impl bcode_workflow_ui_client::WorkflowService for InProcessService {
    async fn call(
        &self,
        operation: &str,
        payload: Vec<u8>,
    ) -> Result<Vec<u8>, bcode_workflow_ui::HostError> {
        self.host
            .call_async(operation, &payload)
            .await
            .map_err(|failure| {
                bcode_workflow_ui_client::service_error(&failure.code, failure.message)
            })
    }
}
