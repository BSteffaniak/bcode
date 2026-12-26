#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! The workflow UI and command line over the daemon's workflow service.
//!
//! The workflow plugin hosts the engine in the daemon and serves it as `workflow/v1` (its BPDL
//! contract is generated into `bcode_workflow_plugin_models::contract`). This crate is the
//! client side:
//!
//! * [`WorkflowService`]: one call of the service; [`DaemonService`] makes it through a
//!   [`BcodeClient`], and tests or embedders can answer it in process;
//! * [`WorkflowClient`]: typed methods for every operation;
//! * [`ServiceHost`]: a [`WorkflowUiHost`] and [`WorkflowCliHost`] over a client, which is what
//!   `/workflows`, `bcode workflows` and `bcode-workflows` run the UI and the command line
//!   with;
//! * [`person`]: the requests a blocked agent step waits on, and deciding its permissions
//!   through their owner, as the inbox does;
//! * [`appearance`]: bcode's configured appearance, for the hosts that draw on a terminal of
//!   their own ([`ServiceHost::with_bcode_appearance`]).
//!
//! # Feeds
//!
//! Each subscription runs a task that long-polls the matching watch operation and sends every
//! new snapshot. When a call fails the feed reports [`FeedState::Disconnected`], retries with
//! backoff, reports [`FeedState::Resynchronizing`] once the service answers again, and then
//! sends a fresh snapshot. A rejected call is not retried: the feed reports
//! [`FeedState::Disconnected`] and ends. Dropping the feed ends the task at its next poll.

pub mod appearance;
pub mod person;

use bcode_workflow_plugin_models::approvals::{ApprovalPreview, PreviewApprovalsRequest};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use bcode_client::BcodeClient;
use bcode_workflow_plugin_models::contract::client as endpoint;
use bcode_workflow_plugin_models::workflow::contract::TypedServiceEndpoint;
use bcode_workflow_plugin_models::{
    AbortRequest, CatalogRequest, CatalogResponse, DetachRequest, EditPlanRequest,
    EmitTriggerEventRequest, EmitTriggerEventResponse, InspectRunRequest, ListRunsRequest,
    MAX_WATCH_WAIT_MS, RetryRequest, RetryResponse, RunListResponse, SaveDefinitionRequest,
    SaveDefinitionResponse, SessionGlanceRequest, SignalRequest, SignalResponse, StartRunRequest,
    StartRunResponse, ValidateRequest, ValidateResponse, WORKFLOW_PLUGIN_ID, WatchCatalogRequest,
    WatchCatalogResponse, WatchRunRequest, WatchRunResponse, WatchRunsRequest, WatchRunsResponse,
    contract, error,
};
use bcode_workflow_ui::models::{
    Diagnostic, PlanEdit, RunId, SignalDelivery, Timestamp, TriggerStatus, Workflow,
};
use bcode_workflow_ui::ui_models::{
    AbortTarget, CatalogSnapshot, FeedState, PersonRequest, RetryTarget, RunList, RunSnapshot,
    SessionGlance, SignalTarget, StartRun,
};
use bcode_workflow_ui::{
    ComponentTheme, Feed, FeedEvent, HostError, HostFuture, HostTask, Redraw, WorkflowUiHost,
};
use bcode_workflow_ui_cli::{EmittedBinding, EmittedSignal, WorkflowCliHost};
use tokio::sync::mpsc;

/// How long a feed's watch call asks the service to wait for a change after the caller's
/// cursor.
pub const WATCH_WAIT_MS: u64 = 5_000;

/// Snapshots a feed buffers before the UI drains them.
const FEED_CAPACITY: usize = 16;

/// Longest delay between reconnection attempts.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(5);

/// One call of the workflow service (`workflow/v1`): an operation with its checked request
/// frame, answered with its checked response frame.
#[async_trait]
pub trait WorkflowService: Send + Sync + 'static {
    /// Make the call.
    ///
    /// # Errors
    ///
    /// * [`HostError`]: code [`bcode_workflow_ui::HOST_ERROR_REJECTED`] for requests the
    ///   service refused (invalid, unknown targets, not the run's owner), otherwise the
    ///   service's own code or [`bcode_workflow_ui::HOST_ERROR_FAILED`].
    async fn call(&self, operation: &str, payload: Vec<u8>) -> Result<Vec<u8>, HostError>;
}

/// Map a service error code to a [`HostError`]: refusals become rejections, so the command
/// line reports them as usage errors.
#[must_use]
pub fn service_error(code: &str, message: impl Into<String>) -> HostError {
    match code {
        error::REJECTED | error::NOT_FOUND | error::INVALID_REQUEST | error::NOT_OWNER => {
            HostError::rejected(message)
        }
        other => HostError {
            code: other.to_owned(),
            message: message.into(),
        },
    }
}

/// This process's model selection as a recipe a run can act with after this process exits.
///
/// With `offer_on_terminal` it first offers to save an environment-variable credential; see
/// [`LaunchSelection::ClientOnTerminal`] for what that runs and changes.
///
/// # Errors
///
/// * [`HostError`] (rejected) when the selection cannot be read or recorded; the message
///   says why.
pub async fn client_execution_recipe(
    offer_on_terminal: bool,
) -> Result<bcode_session_models::SubmissionExecutionDescriptor, HostError> {
    let captured = tokio::task::spawn_blocking(move || {
        if offer_on_terminal {
            bcode_client::execution_recipe::current_offering_to_save()
        } else {
            bcode_client::execution_recipe::current()
        }
    })
    .await
    .map_err(|error| HostError::rejected(format!("the model selection was not read: {error}")))?;
    captured.map_err(|error| {
        HostError::rejected(format!(
            "runs act with this client's model selection, but {error}"
        ))
    })
}

/// [`WorkflowService`] through the daemon's plugin service routing.
#[derive(Debug, Clone)]
pub struct DaemonService {
    client: BcodeClient,
}

impl DaemonService {
    /// Call the daemon `client` talks to. The client's request timeout is replaced with one
    /// 20 seconds longer than the longest watch wait, so a watch does not time out while the
    /// service is still waiting.
    #[must_use]
    pub const fn new(client: BcodeClient) -> Self {
        Self {
            client: client.with_request_timeout(Duration::from_millis(MAX_WATCH_WAIT_MS + 20_000)),
        }
    }

    /// Call this process's default daemon.
    #[must_use]
    pub fn default_endpoint() -> Self {
        Self::new(BcodeClient::default_endpoint())
    }
}

#[async_trait]
impl WorkflowService for DaemonService {
    async fn call(&self, operation: &str, payload: Vec<u8>) -> Result<Vec<u8>, HostError> {
        let response = self
            .client
            .invoke_plugin_service(
                WORKFLOW_PLUGIN_ID.to_owned(),
                contract::INTERFACE_ID.as_str().to_owned(),
                operation.to_owned(),
                payload,
            )
            .await
            .map_err(|failure| HostError::failed(failure.to_string()))?;
        match response.error {
            Some(failure) => Err(service_error(&failure.code, failure.message)),
            None => Ok(response.payload),
        }
    }
}

/// Typed access to every workflow service operation.
///
/// Besides the failures of [`WorkflowService::call`], an operation fails with
/// [`bcode_workflow_ui::HOST_ERROR_FAILED`] when its request cannot be encoded or its
/// response cannot be read.
#[derive(Clone)]
pub struct WorkflowClient {
    service: Arc<dyn WorkflowService>,
}

impl std::fmt::Debug for WorkflowClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkflowClient")
            .finish_non_exhaustive()
    }
}

impl WorkflowClient {
    /// A client over `service`.
    #[must_use]
    pub fn new(service: Arc<dyn WorkflowService>) -> Self {
        Self { service }
    }

    /// A client of this process's default daemon.
    #[must_use]
    pub fn daemon() -> Self {
        Self::new(Arc::new(DaemonService::default_endpoint()))
    }

    async fn call<E: TypedServiceEndpoint>(
        &self,
        request: &E::Request,
    ) -> Result<E::Response, HostError>
    where
        E::Request: Sync,
    {
        let operation_id = E::OPERATION;
        let operation = operation_id.as_str();
        let payload = bcode_plugin_sdk::endpoint_request_payload::<E>(request)
            .map_err(|failure| HostError::failed(format!("unencodable {operation}: {failure}")))?;
        let response = self.service.call(operation, payload).await?;
        bcode_plugin_sdk::decode_endpoint_response_payload::<E>(&response).map_err(|failure| {
            HostError::failed(format!("unreadable {operation} response: {failure}"))
        })
    }

    /// The catalog seen from `workspace`.
    ///
    /// # Errors
    ///
    /// * [`HostError`] as [`WorkflowService::call`].
    pub async fn catalog(&self, request: &CatalogRequest) -> Result<CatalogResponse, HostError> {
        self.call::<endpoint::CatalogEndpoint>(&endpoint::CatalogRequest {
            request: request.clone(),
        })
        .await
    }

    /// Wait for the catalog to change.
    ///
    /// # Errors
    ///
    /// * [`HostError`] as [`WorkflowService::call`].
    pub async fn watch_catalog(
        &self,
        request: &WatchCatalogRequest,
    ) -> Result<WatchCatalogResponse, HostError> {
        self.call::<endpoint::WatchCatalogEndpoint>(&endpoint::WatchCatalogRequest {
            request: request.clone(),
        })
        .await
    }

    /// Validate a definition file.
    ///
    /// # Errors
    ///
    /// * [`HostError`] as [`WorkflowService::call`].
    pub async fn validate(&self, request: &ValidateRequest) -> Result<ValidateResponse, HostError> {
        self.call::<endpoint::ValidateEndpoint>(&endpoint::ValidateRequest {
            request: request.clone(),
        })
        .await
    }

    /// Write a definition, replacing the file if it exists.
    ///
    /// # Errors
    ///
    /// * [`HostError`] as [`WorkflowService::call`].
    pub async fn save_definition(
        &self,
        request: &SaveDefinitionRequest,
    ) -> Result<SaveDefinitionResponse, HostError> {
        self.call::<endpoint::SaveDefinitionEndpoint>(&endpoint::SaveDefinitionRequest {
            request: request.clone(),
        })
        .await
    }

    /// Start a run.
    ///
    /// # Errors
    ///
    /// * [`HostError`] as [`WorkflowService::call`].
    pub async fn start(&self, request: &StartRunRequest) -> Result<StartRunResponse, HostError> {
        self.call::<endpoint::StartRunEndpoint>(&endpoint::StartRunRequest {
            request: request.clone(),
        })
        .await
    }

    /// What the agents of the run a start would launch will likely ask about.
    ///
    /// Starts nothing, but stores the definition as a start does.
    ///
    /// # Errors
    ///
    /// * [`HostError`] as [`WorkflowService::call`].
    pub async fn preview_approvals(
        &self,
        request: &PreviewApprovalsRequest,
    ) -> Result<ApprovalPreview, HostError> {
        self.call::<endpoint::PreviewApprovalsEndpoint>(&endpoint::PreviewApprovalsRequest {
            request: request.clone(),
        })
        .await
    }

    /// Read a run.
    ///
    /// # Errors
    ///
    /// * [`HostError`] as [`WorkflowService::call`].
    pub async fn inspect(&self, run: &RunId) -> Result<RunSnapshot, HostError> {
        self.call::<endpoint::InspectRunEndpoint>(&endpoint::InspectRunRequest {
            request: InspectRunRequest { run: run.clone() },
        })
        .await
    }

    /// Wait for a run's next commits.
    ///
    /// # Errors
    ///
    /// * [`HostError`] as [`WorkflowService::call`].
    pub async fn watch_run(
        &self,
        request: &WatchRunRequest,
    ) -> Result<WatchRunResponse, HostError> {
        self.call::<endpoint::WatchRunEndpoint>(&endpoint::WatchRunRequest {
            request: request.clone(),
        })
        .await
    }

    /// List runs.
    ///
    /// # Errors
    ///
    /// * [`HostError`] as [`WorkflowService::call`].
    pub async fn list_runs(&self, request: &ListRunsRequest) -> Result<RunListResponse, HostError> {
        self.call::<endpoint::ListRunsEndpoint>(&endpoint::ListRunsRequest {
            request: request.clone(),
        })
        .await
    }

    /// Wait for the run list to change.
    ///
    /// # Errors
    ///
    /// * [`HostError`] as [`WorkflowService::call`].
    pub async fn watch_runs(
        &self,
        request: &WatchRunsRequest,
    ) -> Result<WatchRunsResponse, HostError> {
        self.call::<endpoint::WatchRunsEndpoint>(&endpoint::WatchRunsRequest {
            request: request.clone(),
        })
        .await
    }

    /// Request an abort.
    ///
    /// # Errors
    ///
    /// * [`HostError`] as [`WorkflowService::call`].
    pub async fn abort(&self, request: &AbortRequest) -> Result<(), HostError> {
        self.call::<endpoint::AbortEndpoint>(&endpoint::AbortRequest {
            request: request.clone(),
        })
        .await
    }

    /// Deliver a signal.
    ///
    /// # Errors
    ///
    /// * [`HostError`] as [`WorkflowService::call`].
    pub async fn signal(&self, request: &SignalRequest) -> Result<SignalResponse, HostError> {
        self.call::<endpoint::SignalEndpoint>(&endpoint::SignalRequest {
            request: request.clone(),
        })
        .await
    }

    /// Retry a run or task in a new run.
    ///
    /// The new run repeats the whole definition with the same input, even for a task target,
    /// and has no pre-approved tools.
    ///
    /// # Errors
    ///
    /// * [`HostError`] as [`WorkflowService::call`].
    pub async fn retry(&self, request: &RetryRequest) -> Result<RetryResponse, HostError> {
        self.call::<endpoint::RetryEndpoint>(&endpoint::RetryRequest {
            request: request.clone(),
        })
        .await
    }

    /// Detach a run from its session.
    ///
    /// # Errors
    ///
    /// * [`HostError`] as [`WorkflowService::call`].
    pub async fn detach(&self, run: &RunId) -> Result<(), HostError> {
        self.call::<endpoint::DetachEndpoint>(&endpoint::DetachRequest {
            request: DetachRequest { run: run.clone() },
        })
        .await
    }

    /// Glance at an agent step's session.
    ///
    /// # Errors
    ///
    /// * [`HostError`] as [`WorkflowService::call`].
    pub async fn session_glance(&self, session: &str) -> Result<SessionGlance, HostError> {
        self.call::<endpoint::SessionGlanceEndpoint>(&endpoint::SessionGlanceRequest {
            request: SessionGlanceRequest {
                session: session.to_owned(),
            },
        })
        .await
    }

    /// Edit a run's plan.
    ///
    /// # Errors
    ///
    /// * [`HostError`] as [`WorkflowService::call`].
    pub async fn edit_plan(&self, run: &RunId, edit: PlanEdit) -> Result<(), HostError> {
        self.call::<endpoint::EditPlanEndpoint>(&endpoint::EditPlanRequest {
            request: EditPlanRequest {
                run: run.clone(),
                edit,
            },
        })
        .await
    }

    /// Trigger binding statuses.
    ///
    /// # Errors
    ///
    /// * [`HostError`] as [`WorkflowService::call`].
    pub async fn trigger_status(&self) -> Result<Vec<TriggerStatus>, HostError> {
        self.call::<endpoint::TriggerStatusEndpoint>(&())
            .await
            .map(|response| response.bindings)
    }

    /// Emit a named event to `signal` triggers.
    ///
    /// # Errors
    ///
    /// * [`HostError`] as [`WorkflowService::call`].
    pub async fn emit_trigger_event(
        &self,
        request: &EmitTriggerEventRequest,
    ) -> Result<EmitTriggerEventResponse, HostError> {
        self.call::<endpoint::EmitTriggerEventEndpoint>(&endpoint::EmitTriggerEventRequest {
            request: request.clone(),
        })
        .await
    }
}

/// Opens a child session however the embedding application shows sessions.
pub type OpenSession = Arc<dyn Fn(String) -> HostFuture<()> + Send + Sync>;

/// Opens the inbox however the embedding application shows it.
pub type OpenInbox = Arc<dyn Fn() -> HostFuture<()> + Send + Sync>;

/// Options of a [`ServiceHost`].
#[derive(Clone, Default)]
pub struct ServiceHostOptions {
    /// The workspace catalogs are discovered from and runs start in. Must be absolute. With
    /// `None`, no current workspace is searched, and saving a definition needs an absolute path.
    pub workspace: Option<PathBuf>,
    /// The session runs started here belong to.
    pub session: Option<String>,
    /// The theme.
    pub theme: ComponentTheme,
    /// Keybinding overrides by scope.
    pub keymap_overrides: BTreeMap<String, BTreeMap<String, String>>,
    /// How to open a child session; rejected when absent.
    pub open_session: Option<OpenSession>,
    /// Where a blocked agent step's requests are read and its permissions decided; rejected
    /// when absent.
    pub person_requests: Option<Arc<dyn person::PersonRequests>>,
    /// How to open the inbox; rejected when absent.
    pub open_inbox: Option<OpenInbox>,
    /// Which model selection runs started here act with.
    pub launch_selection: LaunchSelection,
}

/// Which model selection the runs a [`ServiceHost`] starts act with.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LaunchSelection {
    /// The daemon's configuration.
    #[default]
    Daemon,
    /// This client process's selection, captured when a run starts. A selection that cannot
    /// be recorded refuses the start instead of falling back to the daemon's configuration.
    Client,
    /// As [`LaunchSelection::Client`], first offering on the terminal to save a credential the
    /// selection reads from an environment variable. Only for hosts that do not draw on the
    /// terminal. Accepting runs this process's executable as `auth import --selected`, so it
    /// must be `bcode`, and switches the remembered model selection to the saved profile.
    ClientOnTerminal,
}

impl std::fmt::Debug for ServiceHostOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ServiceHostOptions")
            .field("workspace", &self.workspace)
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

impl ServiceHostOptions {
    /// Options for the current directory as the workspace.
    #[must_use]
    pub fn current_directory() -> Self {
        Self {
            workspace: std::env::current_dir().ok(),
            ..Self::default()
        }
    }
}

/// A [`WorkflowUiHost`] and [`WorkflowCliHost`] over the workflow service.
pub struct ServiceHost {
    client: WorkflowClient,
    options: ServiceHostOptions,
    runtime: tokio::runtime::Handle,
    redraw: Arc<Mutex<Option<Redraw>>>,
    /// The theme presented and its generation.
    theme: Arc<Mutex<(ComponentTheme, u64)>>,
    /// Set by [`Self::with_bcode_appearance`]: bcode's appearance, once the UI starts.
    appearance: Mutex<Option<Appearance>>,
    /// Set by [`Self::on_terminal`]: the UI runs on this process's terminal.
    terminal: Option<Terminal>,
}

/// Following bcode's appearance.
enum Appearance {
    /// Asked for; resolved when the UI starts.
    Pending,
    /// Presented, and followed by the watcher until the host is dropped.
    Following {
        _watcher: appearance::AppearanceWatcher,
    },
}

/// What a host on this process's terminal has beside the service.
struct Terminal {
    handoff: Mutex<Option<bcode_workflow_ui::HandoffRequests>>,
}

impl std::fmt::Debug for ServiceHost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ServiceHost")
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

/// How often bcode's appearance sources are checked for changes.
const APPEARANCE_POLL: Duration = Duration::from_secs(1);

/// Make `theme` the presented theme, advancing its generation; whether it changed.
fn present_theme(current: &Mutex<(ComponentTheme, u64)>, theme: &ComponentTheme) -> bool {
    let mut current = current.lock().unwrap_or_else(PoisonError::into_inner);
    if current.0 == *theme {
        return false;
    }
    *current = (*theme, current.1 + 1);
    true
}

/// Where a feed's task sends, and how it asks for a frame.
struct FeedSink<T> {
    sender: mpsc::Sender<FeedEvent<T>>,
    redraw: Option<Redraw>,
}

impl<T> FeedSink<T> {
    /// Send `event`; false once the subscriber is gone.
    async fn send(&self, event: FeedEvent<T>) -> bool {
        let sent = self.sender.send(event).await.is_ok();
        if let Some(redraw) = &self.redraw {
            redraw();
        }
        sent
    }
}

/// Poll `next` until the subscriber leaves. `next(cursor)` returns the new cursor and, when
/// something changed, the snapshot; failures are reported as feed states and, unless they are
/// rejections, retried.
async fn run_feed<T, C, F, Fut>(sink: FeedSink<T>, mut cursor: Option<C>, mut next: F)
where
    C: Clone,
    F: FnMut(Option<C>) -> Fut,
    Fut: std::future::Future<Output = Result<(C, Option<T>), HostError>>,
{
    let mut failures = 0_u32;
    loop {
        if sink.sender.is_closed() {
            return;
        }
        match next(cursor.clone()).await {
            Ok((next_cursor, snapshot)) => {
                if failures > 0 {
                    failures = 0;
                    if !sink
                        .send(FeedEvent::State(FeedState::Resynchronizing))
                        .await
                    {
                        return;
                    }
                }
                cursor = Some(next_cursor);
                if let Some(snapshot) = snapshot
                    && !sink.send(FeedEvent::Snapshot(snapshot)).await
                {
                    return;
                }
            }
            Err(failure) if failure.is_rejection() => {
                let state = FeedState::Disconnected {
                    reason: failure.message,
                };
                let _ = sink.send(FeedEvent::State(state)).await;
                return;
            }
            Err(failure) => {
                failures = failures.saturating_add(1);
                let state = FeedState::Disconnected {
                    reason: failure.message,
                };
                if !sink.send(FeedEvent::State(state)).await {
                    return;
                }
                let delay = Duration::from_millis(250)
                    .saturating_mul(1 << failures.min(5))
                    .min(MAX_RETRY_DELAY);
                tokio::time::sleep(delay).await;
                // A reconnect resends a full snapshot.
                cursor = None;
            }
        }
    }
}

impl ServiceHost {
    /// A host over `client` that runs its feeds and actions on `runtime`.
    #[must_use]
    pub fn new(
        client: WorkflowClient,
        options: ServiceHostOptions,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        let theme = Arc::new(Mutex::new((options.theme, 0)));
        Self {
            client,
            options,
            runtime,
            redraw: Arc::new(Mutex::new(None)),
            theme,
            appearance: Mutex::new(None),
            terminal: None,
        }
    }

    /// This host presenting bcode's configured appearance, as seen from its workspace (else the
    /// current directory), and restyling when it changes ([`appearance`]). For hosts that draw
    /// on a terminal of their own; a host inside bcode presents the theme bcode gives it. The
    /// appearance is resolved when the UI starts ([`WorkflowUiHost::connect_redraw`]), so
    /// commands that print need not read themes. Problems found while reading it are not
    /// reported.
    #[must_use]
    pub fn with_bcode_appearance(self) -> Self {
        *self
            .appearance
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Appearance::Pending);
        self
    }

    /// Resolve bcode's appearance and follow it, once, when [`Self::with_bcode_appearance`]
    /// asked for it.
    fn follow_appearance(&self) {
        let mut appearance = self
            .appearance
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !matches!(*appearance, Some(Appearance::Pending)) {
            return;
        }
        let workspace = self
            .options
            .workspace
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_default();
        let (sources, _) = appearance::appearance_sources(&workspace);
        let background = bmux_tui::capabilities::TerminalCapabilities::detect().background;
        self.present(&appearance::component_theme(&sources.resolve(background)));
        let theme = Arc::clone(&self.theme);
        let redraw = Arc::clone(&self.redraw);
        let watcher = appearance::AppearanceWatcher::spawn(
            sources,
            background,
            APPEARANCE_POLL,
            move || appearance::appearance_sources(&workspace).0,
            move |resolution| {
                let component = appearance::component_theme(&resolution);
                if present_theme(&theme, &component)
                    && let Some(redraw) = &*redraw.lock().unwrap_or_else(PoisonError::into_inner)
                {
                    redraw();
                }
            },
        );
        *appearance = Some(Appearance::Following { _watcher: watcher });
    }

    /// Present `theme`; whether it changed.
    fn present(&self, theme: &ComponentTheme) -> bool {
        present_theme(&self.theme, theme)
    }

    /// This host with its UI on this process's terminal: an agent step's session opens in
    /// bcode (`<bcode> tui <session>`) with the terminal handed over until it exits, and the
    /// clipboard and URLs go to the desktop.
    ///
    /// Give the UI's loop [`WorkflowCliHost::take_handoff`] as its
    /// [`bcode_workflow_ui::RunOptions::handoff`]; otherwise opening a session never finishes.
    #[must_use]
    pub fn on_terminal(mut self, bcode: PathBuf) -> Self {
        let (handoff, requests) = bcode_workflow_ui::handoff();
        self.options.open_session = Some(Arc::new(move |session: String| {
            handoff.run(bcode_workflow_ui::ExternalCommand {
                program: bcode.clone(),
                args: vec!["tui".to_owned(), session],
            })
        }));
        self.terminal = Some(Terminal {
            handoff: Mutex::new(Some(requests)),
        });
        self
    }

    /// A host of this process's default daemon, for the current directory, on the current
    /// Tokio runtime.
    ///
    /// # Panics
    ///
    /// * When called outside a Tokio runtime.
    #[must_use]
    pub fn daemon() -> Self {
        Self::new(
            WorkflowClient::daemon(),
            ServiceHostOptions::current_directory(),
            tokio::runtime::Handle::current(),
        )
    }

    /// The typed client.
    #[must_use]
    pub const fn client(&self) -> &WorkflowClient {
        &self.client
    }

    fn sink<T>(&self) -> (FeedSink<T>, Feed<T>) {
        let (sender, feed) = Feed::channel(FEED_CAPACITY);
        let redraw = self
            .redraw
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        (FeedSink { sender, redraw }, feed)
    }
}

impl WorkflowUiHost for ServiceHost {
    fn theme(&self) -> ComponentTheme {
        self.theme.lock().unwrap_or_else(PoisonError::into_inner).0
    }

    fn theme_generation(&self) -> u64 {
        self.theme.lock().unwrap_or_else(PoisonError::into_inner).1
    }

    fn keymap_overrides(&self) -> BTreeMap<String, BTreeMap<String, String>> {
        self.options.keymap_overrides.clone()
    }

    fn now(&self) -> Timestamp {
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| {
                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
            });
        Timestamp(millis)
    }

    fn subscribe_catalog(&self) -> Result<Feed<CatalogSnapshot>, HostError> {
        let (sink, feed) = self.sink();
        let client = self.client.clone();
        let workspace = self.options.workspace.clone();
        self.runtime
            .spawn(run_feed(sink, None, move |after: Option<String>| {
                let client = client.clone();
                let request = WatchCatalogRequest {
                    workspace: workspace.as_deref().map(path_text),
                    wait_ms: if after.is_some() { WATCH_WAIT_MS } else { 0 },
                    after_revision: after,
                };
                async move {
                    let response = client.watch_catalog(&request).await?;
                    Ok((response.revision, response.snapshot))
                }
            }));
        Ok(feed)
    }

    fn subscribe_runs(&self) -> Result<Feed<RunList>, HostError> {
        let (sink, feed) = self.sink();
        let client = self.client.clone();
        self.runtime
            .spawn(run_feed(sink, None, move |after: Option<String>| {
                let client = client.clone();
                let request = WatchRunsRequest {
                    query: ListRunsRequest {
                        status: None,
                        limit: None,
                        before: None,
                    },
                    wait_ms: if after.is_some() { WATCH_WAIT_MS } else { 0 },
                    after_revision: after,
                };
                async move {
                    let response = client.watch_runs(&request).await?;
                    Ok((response.revision, response.list))
                }
            }));
        Ok(feed)
    }

    fn subscribe_run(&self, run: RunId) -> Result<Feed<RunSnapshot>, HostError> {
        let (sink, feed) = self.sink();
        let client = self.client.clone();
        self.runtime
            .spawn(run_feed(sink, None, move |after: Option<u64>| {
                let client = client.clone();
                let request = WatchRunRequest {
                    run: run.clone(),
                    after_seq: after,
                    wait_ms: WATCH_WAIT_MS,
                };
                async move {
                    let response = client.watch_run(&request).await?;
                    Ok((
                        response.head_seq,
                        response.snapshot.map(|snapshot| *snapshot),
                    ))
                }
            }));
        Ok(feed)
    }

    fn start_run(&self, request: StartRun) -> HostFuture<RunId> {
        let client = self.client.clone();
        let launch_selection = self.options.launch_selection;
        let mut request = StartRunRequest {
            definition: request.definition,
            input: request.input,
            params: serde_json::Value::Null,
            workspace: self.options.workspace.as_deref().map(path_text),
            session: self.options.session.clone(),
            idempotency_key: None,
            pre_approved_tools: request.pre_approved_tools,
            execution_recipe: None,
        };
        Box::pin(async move {
            if launch_selection != LaunchSelection::Daemon {
                let recipe =
                    client_execution_recipe(launch_selection == LaunchSelection::ClientOnTerminal)
                        .await?;
                request = request.with_execution_recipe(&recipe);
            }
            Ok(client.start(&request).await?.run_id)
        })
    }

    fn abort(&self, target: AbortTarget, reason: Option<String>) -> HostFuture<()> {
        let client = self.client.clone();
        Box::pin(async move { client.abort(&AbortRequest { target, reason }).await })
    }

    fn signal(&self, target: SignalTarget, value: serde_json::Value) -> HostFuture<SignalDelivery> {
        let client = self.client.clone();
        Box::pin(async move {
            Ok(client
                .signal(&SignalRequest { target, value })
                .await?
                .delivery)
        })
    }

    fn retry(&self, target: RetryTarget) -> HostFuture<RunId> {
        let client = self.client.clone();
        Box::pin(async move { Ok(client.retry(&RetryRequest { target }).await?.run_id) })
    }

    fn detach(&self, run: RunId) -> HostFuture<()> {
        let client = self.client.clone();
        Box::pin(async move { client.detach(&run).await })
    }

    fn session_glance(&self, session_id: String) -> HostFuture<SessionGlance> {
        let client = self.client.clone();
        Box::pin(async move { client.session_glance(&session_id).await })
    }

    fn person_requests(&self, session_id: String) -> HostFuture<Vec<PersonRequest>> {
        match self.options.person_requests.clone() {
            Some(requests) => Box::pin(async move { requests.pending(&session_id).await }),
            None => Box::pin(async move {
                Err(HostError::rejected(format!(
                    "this host cannot read the requests of session {session_id}; run `bcode \
                     inbox`"
                )))
            }),
        }
    }

    fn resolve_permission(
        &self,
        permission_id: String,
        approved: bool,
        remember: bool,
    ) -> HostFuture<bool> {
        match self.options.person_requests.clone() {
            Some(requests) => Box::pin(async move {
                requests
                    .resolve_permission(&permission_id, approved, remember)
                    .await
            }),
            None => Box::pin(async move {
                Err(HostError::rejected(format!(
                    "this host cannot decide permissions; run `bcode inbox approve \
                     perm:{permission_id}` or `bcode inbox deny perm:{permission_id}`"
                )))
            }),
        }
    }

    fn open_inbox(&self) -> HostFuture<()> {
        match &self.options.open_inbox {
            Some(open) => open(),
            None => Box::pin(async {
                Err(HostError::rejected(
                    "this host cannot open the inbox; run `bcode inbox`",
                ))
            }),
        }
    }

    fn open_session(&self, session_id: String) -> HostFuture<()> {
        match &self.options.open_session {
            Some(open) => open(session_id),
            None => Box::pin(async move {
                Err(HostError::rejected(format!(
                    "this host cannot open sessions; attach to {session_id} with `bcode`"
                )))
            }),
        }
    }

    fn save_definition(&self, path: Option<PathBuf>, workflow: Workflow) -> HostFuture<PathBuf> {
        let client = self.client.clone();
        let path = match path {
            Some(path) if path.is_relative() => self
                .options
                .workspace
                .as_ref()
                .map_or_else(|| path.clone(), |workspace| workspace.join(&path)),
            other => other.unwrap_or_default(),
        };
        let workspace = self.options.workspace.as_deref().map(path_text);
        Box::pin(async move {
            let request = SaveDefinitionRequest {
                path: (!path.as_os_str().is_empty()).then(|| path_text(&path)),
                workspace,
                workflow: serde_json::to_value(&workflow)
                    .map_err(|failure| HostError::failed(failure.to_string()))?,
            };
            Ok(PathBuf::from(client.save_definition(&request).await?.path))
        })
    }

    fn copy_to_clipboard(&self, text: &str) -> Result<(), HostError> {
        if self.terminal.is_some() {
            bcode_workflow_ui::desktop::copy_to_clipboard(text)
        } else {
            Err(HostError::failed("no clipboard is available here"))
        }
    }

    fn open_url(&self, url: &str) -> Result<(), HostError> {
        if self.terminal.is_some() {
            bcode_workflow_ui::desktop::open_url(url)
        } else {
            Err(HostError::failed("no URL opener is available here"))
        }
    }

    fn spawn(&self, task: HostTask) {
        let redraw = self
            .redraw
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        self.runtime.spawn(async move {
            task.await;
            if let Some(redraw) = redraw {
                redraw();
            }
        });
    }

    fn request_redraw(&self) {
        if let Some(redraw) = &*self.redraw.lock().unwrap_or_else(PoisonError::into_inner) {
            redraw();
        }
    }

    fn connect_redraw(&self, redraw: Redraw) {
        *self.redraw.lock().unwrap_or_else(PoisonError::into_inner) = Some(redraw);
        self.follow_appearance();
    }
}

impl WorkflowCliHost for ServiceHost {
    fn preview_approvals(&self, definition: String) -> HostFuture<ApprovalPreview> {
        let client = self.client.clone();
        let workspace = self.options.workspace.as_deref().map(path_text);
        Box::pin(async move {
            client
                .preview_approvals(&PreviewApprovalsRequest {
                    definition,
                    workspace,
                })
                .await
        })
    }

    fn validate(&self, path: PathBuf) -> HostFuture<Vec<Diagnostic>> {
        let client = self.client.clone();
        let path = if path.is_relative() {
            std::env::current_dir().map_or_else(|_| path.clone(), |directory| directory.join(&path))
        } else {
            path
        };
        Box::pin(async move {
            Ok(client
                .validate(&ValidateRequest {
                    path: path_text(&path),
                })
                .await?
                .diagnostics)
        })
    }

    fn emit_signal(
        &self,
        target: String,
        event_id: Option<String>,
        payload: serde_json::Value,
    ) -> HostFuture<EmittedSignal> {
        let client = self.client.clone();
        Box::pin(async move {
            let response = client
                .emit_trigger_event(&EmitTriggerEventRequest {
                    target,
                    event_id,
                    payload,
                })
                .await?;
            Ok(EmittedSignal {
                event_id: response.event_id,
                emitted: response
                    .emitted
                    .into_iter()
                    .map(|event| EmittedBinding {
                        binding: event.binding,
                        outcome: event.outcome,
                    })
                    .collect(),
            })
        })
    }

    fn trigger_status(&self) -> HostFuture<Vec<TriggerStatus>> {
        let client = self.client.clone();
        Box::pin(async move { client.trigger_status().await })
    }

    fn take_handoff(&self) -> Option<bcode_workflow_ui::HandoffRequests> {
        self.terminal.as_ref().and_then(|terminal| {
            terminal
                .handoff
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
        })
    }
}

#[cfg(test)]
mod tests;

/// A path as the workflow service carries it.
fn path_text(path: &std::path::Path) -> String {
    path.to_string_lossy().into_owned()
}
