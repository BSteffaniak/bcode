#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! `HyperChad` application host for Bcode sessions.

mod browser_api;
mod browser_origin;
pub mod harness_sessions;

#[cfg(feature = "renderer-html-actix")]
mod html_actix;

#[cfg(feature = "renderer-html-actix")]
pub use html_actix::{
    DEFAULT_BIND_ADDRESS, TUI_ASSET_FILES, TuiAssets, VIEWPORT, build_app, build_app_with_runtime,
    build_launch_url, build_tui_launch_url, configure_browser_origins, init, init_with_snapshot,
    validate_bind_address,
};

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr as _;
use std::sync::{Arc, Mutex};

use bcode_client::{
    AttachedSessionHistory, BcodeClient, ClientError, SessionWatchEvent, SessionWatcher,
};
use bcode_plugin_sdk::interaction_application::{
    DURABLE_INTERACTION_VERSION, DurableInteractionInput, DurableInteractionOperation,
    DurableInteractionPage, DurableInteractionQuery, DurableInteractionReceipt,
    DurableInteractionView, InteractionControllerError,
};
use bcode_session_models::{
    ProjectionWindow, ProjectionWindowAnchor, ProjectionWindowDirection, ProjectionWindowLimits,
    ProjectionWindowRequest, ProjectionWindowTarget, SessionId, SessionProjectionKind,
    SessionSummary,
};
use bcode_session_view::{SessionView, execute_session_view_action};
use bcode_session_view_models::{
    ComposerDraftViewScope, InteractionViewSummary, MessageAcceptanceDispositionView,
    PromptPlacementView, ReasoningPresentationPolicy, SessionViewAction, SessionViewPatch,
    SessionViewSnapshot, StreamingPresentationPolicy,
};
use hyperchad::router::{RoutePath, RouteRequest, Router};
use serde::Deserialize;

/// Maximum transcript projection items in one history window, including the initial one.
/// A window scans at most four times as many source events.
pub const INITIAL_HISTORY_EVENT_LIMIT: usize = 500;

/// Delay between failed daemon watcher reconnection attempts.
const WATCH_RECONNECT_DELAY: std::time::Duration = std::time::Duration::from_millis(250);

/// `HyperChad` application state shared by route and action handlers.
///
/// The access token given to a constructor is put into URLs unencoded, so it must be URL-safe.
#[derive(Clone)]
pub struct HyperChadAppState {
    browser_api: Arc<tokio::sync::Mutex<browser_api::BrowserApiState>>,
    browser_consumers: Arc<browser_api::browser_consumers::BrowserConsumers>,
    /// Parsed once at launch; shared by every snapshot response.
    browser_policy: Option<Arc<serde_json::Value>>,
    browser_origins: Arc<Mutex<browser_origin::BrowserOrigins>>,
    client: BcodeClient,
    access_token: Arc<str>,
    launch_working_directory: Arc<std::path::PathBuf>,
    watched_sessions: Arc<Mutex<BTreeSet<SessionId>>>,
    history_windows: Arc<Mutex<BTreeMap<SessionId, ProjectionWindowRequest>>>,
    interaction_controllers: Arc<Mutex<LocalInteractionControllers>>,
    interaction_submissions: Arc<Mutex<BTreeSet<String>>>,
    /// Bounded exact HTML confirmations, retained across live updates.
    managed_composer_pending:
        Arc<Mutex<BTreeMap<SessionId, bcode_session_models::ExternalHarnessRequest>>>,
    reasoning_presentation_policy: ReasoningPresentationPolicy,
    streaming_presentation_policy: StreamingPresentationPolicy,
    renderer_tx: Arc<Mutex<Option<Arc<LatestSnapshotUpdates>>>>,
}

impl std::fmt::Debug for HyperChadAppState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HyperChadAppState")
            .field("browser_policy", &"[bounded presentation policy]")
            .field("browser_origins", &"[validated browser origins]")
            .field("browser_consumers", &"[bounded leased consumers]")
            .field("browser_api", &"[bounded observation cache]")
            .field("client", &self.client)
            .field("access_token", &"[REDACTED]")
            .field("launch_working_directory", &self.launch_working_directory)
            .field("watched_sessions", &self.watched_sessions)
            .field("history_windows", &self.history_windows)
            .field("interaction_controllers", &self.interaction_controllers)
            .field("interaction_submissions", &self.interaction_submissions)
            .field(
                "managed_composer_pending",
                &"[bounded retained native input]",
            )
            .field(
                "reasoning_presentation_policy",
                &self.reasoning_presentation_policy,
            )
            .field(
                "streaming_presentation_policy",
                &self.streaming_presentation_policy,
            )
            .field(
                "renderer_configured",
                &self.renderer_tx.lock().map_or(true, |tx| tx.is_some()),
            )
            .finish()
    }
}

#[derive(Default)]
struct LocalInteractionControllers {
    durable: BTreeMap<String, DurableInteractionView>,
    /// This attachment's focus in each pending durable interaction. Focus is presentation, so it
    /// is applied over the committed view rather than committed with it.
    attachment_focus: BTreeMap<String, bcode_tool::InteractionControlId>,
    legacy_sessions: BTreeSet<SessionId>,
    durable_queries: BTreeMap<SessionId, DurableInteractionQuery>,
    durable_sessions: BTreeSet<SessionId>,
    pending_operations: BTreeMap<String, DurableInteractionInput>,
    entries: BTreeMap<
        String,
        (
            bcode_session_models::ToolExchangeRequest,
            bcode_plugin_sdk::interaction::BoxedPluginInteractionController,
        ),
    >,
}

impl LocalInteractionControllers {
    fn release(
        &mut self,
        exchange_id: &str,
    ) -> Option<bcode_plugin_sdk::interaction::BoxedPluginInteractionController> {
        self.entries
            .remove(exchange_id)
            .map(|(_, controller)| controller)
    }

    fn controller_for(
        &mut self,
        exchange: &bcode_session_models::ToolExchangeRequest,
    ) -> Result<
        Option<&mut bcode_plugin_sdk::interaction::BoxedPluginInteractionController>,
        ClientError,
    > {
        let (original, controller) = match self.entries.entry(exchange.exchange_id.clone()) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let Some(controller) = local_interaction_controller(exchange)? else {
                    return Ok(None);
                };
                entry.insert((exchange.clone(), controller))
            }
        };
        if original != exchange {
            return Err(ClientError::Protocol(
                "interaction request changed for an existing controller".to_owned(),
            ));
        }
        Ok(Some(controller))
    }
}

struct InteractionSubmissionGuard {
    interaction_id: String,
    submissions: Arc<Mutex<BTreeSet<String>>>,
}

#[derive(Debug, PartialEq, Eq)]
enum InteractionSubmissionError {
    Busy,
    Unavailable,
}

impl InteractionSubmissionGuard {
    fn acquire(
        submissions: &Arc<Mutex<BTreeSet<String>>>,
        interaction_id: &str,
    ) -> Result<Self, InteractionSubmissionError> {
        if !submissions
            .lock()
            .map_err(|_| InteractionSubmissionError::Unavailable)?
            .insert(interaction_id.to_owned())
        {
            return Err(InteractionSubmissionError::Busy);
        }
        Ok(Self {
            interaction_id: interaction_id.to_owned(),
            submissions: Arc::clone(submissions),
        })
    }
}

impl Drop for InteractionSubmissionGuard {
    fn drop(&mut self) {
        self.submissions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.interaction_id);
    }
}

impl std::fmt::Debug for LocalInteractionControllers {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LocalInteractionControllers")
            .field("interaction_ids", &self.entries.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

/// Opaque renderer-owned subscription scope.
///
/// Bcode application code stores and forwards this value without parsing or composing it.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct RenderSubscriptionScope(String);

impl std::fmt::Debug for RenderSubscriptionScope {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("RenderSubscriptionScope([REDACTED])")
    }
}

#[derive(Debug)]
#[cfg_attr(not(feature = "renderer-html-actix"), allow(dead_code))]
struct ScopedSnapshotUpdate {
    scope: RenderSubscriptionScope,
    snapshot: SessionViewSnapshot,
    patch: Option<SessionViewPatch>,
    sessions: Vec<SessionSummary>,
}

#[derive(Default)]
struct LatestSnapshotUpdates {
    by_scope: Mutex<BTreeMap<RenderSubscriptionScope, ScopedSnapshotUpdate>>,
    notify: tokio::sync::Notify,
}

impl LatestSnapshotUpdates {
    fn publish(&self, update: ScopedSnapshotUpdate) {
        self.by_scope
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(update.scope.clone(), update);
        self.notify.notify_one();
    }

    #[cfg_attr(not(any(test, feature = "renderer-html-actix")), allow(dead_code))]
    async fn next(&self) -> ScopedSnapshotUpdate {
        loop {
            let update = {
                self.by_scope
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .pop_first()
                    .map(|(_, update)| update)
            };
            if let Some(update) = update {
                return update;
            }
            self.notify.notified().await;
        }
    }
}

struct SessionWatchContext {
    client: BcodeClient,
    render_scope: RenderSubscriptionScope,
    session_id: SessionId,
    renderer_tx: Arc<Mutex<Option<Arc<LatestSnapshotUpdates>>>>,
    history_windows: Arc<Mutex<BTreeMap<SessionId, ProjectionWindowRequest>>>,
    interaction_controllers: Arc<Mutex<LocalInteractionControllers>>,
    reasoning_presentation_policy: ReasoningPresentationPolicy,
    streaming_presentation_policy: StreamingPresentationPolicy,
}

#[derive(Debug, Deserialize)]
struct PromptForm {
    submission_id: String,
    session_id: Option<String>,
    text: String,
    #[serde(default)]
    placement: PromptPlacementView,
    #[serde(default)]
    managed_request: Option<String>,
    #[serde(default)]
    native_only: bool,
    #[serde(default)]
    expected_native_turn_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct QueueRecoveryForm {
    session_id: String,
    #[serde(default)]
    submission_id: String,
    #[serde(default)]
    expected_accepted_sequence: u64,
    #[serde(default)]
    operation_id: String,
    #[serde(default)]
    confirmation: String,
    #[serde(default)]
    confirmed: bool,
}

#[derive(Debug, Deserialize)]
struct CancelTurnForm {
    session_id: String,
    #[serde(default)]
    clear_queue: bool,
}

#[derive(Debug, Deserialize)]
struct UpdateDraftForm {
    text: String,
}

#[derive(Debug, Deserialize)]
struct PermissionBatchForm {
    session_id: String,
    batch_id: String,
    approved: bool,
}

#[derive(Debug, Deserialize)]
struct PermissionForm {
    session_id: String,
    permission_id: String,
    approved: bool,
    #[serde(default)]
    remember: bool,
    #[serde(default)]
    remember_scope: Option<bcode_session_models::PermissionRememberScope>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum InteractionInputKind {
    Activate,
    Change,
    Focus,
    Blur,
    Navigate,
    Submit,
    Cancel,
}

#[derive(Debug, Deserialize)]
struct HistoryWindowForm {
    session_id: String,
    direction: HistoryWindowDirection,
    anchor_sequence: u64,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum HistoryWindowDirection {
    Older,
    Newer,
}

#[derive(Debug, Deserialize)]
struct InteractionForm {
    session_id: String,
    interaction_id: String,
    kind: InteractionInputKind,
    control_id: Option<String>,
    value: Option<String>,
    #[serde(default)]
    value_is_json: bool,
    direction: Option<String>,
}

fn permission_action(form: PermissionForm) -> Result<(SessionId, SessionViewAction), &'static str> {
    let Some(session_id) = parse_session_id(&form.session_id) else {
        return Err("invalid session id");
    };
    Ok((
        session_id,
        SessionViewAction::ResolvePermission {
            permission_id: form.permission_id,
            approved: form.approved,
            remember: form.remember,
            remember_scope: form.remember_scope,
        },
    ))
}

fn permission_batch_action(
    form: PermissionBatchForm,
) -> Result<(SessionId, SessionViewAction), &'static str> {
    let Some(session_id) = parse_session_id(&form.session_id) else {
        return Err("invalid session id");
    };
    Ok((
        session_id,
        SessionViewAction::ResolvePermissionBatch {
            batch_id: form.batch_id,
            approved: form.approved,
        },
    ))
}

fn message_acceptance_status(
    disposition: MessageAcceptanceDispositionView,
    queue_position: Option<usize>,
) -> String {
    match disposition {
        MessageAcceptanceDispositionView::AppliedSteering => {
            "steering accepted; awaiting activation".to_owned()
        }
        MessageAcceptanceDispositionView::QueuedFollowUp => queue_position.map_or_else(
            || "message queued as a follow-up".to_owned(),
            |position| format!("message queued as follow-up {position}"),
        ),
        MessageAcceptanceDispositionView::QueuedTurn => queue_position.map_or_else(
            || "message queued for a future turn".to_owned(),
            |position| format!("message queued for future turn {position}"),
        ),
        MessageAcceptanceDispositionView::StartedTurn => "message started a new turn".to_owned(),
    }
}

impl HyperChadAppState {
    /// Create `HyperChad` application state from a daemon client and access capability.
    #[must_use]
    pub fn new(client: BcodeClient, access_token: impl Into<Arc<str>>) -> Self {
        Self::with_presentation_policies_in_working_directory(
            client,
            access_token,
            bcode_ipc::current_working_directory(),
            ReasoningPresentationPolicy::All,
            StreamingPresentationPolicy::default(),
        )
    }

    /// Create `HyperChad` application state for an explicit launch working directory.
    #[must_use]
    pub fn new_in_working_directory(
        client: BcodeClient,
        access_token: impl Into<Arc<str>>,
        launch_working_directory: std::path::PathBuf,
    ) -> Self {
        Self::with_presentation_policies_in_working_directory(
            client,
            access_token,
            launch_working_directory,
            ReasoningPresentationPolicy::All,
            StreamingPresentationPolicy::default(),
        )
    }

    /// Create `HyperChad` state with shared live text presentation policy.
    #[must_use]
    pub fn with_streaming_presentation_policy(
        client: BcodeClient,
        access_token: impl Into<Arc<str>>,
        streaming_presentation_policy: StreamingPresentationPolicy,
    ) -> Self {
        Self::with_streaming_presentation_policy_in_working_directory(
            client,
            access_token,
            bcode_ipc::current_working_directory(),
            streaming_presentation_policy,
        )
    }

    /// Create `HyperChad` state with an explicit launch directory and live text policy.
    #[must_use]
    pub fn with_streaming_presentation_policy_in_working_directory(
        client: BcodeClient,
        access_token: impl Into<Arc<str>>,
        launch_working_directory: std::path::PathBuf,
        streaming_presentation_policy: StreamingPresentationPolicy,
    ) -> Self {
        Self::with_presentation_policies_in_working_directory(
            client,
            access_token,
            launch_working_directory,
            ReasoningPresentationPolicy::All,
            streaming_presentation_policy,
        )
    }

    /// Create `HyperChad` application state with renderer-local presentation policies.
    #[must_use]
    pub fn with_presentation_policies(
        client: BcodeClient,
        access_token: impl Into<Arc<str>>,
        reasoning_presentation_policy: ReasoningPresentationPolicy,
        streaming_presentation_policy: StreamingPresentationPolicy,
    ) -> Self {
        Self::with_presentation_policies_in_working_directory(
            client,
            access_token,
            bcode_ipc::current_working_directory(),
            reasoning_presentation_policy,
            streaming_presentation_policy,
        )
    }

    /// Create `HyperChad` state with explicit launch and renderer presentation policies.
    #[must_use]
    pub fn with_presentation_policies_in_working_directory(
        client: BcodeClient,
        access_token: impl Into<Arc<str>>,
        launch_working_directory: std::path::PathBuf,
        reasoning_presentation_policy: ReasoningPresentationPolicy,
        streaming_presentation_policy: StreamingPresentationPolicy,
    ) -> Self {
        let client = client.with_interaction_adapters(local_interaction_adapters());
        let launch_working_directory = launch_working_directory
            .canonicalize()
            .unwrap_or(launch_working_directory);
        Self {
            browser_api: Arc::new(tokio::sync::Mutex::new(
                browser_api::BrowserApiState::default(),
            )),
            browser_policy: None,
            browser_origins: Arc::new(Mutex::new(browser_origin::BrowserOrigins::default())),
            client,
            access_token: access_token.into(),
            launch_working_directory: Arc::new(launch_working_directory),
            browser_consumers: Arc::default(),
            watched_sessions: Arc::new(Mutex::new(BTreeSet::new())),
            history_windows: Arc::new(Mutex::new(BTreeMap::new())),
            interaction_controllers: Arc::new(Mutex::new(LocalInteractionControllers::default())),
            interaction_submissions: Arc::new(Mutex::new(BTreeSet::new())),
            managed_composer_pending: Arc::new(Mutex::new(BTreeMap::new())),
            reasoning_presentation_policy,
            streaming_presentation_policy: streaming_presentation_policy.normalized(),
            renderer_tx: Arc::new(Mutex::new(None)),
        }
    }

    /// Install a presentation policy (at most 1 MiB) exported by the native TUI adapter.
    ///
    /// Without an installed policy, as in standalone hosts, browser defaults stay in effect.
    /// # Errors
    /// Returns an error for oversized, malformed or unsupported policy envelopes.
    pub fn with_browser_policy(mut self, policy: &str) -> Result<Self, &'static str> {
        if policy.len() > 1024 * 1024 {
            return Err("browser presentation policy exceeds bounds");
        }
        let value: serde_json::Value =
            serde_json::from_str(policy).map_err(|_| "invalid browser presentation policy")?;
        if value
            .get("schema_version")
            .and_then(serde_json::Value::as_u64)
            != Some(1)
            || !value
                .get("styles")
                .is_some_and(serde_json::Value::is_object)
            || !value
                .get("bindings")
                .is_some_and(serde_json::Value::is_array)
            || !value
                .get("revision")
                .is_some_and(serde_json::Value::is_string)
        {
            return Err("unsupported browser presentation policy");
        }
        self.browser_policy = Some(Arc::new(value));
        Ok(self)
    }

    fn lifecycle_page(
        mut page: hyperchad::template::Containers,
        snapshot: &SessionViewSnapshot,
    ) -> hyperchad::template::Containers {
        if snapshot.execution_lifecycle.session_id.is_some() {
            let summary = snapshot.execution_lifecycle.summary();
            let details = snapshot.execution_lifecycle.details();
            let blocks = hyperchad::template::container! {
                section {
                    h3 { (summary) }
                    details {
                        summary { "Native tasks and automatic continuations" }
                        div white-space="preserve-wrap" { (details) }
                    }
                }
            };
            if let Some(shell) = page.first_mut() {
                shell.children.splice(0..0, blocks);
            }
        }
        page
    }

    #[cfg(feature = "renderer-html-actix")]
    fn render_home(
        &self,
        snapshot: &SessionViewSnapshot,
        sessions: &[SessionSummary],
    ) -> hyperchad::template::Containers {
        let context = html_actix::HtmlActixPresentationContext::new(Arc::clone(&self.access_token));
        Self::lifecycle_page(
            bcode_hyperchad_ui::pages::home::home(snapshot, sessions, &context),
            snapshot,
        )
    }

    #[cfg(not(feature = "renderer-html-actix"))]
    fn render_home(
        &self,
        snapshot: &SessionViewSnapshot,
        sessions: &[SessionSummary],
    ) -> hyperchad::template::Containers {
        let _ = self;
        Self::lifecycle_page(
            bcode_hyperchad_ui::pages::home::home(
                snapshot,
                sessions,
                &bcode_hyperchad_ui::context::StaticPresentationContext,
            ),
            snapshot,
        )
    }

    fn ensure_session_watcher(&self, session_id: SessionId) {
        let mut watched = self
            .watched_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !watched.insert(session_id) {
            return;
        }
        drop(watched);

        let client = self.client.clone();
        #[cfg(feature = "renderer-html-actix")]
        let render_scope =
            html_actix::HtmlActixPresentationContext::new(Arc::clone(&self.access_token))
                .render_scope(session_id);
        #[cfg(not(feature = "renderer-html-actix"))]
        let render_scope = RenderSubscriptionScope(session_id.to_string());
        let renderer_tx = Arc::clone(&self.renderer_tx);
        let history_windows = Arc::clone(&self.history_windows);
        let interaction_controllers = Arc::clone(&self.interaction_controllers);
        let watched_sessions = Arc::clone(&self.watched_sessions);
        let reasoning_presentation_policy = self.reasoning_presentation_policy;
        let streaming_presentation_policy = self.streaming_presentation_policy;
        tokio::spawn(async move {
            if let Err(error) = Box::pin(watch_session_updates(SessionWatchContext {
                client,
                render_scope,
                session_id,
                renderer_tx: Arc::clone(&renderer_tx),
                history_windows,
                interaction_controllers,
                reasoning_presentation_policy,
                streaming_presentation_policy,
            }))
            .await
            {
                tracing::error!("HyperChad session watcher failed for {session_id}: {error}");
            }
            watched_sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&session_id);
        });
    }

    /// Return the per-launch browser access token.
    #[must_use]
    pub fn access_token(&self) -> &str {
        &self.access_token
    }

    fn authorizes(&self, request: &RouteRequest) -> bool {
        request
            .query
            .get("token")
            .is_some_and(|token| token == self.access_token())
            && self
                .browser_origins
                .lock()
                .is_ok_and(|origins| origins.allows(&request.headers))
    }

    /// Replace the exact serialized HTTP(S) origins permitted alongside the launch token.
    ///
    /// Clones share this policy so an actual bound listener origin can be installed before
    /// publishing its launch URL. Missing Origin remains usable by token-authenticated clients.
    /// Request Host and Forwarded headers never establish origin authority.
    /// A request with an unlisted Origin is rejected, even the listener's own; none is listed by
    /// default.
    ///
    /// # Errors
    ///
    /// Returns an error for malformed, non-HTTP(S), or non-origin URLs, or poisoned policy state.
    pub fn with_browser_origins(self, origins: &[String]) -> Result<Self, &'static str> {
        let policy = browser_origin::BrowserOrigins::new(origins)?;
        *self
            .browser_origins
            .lock()
            .map_err(|_| "browser origin policy unavailable")? = policy;
        Ok(self)
    }

    /// Return the daemon client used by this `HyperChad` application.
    #[must_use]
    pub const fn client(&self) -> &BcodeClient {
        &self.client
    }

    /// Load the initial renderer snapshot and catalog summaries.
    ///
    /// # Errors
    ///
    /// Returns an error when the catalog request fails, or when loading the snapshot of the
    /// most recently updated session fails (see [`Self::session_snapshot`]).
    pub async fn initial_state(
        &self,
    ) -> Result<(SessionViewSnapshot, Vec<SessionSummary>), ClientError> {
        let session_list = self.client.list_sessions_with_status().await?;
        let mut snapshot = self
            .latest_session_snapshot(&session_list.sessions)
            .await?
            .unwrap_or_else(SessionViewSnapshot::empty);
        snapshot.catalog_status = catalog_view_status(session_list.catalog_status);
        Ok((snapshot, session_list.sessions))
    }

    async fn latest_session_snapshot(
        &self,
        sessions: &[SessionSummary],
    ) -> Result<Option<SessionViewSnapshot>, ClientError> {
        let Some(session) = sessions.iter().max_by_key(|session| session.updated_at_ms) else {
            return Ok(None);
        };
        self.session_snapshot(session.id).await.map(Some)
    }

    /// Load a bounded renderer-neutral snapshot for one session.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached, rejects the attach request or a
    /// follow-up state request, or when interaction state cannot be loaded.
    pub fn session_snapshot(
        &self,
        session_id: bcode_session_models::SessionId,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<SessionViewSnapshot, ClientError>> + Send + '_>,
    > {
        Box::pin(async move {
            let request = self
                .history_windows
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&session_id)
                .cloned()
                .unwrap_or_else(hyperchad_projection_window_request);
            let mut connection = self.client.connect("bcode-hyperchad").await?;
            let attached = attach_hyperchad_projection_window_with_request(
                &mut connection,
                session_id,
                request,
            )
            .await?;
            session_view_from_attached_history(
                &self.client,
                attached,
                &self.interaction_controllers,
                self.reasoning_presentation_policy,
            )
            .await
        })
    }
}

async fn session_view_from_attached_history(
    client: &BcodeClient,
    attached: AttachedSessionHistory,
    interaction_controllers: &Arc<Mutex<LocalInteractionControllers>>,
    reasoning_presentation_policy: ReasoningPresentationPolicy,
) -> Result<SessionViewSnapshot, ClientError> {
    let mut view = view_from_attached_history(&attached);
    view.set_reasoning_presentation_policy(reasoning_presentation_policy);
    hydrate_session_model_status(client, attached.session.id, &mut view).await?;
    bcode_session_view::hydrate_submission_queue(client, attached.session.id, &mut view).await?;
    hydrate_pending_permissions(client, attached.session.id, &mut view).await?;
    hydrate_pending_interactions(
        client,
        attached.session.id,
        &mut view,
        interaction_controllers,
    )
    .await?;
    Ok(snapshot_from_view(&view, &attached))
}

async fn hydrate_session_model_status(
    client: &BcodeClient,
    session_id: SessionId,
    view: &mut SessionView,
) -> Result<(), ClientError> {
    let status = client.session_model_status(session_id).await?;
    view.set_runtime_selection(
        status.provider_plugin_id,
        status.requested_model_id.or(status.model_id),
        status.effective_model_id,
        status.reasoning_effort,
        status.reasoning_summary,
        status.context_occupancy.map(|occupancy| *occupancy),
    );
    Ok(())
}

fn view_from_attached_history(attached: &AttachedSessionHistory) -> SessionView {
    let mut view = SessionView::new();
    view.apply_history(&attached.history);
    for record in &attached.submissions {
        view.apply_submission_record(record);
    }
    view.set_usage_summary(attached.usage_summary.clone());
    apply_projection_window_metadata_to_view(&mut view, attached.projection_window.as_ref());
    let runtime = &attached.runtime_selection;
    view.set_runtime_selection(
        runtime.provider_plugin_id.clone(),
        runtime
            .requested_model_id
            .clone()
            .or_else(|| runtime.model_id.clone()),
        runtime.effective_model_id.clone(),
        runtime.reasoning_effort.clone(),
        runtime.reasoning_summary.clone(),
        None,
    );
    if let Some(agent_id) = &runtime.agent_id {
        view.set_agent_id(Some(agent_id.clone()));
    }
    view
}

async fn hydrate_pending_permissions(
    client: &BcodeClient,
    session_id: SessionId,
    view: &mut SessionView,
) -> Result<(), ClientError> {
    for permission in client
        .list_permissions()
        .await?
        .into_iter()
        // The view has the native agent's own requests among its external interactions.
        .filter(|permission| {
            permission.native_request.is_none() && permission.is_addressed_to(session_id)
        })
    {
        let title = Some(format!("Permission requested: {}", permission.tool_name));
        let detail = permission.policy_reason.clone();
        view.upsert_permission(bcode_session_view_models::PermissionView {
            permission_id: permission.permission_id,
            session_id: Some(permission.session_id),
            tool_call_id: permission.tool_call_id,
            tool_name: permission.tool_name,
            producer_plugin_id: None,
            arguments_json: permission.arguments_json,
            batch: permission
                .batch
                .map(|batch| bcode_session_view_models::PermissionBatchView {
                    batch_id: batch.batch_id,
                    call_index: batch.call_index,
                    call_count: batch.call_count,
                }),
            agent_id: permission.agent_id,
            title,
            policy_source: permission.policy_source,
            detail,
            resolved: false,
            approved: None,
            can_remember: permission.can_remember_policy,
            resources: permission.resources,
            remember_options: permission.remember_options,
            owner: permission.owner,
            settlement: None,
        });
    }
    Ok(())
}

fn local_interaction_snapshot(
    exchange: &bcode_session_models::ToolExchangeRequest,
    interaction_controllers: &Arc<Mutex<LocalInteractionControllers>>,
) -> Result<serde_json::Value, ClientError> {
    let mut controllers = interaction_controllers.lock().map_err(|_| {
        ClientError::Protocol("interaction controller state is unavailable".to_owned())
    })?;
    controllers.controller_for(exchange)?.map_or_else(
        || Ok(exchange.payload.clone()),
        |controller| {
            controller
                .snapshot_json()
                .map_err(|error| ClientError::Protocol(error.to_string()))
        },
    )
}

fn local_interaction_validation_error(
    snapshot: &serde_json::Value,
    adapter: Option<&bcode_plugin_sdk::interaction::PluginInteractionAdapterCapability>,
) -> Option<String> {
    adapter?;
    snapshot
        .get("validation_error")
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned)
}

fn release_interaction_controller(
    interaction_controllers: &Arc<Mutex<LocalInteractionControllers>>,
    exchange_id: &str,
) -> Result<(), ClientError> {
    let controller = interaction_controllers
        .lock()
        .map_err(|_| {
            ClientError::Protocol("interaction controller state is unavailable".to_owned())
        })?
        .release(exchange_id);
    drop(controller);
    Ok(())
}

fn retire_stale_interaction_controllers(
    interaction_controllers: &Arc<Mutex<LocalInteractionControllers>>,
    pending_ids: &BTreeSet<&str>,
) -> Result<(), ClientError> {
    let retired = interaction_controllers
        .lock()
        .map_err(|_| {
            ClientError::Protocol("interaction controller state is unavailable".to_owned())
        })?
        .entries
        .extract_if(.., |interaction_id, _| {
            !pending_ids.contains(interaction_id.as_str())
        })
        .collect::<Vec<_>>();
    drop(retired);
    Ok(())
}

fn durable_summary(committed: &DurableInteractionView) -> InteractionViewSummary {
    let binding = &committed.binding;
    let (resolved, resolution) = match &committed.snapshot.output {
        bcode_tool::InteractionOutput::Submitted { payload } => (
            true,
            Some(bcode_session_models::ToolExchangeResolution::Responded {
                payload: payload.clone(),
            }),
        ),
        bcode_tool::InteractionOutput::Cancelled => (
            true,
            Some(bcode_session_models::ToolExchangeResolution::Cancelled),
        ),
        _ => (false, None),
    };
    InteractionViewSummary {
        producer_id: Some(binding.capability.route.producer_id.clone()),
        exchange_schema: Some(binding.capability.route.exchange_schema.clone()),
        exchange_schema_version: Some(binding.exchange_schema_version),
        interaction_id: binding.exchange_id.clone(),
        kind: binding.capability.route.interaction_kind.clone(),
        tool_call_id: Some(binding.invocation_id.clone()),
        title: Some(binding.tool_name.clone()),
        required: true,
        snapshot: Some(committed.snapshot.snapshot.clone()),
        state: if resolved {
            bcode_session_view_models::InteractionViewState::Resolved
        } else {
            bcode_session_view_models::InteractionViewState::Pending
        },
        status_detail: None,
        resolved,
        resolution,
    }
}

fn durable_failure(error: InteractionControllerError) -> ClientError {
    ClientError::Protocol(error.message().to_owned())
}

impl LocalInteractionControllers {
    /// The committed view as this attachment presents it, with its focus applied through the
    /// producer's own controller.
    fn summary(&self, committed: &DurableInteractionView) -> InteractionViewSummary {
        let mut summary = durable_summary(committed);
        let Some(control_id) = self.attachment_focus.get(&committed.binding.exchange_id) else {
            return summary;
        };
        let route = &committed.binding.capability.route;
        let focused = local_interaction_registry(&route.producer_id)
            .and_then(|registry| {
                registry.restore(&route.interaction_kind, committed.snapshot.snapshot.clone())
            })
            .and_then(|mut controller| {
                let output = controller.handle_input(bcode_tool::InteractionInput::Focus {
                    control_id: control_id.clone(),
                });
                (output == bcode_tool::InteractionOutput::Redraw)
                    .then(|| controller.snapshot_json().ok())
                    .flatten()
            });
        if let Some(snapshot) = focused {
            summary.snapshot = Some(snapshot);
        }
        summary
    }

    /// Record this attachment's focus input for a pending durable interaction.
    fn attachment_focus_input(
        &mut self,
        interaction_id: &str,
        input: &bcode_tool::InteractionInput,
    ) -> Result<(), InteractionControllerError> {
        let view = self
            .durable
            .get(interaction_id)
            .ok_or(InteractionControllerError::Unavailable)?;
        if durable_summary(view).resolved {
            return Err(InteractionControllerError::NotPending);
        }
        match input {
            bcode_tool::InteractionInput::Focus { control_id } => {
                self.attachment_focus
                    .insert(interaction_id.to_owned(), control_id.clone());
            }
            _ => {
                self.attachment_focus.remove(interaction_id);
            }
        }
        Ok(())
    }

    fn accept_page(
        &mut self,
        session_id: SessionId,
        query: &DurableInteractionQuery,
        page: DurableInteractionPage,
    ) -> Result<Vec<InteractionViewSummary>, InteractionControllerError> {
        page.validate(&session_id.to_string(), query)?;
        let mut identities = BTreeSet::new();
        for view in &page.views {
            if !identities.insert(&view.binding.exchange_id) {
                return Err(InteractionControllerError::InvalidContract);
            }
            if let Some(current) = self.durable.get(&view.binding.exchange_id)
                && (current.binding != view.binding
                    || current.revision > view.revision
                    || (current.revision == view.revision && current != view))
            {
                return Err(InteractionControllerError::Conflict);
            }
        }
        drop(identities);
        let order = page
            .views
            .iter()
            .map(|view| view.binding.exchange_id.clone())
            .collect::<Vec<_>>();
        // One public page only, not an ever-growing controller inventory.
        self.durable = page
            .views
            .into_iter()
            .map(|view| (view.binding.exchange_id.clone(), view))
            .collect();
        let durable = &self.durable;
        self.attachment_focus.retain(|id, _| {
            durable
                .get(id)
                .is_some_and(|view| !durable_summary(view).resolved)
        });
        let summaries = order
            .iter()
            .filter_map(|id| self.durable.get(id))
            .map(|view| self.summary(view))
            .collect();
        self.legacy_sessions.remove(&session_id);
        self.durable_sessions.clear();
        self.durable_sessions.insert(session_id);
        self.durable_queries.clear();
        self.durable_queries.insert(
            session_id,
            DurableInteractionQuery {
                limit: query.limit,
                after_event_sequence: page.next_after_event_sequence,
                expected_generation: page.next_after_event_sequence.map(|_| page.generation),
            },
        );
        Ok(summaries)
    }

    fn discovery_failure(
        &mut self,
        session_id: SessionId,
        error: InteractionControllerError,
    ) -> Result<(), InteractionControllerError> {
        self.legacy_sessions.remove(&session_id);
        if error != InteractionControllerError::Unsupported {
            if error == InteractionControllerError::Conflict {
                self.durable_queries.remove(&session_id);
            }
            return Err(error);
        }
        // Explicit non-support admits legacy only before durable state was observed.
        // A disabled deployment cannot erase a known binding or uncertain receipt.
        let session = session_id.to_string();
        if self
            .durable
            .values()
            .any(|view| view.binding.session_id == session)
            || self
                .pending_operations
                .values()
                .any(|input| input.binding.session_id == session)
        {
            return Err(InteractionControllerError::Unavailable);
        }
        self.legacy_sessions.clear();
        self.legacy_sessions.insert(session_id);
        self.durable_sessions.remove(&session_id);
        self.durable
            .retain(|_, view| view.binding.session_id != session_id.to_string());
        Ok(())
    }

    fn prepare_operation(
        &mut self,
        session_id: SessionId,
        interaction_id: &str,
        input: bcode_tool::InteractionInput,
    ) -> Result<Option<DurableInteractionInput>, InteractionControllerError> {
        if let Some(pending) = self.pending_operations.get(interaction_id) {
            if pending.binding.session_id != session_id.to_string() || pending.input != input {
                return Err(InteractionControllerError::Conflict);
            }
            return Ok(Some(pending.clone()));
        }
        let Some(view) = self.durable.get(interaction_id) else {
            return if self.legacy_sessions.contains(&session_id) {
                Ok(None)
            } else {
                Err(InteractionControllerError::Unavailable)
            };
        };
        if view.binding.session_id != session_id.to_string() {
            return Err(InteractionControllerError::Unauthorized);
        }
        if !matches!(
            view.snapshot.output,
            bcode_tool::InteractionOutput::None | bcode_tool::InteractionOutput::Redraw
        ) {
            return Err(InteractionControllerError::NotPending);
        }
        if self.pending_operations.len() >= 100 {
            return Err(InteractionControllerError::LimitExceeded);
        }
        let operation = DurableInteractionInput {
            version: DURABLE_INTERACTION_VERSION,
            binding: view.binding.clone(),
            operation: DurableInteractionOperation {
                operation_id: SessionId::new().to_string(),
                expected_revision: view.revision,
            },
            input,
        };
        self.pending_operations
            .insert(interaction_id.to_owned(), operation.clone());
        Ok(Some(operation))
    }

    fn accept_receipt(
        &mut self,
        receipt: DurableInteractionReceipt,
    ) -> Result<(), InteractionControllerError> {
        receipt.validate()?;
        let id = &receipt.input.binding.exchange_id;
        if self.pending_operations.get(id) != Some(&receipt.input) {
            return Err(InteractionControllerError::Conflict);
        }
        if self
            .durable
            .get(id)
            .is_some_and(|current| current.binding != receipt.view.binding)
        {
            return Err(InteractionControllerError::Conflict);
        }
        // A retained retry receipt is the original successor, not necessarily the
        // newest committed view already discovered from another consumer.
        if self
            .durable
            .get(id)
            .is_none_or(|current| current.revision <= receipt.view.revision)
        {
            self.durable.insert(id.clone(), receipt.view);
        }
        self.pending_operations.remove(id);
        Ok(())
    }
}

impl HyperChadAppState {
    // None means discovery explicitly selected the legacy Unsupported route.
    async fn durable_interaction_input(
        &self,
        session_id: SessionId,
        interaction_id: &str,
        input: bcode_tool::InteractionInput,
    ) -> Result<bool, ClientError> {
        // Focus belongs to the attachment, never to durable semantic recovery.
        if matches!(
            input,
            bcode_tool::InteractionInput::Focus { .. } | bcode_tool::InteractionInput::Blur { .. }
        ) {
            let mut controllers = self
                .interaction_controllers
                .lock()
                .map_err(|_| durable_failure(InteractionControllerError::Unavailable))?;
            return if controllers.durable_sessions.contains(&session_id) {
                controllers
                    .attachment_focus_input(interaction_id, &input)
                    .map_err(durable_failure)?;
                Ok(true)
            } else if controllers.legacy_sessions.contains(&session_id) {
                Ok(false)
            } else {
                Err(durable_failure(InteractionControllerError::Unavailable))
            };
        }
        let operation = self
            .interaction_controllers
            .lock()
            .map_err(|_| durable_failure(InteractionControllerError::Unavailable))?
            .prepare_operation(session_id, interaction_id, input)
            .map_err(durable_failure)?;
        let Some(operation) = operation else {
            return Ok(false);
        };
        let consumer = self.client.interaction_controller_consumer().await?;
        // The retained operation survives uncertain delivery, including reconnect.
        let receipt = consumer
            .durable_input(operation)
            .await
            .map_err(durable_failure)?;
        self.interaction_controllers
            .lock()
            .map_err(|_| durable_failure(InteractionControllerError::Unavailable))?
            .accept_receipt(receipt)
            .map_err(durable_failure)?;
        Ok(true)
    }
}

#[cfg(test)]
mod durable_browser_consumer_tests {
    use super::*;

    fn committed(session_id: SessionId) -> DurableInteractionView {
        serde_json::from_value(serde_json::json!({
            "version":1,"binding":{"session_id":session_id.to_string(),"turn_id":"turn","invocation_id":"call",
                "request_sequence":1,"exchange_id":"exchange","tool_name":"tool","request_digest":"a".repeat(64),
                "exchange_schema_version":1,"capability":{"route":{"producer_id":"producer",
                    "exchange_schema":"request","min_schema_version":1,"max_schema_version":1,"interaction_kind":"kind"},
                    "checkpoint_schema":"checkpoint","checkpoint_version":1,"continuation_schema":"complete","continuation_version":1}},
            "revision":2,"snapshot":{"version":1,"exchange_id":"exchange","route":{"producer_id":"producer",
                "exchange_schema":"request","min_schema_version":1,"max_schema_version":1,"interaction_kind":"kind"},
                "schema_version":1,"revision":2,"snapshot":{"selected":["committed"]},"output":{"type":"none"}}
        })).unwrap()
    }

    fn query() -> DurableInteractionQuery {
        DurableInteractionQuery {
            limit: 1,
            after_event_sequence: None,
            expected_generation: None,
        }
    }

    #[test]
    fn restart_rehydrates_only_committed_public_selection_and_binding() {
        let session_id = SessionId::new();
        let committed = committed(session_id);
        let mut restarted = LocalInteractionControllers::default();
        let summaries = restarted
            .accept_page(
                session_id,
                &query(),
                DurableInteractionPage {
                    generation: 7,
                    views: vec![committed.clone()],
                    next_after_event_sequence: None,
                },
            )
            .unwrap();
        assert_eq!(
            summaries[0].snapshot.as_ref(),
            Some(&committed.snapshot.snapshot)
        );
        assert_eq!(summaries[0].producer_id.as_deref(), Some("producer"));
        let operation = restarted
            .prepare_operation(session_id, "exchange", bcode_tool::InteractionInput::Submit)
            .unwrap()
            .unwrap();
        assert_eq!(operation.binding, committed.binding);
        assert_eq!(operation.operation.expected_revision, 2);
        assert!(restarted.entries.is_empty());
    }

    #[test]
    fn uncertain_delivery_reuses_exact_operation_and_conflicting_edit_is_rejected() {
        let session_id = SessionId::new();
        let mut cache = LocalInteractionControllers::default();
        cache
            .accept_page(
                session_id,
                &query(),
                DurableInteractionPage {
                    generation: 7,
                    views: vec![committed(session_id)],
                    next_after_event_sequence: None,
                },
            )
            .unwrap();
        let first = cache
            .prepare_operation(session_id, "exchange", bcode_tool::InteractionInput::Submit)
            .unwrap()
            .unwrap();
        let retry = cache
            .prepare_operation(session_id, "exchange", bcode_tool::InteractionInput::Submit)
            .unwrap()
            .unwrap();
        assert_eq!(first, retry);
        assert_eq!(
            cache.prepare_operation(session_id, "exchange", bcode_tool::InteractionInput::Cancel),
            Err(InteractionControllerError::Conflict)
        );
        let mut terminal = committed(session_id);
        terminal.revision = 3;
        terminal.snapshot.revision = 3;
        terminal.snapshot.output = bcode_tool::InteractionOutput::Submitted {
            payload: serde_json::json!({"answer":"committed"}),
        };
        let mut receipt = DurableInteractionReceipt {
            version: 1,
            input: first.clone(),
            view: terminal.clone(),
        };
        receipt.input.operation.operation_id = "wrong-operation".into();
        assert_eq!(
            cache.accept_receipt(receipt),
            Err(InteractionControllerError::Conflict)
        );
        assert_eq!(cache.pending_operations["exchange"], first);
        cache
            .accept_receipt(DurableInteractionReceipt {
                version: 1,
                input: first,
                view: terminal,
            })
            .unwrap();
        assert!(cache.pending_operations.is_empty());
        assert!(durable_summary(&cache.durable["exchange"]).resolved);
        let terminal = cache.durable["exchange"].clone();
        let mut restarted = LocalInteractionControllers::default();
        let summaries = restarted
            .accept_page(
                session_id,
                &query(),
                DurableInteractionPage {
                    generation: 8,
                    views: vec![terminal],
                    next_after_event_sequence: None,
                },
            )
            .unwrap();
        assert!(summaries[0].resolved);
        assert_eq!(
            restarted.prepare_operation(
                session_id,
                "exchange",
                bcode_tool::InteractionInput::Submit
            ),
            Err(InteractionControllerError::NotPending)
        );
        assert!(cache.entries.is_empty());
    }

    #[test]
    fn none_and_redraw_are_acknowledged_only_by_matching_committed_receipts() {
        for output in [
            bcode_tool::InteractionOutput::None,
            bcode_tool::InteractionOutput::Redraw,
        ] {
            let session_id = SessionId::new();
            let mut cache = LocalInteractionControllers::default();
            cache
                .accept_page(
                    session_id,
                    &query(),
                    DurableInteractionPage {
                        generation: 1,
                        views: vec![committed(session_id)],
                        next_after_event_sequence: None,
                    },
                )
                .unwrap();
            let input = cache
                .prepare_operation(
                    session_id,
                    "exchange",
                    bcode_tool::InteractionInput::Activate {
                        control_id: bcode_tool::InteractionControlId::new("selection"),
                    },
                )
                .unwrap()
                .unwrap();
            assert_eq!(cache.durable["exchange"].revision, 2);
            let mut successor = committed(session_id);
            successor.revision = 3;
            successor.snapshot.revision = 3;
            successor.snapshot.output = output;
            successor.snapshot.snapshot = serde_json::json!({"selected":["new-committed"]});
            cache
                .accept_receipt(DurableInteractionReceipt {
                    version: 1,
                    input,
                    view: successor.clone(),
                })
                .unwrap();
            assert_eq!(cache.durable["exchange"], successor);
            assert!(!durable_summary(&successor).resolved);
            let mut rejoined = LocalInteractionControllers::default();
            let summaries = rejoined
                .accept_page(
                    session_id,
                    &query(),
                    DurableInteractionPage {
                        generation: 2,
                        views: vec![successor.clone()],
                        next_after_event_sequence: None,
                    },
                )
                .unwrap();
            assert_eq!(
                summaries[0].snapshot.as_ref(),
                Some(&successor.snapshot.snapshot)
            );
        }
    }

    #[test]
    fn disabled_discovery_does_not_discard_an_uncertain_operation_after_page_eviction() {
        let session_id = SessionId::new();
        let mut cache = LocalInteractionControllers::default();
        cache
            .accept_page(
                session_id,
                &query(),
                DurableInteractionPage {
                    generation: 1,
                    views: vec![committed(session_id)],
                    next_after_event_sequence: None,
                },
            )
            .unwrap();
        let input = cache
            .prepare_operation(session_id, "exchange", bcode_tool::InteractionInput::Submit)
            .unwrap()
            .unwrap();
        cache
            .accept_page(
                session_id,
                &query(),
                DurableInteractionPage {
                    generation: 2,
                    views: Vec::new(),
                    next_after_event_sequence: None,
                },
            )
            .unwrap();
        assert_eq!(
            cache.discovery_failure(session_id, InteractionControllerError::Unsupported),
            Err(InteractionControllerError::Unavailable)
        );
        assert_eq!(
            cache.prepare_operation(session_id, "exchange", bcode_tool::InteractionInput::Submit),
            Ok(Some(input))
        );
        assert!(cache.legacy_sessions.is_empty());
    }

    #[test]
    fn discovery_preserves_exact_budget_and_generation_and_missing_checkpoint_never_falls_back() {
        let session_id = SessionId::new();
        let mut cache = LocalInteractionControllers::default();
        assert_eq!(
            cache.prepare_operation(session_id, "missing", bcode_tool::InteractionInput::Submit),
            Err(InteractionControllerError::Unavailable)
        );
        let page = DurableInteractionPage {
            generation: 7,
            views: vec![committed(session_id)],
            next_after_event_sequence: Some(3),
        };
        let mut invalid = query();
        invalid.limit = 0;
        assert_eq!(
            cache.accept_page(session_id, &invalid, page.clone()),
            Err(InteractionControllerError::LimitExceeded)
        );
        invalid.limit = 101;
        assert_eq!(
            cache.accept_page(session_id, &invalid, page.clone()),
            Err(InteractionControllerError::LimitExceeded)
        );
        cache
            .accept_page(session_id, &query(), page.clone())
            .unwrap();
        let continuation = cache.durable_queries[&session_id].clone();
        assert_eq!(continuation.limit, 1);
        assert_eq!(continuation.expected_generation, Some(7));
        assert_eq!(continuation.after_event_sequence, Some(3));
        let mut stale = page.clone();
        stale.generation = 8;
        stale.next_after_event_sequence = Some(4);
        assert_eq!(
            cache.accept_page(session_id, &continuation, stale),
            Err(InteractionControllerError::Conflict)
        );
        let mut oversized = page;
        oversized.views.push(committed(session_id));
        assert_eq!(
            cache.accept_page(session_id, &query(), oversized),
            Err(InteractionControllerError::LimitExceeded)
        );
        assert_eq!(
            cache.prepare_operation(session_id, "missing", bcode_tool::InteractionInput::Submit),
            Err(InteractionControllerError::Unavailable)
        );
        assert!(cache.entries.is_empty());
        for failure in [
            InteractionControllerError::Unavailable,
            InteractionControllerError::InvalidContract,
            InteractionControllerError::Conflict,
        ] {
            assert_eq!(cache.discovery_failure(session_id, failure), Err(failure));
            assert_eq!(
                cache.prepare_operation(
                    session_id,
                    "missing",
                    bcode_tool::InteractionInput::Submit
                ),
                Err(InteractionControllerError::Unavailable)
            );
        }
        assert_eq!(
            cache.discovery_failure(session_id, InteractionControllerError::Unsupported),
            Err(InteractionControllerError::Unavailable)
        );
        let mut disabled = LocalInteractionControllers::default();
        disabled
            .discovery_failure(session_id, InteractionControllerError::Unsupported)
            .unwrap();
        assert_eq!(
            disabled.prepare_operation(session_id, "legacy", bcode_tool::InteractionInput::Submit),
            Ok(None)
        );
        // A subsequent missing/corrupt response must revoke legacy admission too.
        assert_eq!(
            disabled.discovery_failure(session_id, InteractionControllerError::Unavailable),
            Err(InteractionControllerError::Unavailable)
        );
        assert_eq!(
            disabled.prepare_operation(session_id, "legacy", bcode_tool::InteractionInput::Submit),
            Err(InteractionControllerError::Unavailable)
        );
    }
}

async fn hydrate_pending_interactions(
    client: &BcodeClient,
    session_id: SessionId,
    view: &mut SessionView,
    interaction_controllers: &Arc<Mutex<LocalInteractionControllers>>,
) -> Result<(), ClientError> {
    {
        // Invalidate legacy admission before discovery, including on unavailable transport.
        let mut controllers = interaction_controllers
            .lock()
            .map_err(|_| durable_failure(InteractionControllerError::Unavailable))?;
        controllers.legacy_sessions.remove(&session_id);
    }
    let consumer = client.interaction_controller_consumer().await?;
    let query = interaction_controllers
        .lock()
        .map_err(|_| durable_failure(InteractionControllerError::Unavailable))?
        .durable_queries
        .get(&session_id)
        .cloned()
        .unwrap_or(DurableInteractionQuery {
            limit: 100,
            after_event_sequence: None,
            expected_generation: None,
        });
    match consumer
        .durable_controllers(session_id.to_string(), query.clone())
        .await
    {
        Ok(page) => {
            let summaries = interaction_controllers
                .lock()
                .map_err(|_| durable_failure(InteractionControllerError::Unavailable))?
                .accept_page(session_id, &query, page)
                .map_err(durable_failure)?;
            for summary in &summaries {
                view.upsert_interaction(summary.clone());
            }
            view.set_pending_interactions(summaries);
            return Ok(());
        }
        Err(error) => interaction_controllers
            .lock()
            .map_err(|_| durable_failure(InteractionControllerError::Unavailable))?
            .discovery_failure(session_id, error)
            .map_err(durable_failure)?,
    }
    let exchanges = client.list_pending_tool_exchanges().await?;
    let pending_ids = exchanges
        .iter()
        .map(|pending| pending.request.exchange_id.as_str())
        .collect::<BTreeSet<_>>();
    retire_stale_interaction_controllers(interaction_controllers, &pending_ids)?;
    for request in exchanges
        .into_iter()
        .filter(|request| request.native_request.is_none() && request.is_addressed_to(session_id))
    {
        let exchange = request.request;
        let interaction_id = exchange.exchange_id.clone();
        let snapshot = local_interaction_snapshot(&exchange, interaction_controllers)?;
        let adapter = local_interaction_adapter(&exchange);
        let validation_error = local_interaction_validation_error(&snapshot, adapter.as_ref());
        let kind = adapter.as_ref().map_or_else(
            || exchange.schema.clone(),
            |adapter| adapter.interaction_kind.clone(),
        );
        let state = if validation_error.is_some() {
            bcode_session_view_models::InteractionViewState::ValidationError
        } else {
            bcode_session_view_models::InteractionViewState::Pending
        };
        let status_detail = validation_error;
        view.upsert_interaction(InteractionViewSummary {
            producer_id: Some(exchange.producer_id.clone()),
            exchange_schema: Some(exchange.schema.clone()),
            exchange_schema_version: Some(exchange.schema_version),
            interaction_id,
            kind,
            tool_call_id: Some(exchange.invocation_id),
            title: Some(exchange.producer_id),
            required: exchange.response_policy
                == bcode_session_models::ToolExchangeResponsePolicy::Required,
            snapshot: Some(snapshot),
            state,
            status_detail,
            resolved: false,
            resolution: None,
        });
    }
    Ok(())
}

#[cfg(feature = "static-bundled-question-plugin")]
fn local_interaction_adapters()
-> Vec<bcode_plugin_sdk::interaction::PluginInteractionAdapterCapability> {
    bcode_bundled_plugins::interaction_adapters("web")
}

#[cfg(not(feature = "static-bundled-question-plugin"))]
const fn local_interaction_adapters()
-> Vec<bcode_plugin_sdk::interaction::PluginInteractionAdapterCapability> {
    Vec::new()
}

#[cfg(feature = "static-bundled-question-plugin")]
fn local_interaction_adapter(
    exchange: &bcode_session_models::ToolExchangeRequest,
) -> Option<bcode_plugin_sdk::interaction::PluginInteractionAdapterCapability> {
    bcode_bundled_plugins::interaction_adapter(
        &exchange.producer_id,
        &exchange.schema,
        exchange.schema_version,
        "web",
    )
}

#[cfg(not(feature = "static-bundled-question-plugin"))]
const fn local_interaction_adapter(
    _exchange: &bcode_session_models::ToolExchangeRequest,
) -> Option<bcode_plugin_sdk::interaction::PluginInteractionAdapterCapability> {
    None
}

fn local_interaction_controller(
    exchange: &bcode_session_models::ToolExchangeRequest,
) -> Result<Option<bcode_plugin_sdk::interaction::BoxedPluginInteractionController>, ClientError> {
    let Some(adapter) = local_interaction_adapter(exchange) else {
        return Ok(None);
    };
    let registry = local_interaction_registry(&exchange.producer_id)
        .ok_or_else(|| ClientError::Protocol("interaction controller is unavailable".to_owned()))?;
    registry
        .open(&adapter.interaction_kind, exchange.payload.clone())
        .map(Some)
        .map_err(|_| {
            ClientError::Protocol("interaction controller initialization failed".to_owned())
        })
}

#[cfg(feature = "static-bundled-question-plugin")]
fn local_interaction_registry(
    producer_id: &str,
) -> Option<bcode_plugin_sdk::interaction::PluginInteractionRegistry> {
    bcode_bundled_plugins::interaction_registry(producer_id)
}

#[cfg(not(feature = "static-bundled-question-plugin"))]
const fn local_interaction_registry(
    _producer_id: &str,
) -> Option<bcode_plugin_sdk::interaction::PluginInteractionRegistry> {
    None
}

const fn hyperchad_projection_window_request() -> ProjectionWindowRequest {
    hyperchad_projection_window_request_for_anchor(
        ProjectionWindowAnchor::Latest,
        ProjectionWindowDirection::Backward,
    )
}

const fn hyperchad_projection_window_request_for_anchor(
    anchor: ProjectionWindowAnchor,
    direction: ProjectionWindowDirection,
) -> ProjectionWindowRequest {
    ProjectionWindowRequest {
        projection: SessionProjectionKind::Transcript,
        anchor,
        direction,
        target: ProjectionWindowTarget {
            min_items: Some(64),
            min_estimated_rows: None,
            min_bytes: None,
            width_columns: None,
        },
        limits: ProjectionWindowLimits {
            max_items: INITIAL_HISTORY_EVENT_LIMIT,
            max_events_scanned: INITIAL_HISTORY_EVENT_LIMIT.saturating_mul(4),
            max_bytes: 2 * 1024 * 1024,
        },
    }
}

async fn attach_hyperchad_projection_window_with_request(
    connection: &mut bcode_client::ClientConnection,
    session_id: SessionId,
    request: ProjectionWindowRequest,
) -> Result<AttachedSessionHistory, ClientError> {
    connection
        .attach_session_projection_window_with_input_history(session_id, request)
        .await
}

fn apply_projection_window_metadata_to_view(
    view: &mut SessionView,
    projection_window: Option<&ProjectionWindow>,
) {
    view.set_history_window_metadata(
        projection_window.and_then(|window| window.source_range.map(|range| range.start_sequence)),
        projection_window.and_then(|window| window.source_range.map(|range| range.end_sequence)),
        projection_window.is_some_and(|window| window.has_older),
        projection_window.is_some_and(|window| window.has_newer),
    );
}

fn apply_projection_window_metadata(
    snapshot: &mut SessionViewSnapshot,
    projection_window: Option<&ProjectionWindow>,
) {
    if let Some(window) = projection_window {
        snapshot.transcript.source_start_sequence =
            window.source_range.map(|range| range.start_sequence);
        snapshot.transcript.source_end_sequence =
            window.source_range.map(|range| range.end_sequence);
        snapshot.transcript.has_older_history = window.has_older;
        snapshot.transcript.has_newer_history = window.has_newer;
    }
}

fn catalog_view_status(
    status: bcode_ipc::SessionCatalogStatus,
) -> bcode_session_view_models::SessionCatalogViewStatus {
    match status {
        bcode_ipc::SessionCatalogStatus::NotStarted => {
            bcode_session_view_models::SessionCatalogViewStatus::NotStarted
        }
        bcode_ipc::SessionCatalogStatus::Loading => {
            bcode_session_view_models::SessionCatalogViewStatus::Loading
        }
        bcode_ipc::SessionCatalogStatus::Loaded => {
            bcode_session_view_models::SessionCatalogViewStatus::Loaded
        }
        bcode_ipc::SessionCatalogStatus::Degraded(message) => {
            bcode_session_view_models::SessionCatalogViewStatus::Degraded(message)
        }
        bcode_ipc::SessionCatalogStatus::Failed(message) => {
            bcode_session_view_models::SessionCatalogViewStatus::Failed(message)
        }
    }
}

fn snapshot_from_view(
    view: &SessionView,
    attached: &AttachedSessionHistory,
) -> SessionViewSnapshot {
    let mut snapshot = view.snapshot().clone();
    apply_projection_window_metadata(&mut snapshot, attached.projection_window.as_ref());
    snapshot.connection_status = bcode_session_view_models::SessionConnectionViewStatus::Attached;
    snapshot.session_id = Some(attached.session.id);
    snapshot.title = attached.session.title().map(ToOwned::to_owned);
    snapshot.working_directory = Some(attached.session.working_directory.clone());
    snapshot.composer.draft = attached.draft.clone().unwrap_or_default();
    snapshot.composer.can_submit = true;
    snapshot.session_summary = Some(attached.session.clone());
    snapshot
}

/// Build a renderer-neutral snapshot from bounded daemon attach history.
#[must_use]
pub fn snapshot_from_attached_history(attached: &AttachedSessionHistory) -> SessionViewSnapshot {
    let view = view_from_attached_history(attached);
    snapshot_from_view(&view, attached)
}

fn client_error_message(error: &ClientError) -> String {
    match error {
        ClientError::Transport(_) | ClientError::Codec(_) | ClientError::DaemonStart(_) => {
            "The local Bcode service is unavailable. Check that it is running, then try again."
                .to_owned()
        }
        ClientError::ConnectTimeout { .. }
        | ClientError::RequestTimeout { .. }
        | ClientError::DaemonStartupTimeout { .. } => {
            "The local Bcode service did not respond in time. Try again.".to_owned()
        }
        ClientError::IncompatibleDaemon { .. } => {
            "The running Bcode service is incompatible with this application. Restart Bcode and try again."
                .to_owned()
        }
        ClientError::Protocol(_) | ClientError::UnexpectedResponse | ClientError::UnexpectedEnvelope => {
            "The local Bcode service returned an unexpected response. Restart Bcode and try again."
                .to_owned()
        }
        ClientError::WorktreeCreate { message, .. } => message.clone(),
        ClientError::DaemonStopped { .. } => {
            "The local Bcode service stopped while idle. Try again to start it.".to_owned()
        }
        ClientError::Server { code, .. } => match code.as_str() {
            "session_not_found" => "This session is no longer available.".to_owned(),
            "session_active_elsewhere" => {
                "This session is owned by another Bcode daemon or storage writer and cannot perform that action here."
                    .to_owned()
            }
            "session_repair_required" | "projection_stale" => {
                "This session needs repair before its full history is available.".to_owned()
            }
            "session_unavailable" | "session_writer_incompatible" => {
                "This session is temporarily unavailable.".to_owned()
            }
            "session_requires_features" => {
                "This session needs a newer Bcode build to change it.".to_owned()
            }
            "daemon_busy" => "Bcode is busy. Wait a moment, then try again.".to_owned(),
            _ => "The action could not be completed. Try again.".to_owned(),
        },
    }
}

#[cfg(feature = "renderer-html-actix")]
fn artifact_read_error_message(error: &ClientError) -> &'static str {
    match error {
        ClientError::Server { code, .. }
            if matches!(
                code.as_str(),
                "artifact_not_found" | "artifact_unavailable" | "artifact_read_failed"
            ) =>
        {
            "Image preview is unavailable. The session artifact may need to be regenerated."
        }
        _ => "Image preview is temporarily unavailable.",
    }
}

/// Build a state-backed application router.
#[must_use]
pub fn router_from_state(state: HyperChadAppState) -> Router {
    let root_state = state.clone();
    let session_state = state.clone();
    let submit_state = state.clone();
    let cancel_state = state.clone();
    let draft_state = state.clone();
    let permission_state = state.clone();
    let permission_batch_state = state.clone();
    let history_state = state.clone();
    #[cfg(feature = "renderer-html-actix")]
    let artifact_state = state.clone();
    let prepare_resume_state = state.clone();
    let resume_state = state.clone();
    let cancel_pending_state = state.clone();
    let interaction_state = state.clone();
    let router = browser_api::with_routes(Router::new(), state)
        .with_route("/", move |request| {
            let state = root_state.clone();
            async move {
                if state.authorizes(&request) {
                    state.render_initial().await
                } else {
                    unauthorized_page()
                }
            }
        })
        .with_route(
            RoutePath::LiteralPrefix("/session/".to_string()),
            move |request| {
                let state = session_state.clone();
                async move {
                    if state.authorizes(&request) {
                        state.render_session_request(&request).await
                    } else {
                        unauthorized_page()
                    }
                }
            },
        )
        .with_route("/actions/submit-message", move |request| {
            let state = submit_state.clone();
            async move { state.handle_submit_message(request).await }
        })
        .with_route("/actions/prepare-submission-resume", move |request| {
            let state = prepare_resume_state.clone();
            async move { state.handle_queue_recovery(request, false, false).await }
        })
        .with_route("/actions/resume-submission", move |request| {
            let state = resume_state.clone();
            async move { state.handle_queue_recovery(request, true, false).await }
        })
        .with_route("/actions/cancel-pending-submission", move |request| {
            let state = cancel_pending_state.clone();
            async move { state.handle_queue_recovery(request, false, true).await }
        })
        .with_route("/actions/cancel-turn", move |request| {
            let state = cancel_state.clone();
            async move { state.handle_cancel_turn(request).await }
        })
        .with_route(
            RoutePath::LiteralPrefix("/actions/update-draft/".to_string()),
            move |request| {
                let state = draft_state.clone();
                async move { state.handle_update_draft(request).await }
            },
        )
        .with_route("/actions/permission", move |request| {
            let state = permission_state.clone();
            async move { state.handle_permission(request).await }
        })
        .with_route("/actions/permission-batch", move |request| {
            let state = permission_batch_state.clone();
            async move { state.handle_permission_batch(request).await }
        })
        .with_route("/actions/history-window", move |request| {
            let state = history_state.clone();
            async move { Box::pin(state.handle_history_window(request)).await }
        })
        .with_route("/actions/interaction", move |request| {
            let state = interaction_state.clone();
            async move { Box::pin(state.handle_interaction(request)).await }
        });
    #[cfg(feature = "renderer-html-actix")]
    let router = router.with_route(
        RoutePath::LiteralPrefix("/artifacts/".to_owned()),
        move |request| {
            let state = artifact_state.clone();
            async move { state.handle_artifact(request).await }
        },
    );
    router
}

impl HyperChadAppState {
    /// Check that a page can open `session_id`.
    ///
    /// # Errors
    ///
    /// Returns the user-facing reason when the daemon cannot be reached or does not open the
    /// session.
    pub async fn check_session_opens(&self, session_id: SessionId) -> Result<(), String> {
        self.session_snapshot(session_id)
            .await
            .map(|_| ())
            .map_err(|error| client_error_message(&error))
    }

    async fn render_initial(&self) -> hyperchad::template::Containers {
        match self.initial_state().await {
            Ok((mut snapshot, sessions)) => {
                if let Some(session_id) = snapshot.session_id {
                    self.ensure_session_watcher(session_id);
                } else {
                    snapshot.connection_status =
                        bcode_session_view_models::SessionConnectionViewStatus::Connected;
                }
                self.render_home(&snapshot, &sessions)
            }
            Err(error) => error_page(&client_error_message(&error)),
        }
    }

    async fn render_session_request(
        &self,
        request: &RouteRequest,
    ) -> hyperchad::template::Containers {
        let session_list = match self.client.list_sessions_with_status().await {
            Ok(list) => list,
            Err(error) => return error_page(&client_error_message(&error)),
        };
        let catalog_status = catalog_view_status(session_list.catalog_status);
        let sessions = session_list.sessions;
        let Some(session_id) = session_id_from_path(&request.path) else {
            return error_page("invalid session path");
        };
        self.render_session(session_id, &sessions, catalog_status)
            .await
    }

    /// Run a `/native` command against the open managed external session.
    async fn handle_native_command(
        &self,
        session_id: Option<SessionId>,
        text: &str,
    ) -> hyperchad::template::Containers {
        let Some(session_id) = session_id else {
            return error_page("Open a managed external session before using /native");
        };
        let message = match self.client.managed_session_command(session_id, text).await {
            Ok(message) => message,
            Err(error) => client_error_message(&error),
        };
        self.render_session_or_initial(Some(session_id), &message)
            .await
    }

    async fn handle_submit_message(
        &self,
        request: RouteRequest,
    ) -> hyperchad::template::Containers {
        if !self.authorizes(&request) {
            return unauthorized_page();
        }
        let Ok(form) = request.parse_form::<PromptForm>() else {
            return error_page(
                "The submitted form could not be read. Review the fields and try again.",
            );
        };
        if form
            .managed_request
            .as_ref()
            .is_some_and(|value| value.len() > bcode_harness_models::MAX_HARNESS_WIRE_BYTES)
            || form.text.len() > bcode_harness_models::MAX_HARNESS_TEXT_BYTES
        {
            return error_page("Native submission exceeds the bounded request budget");
        }
        let session_id = form.session_id.as_deref().and_then(parse_session_id);
        if form.managed_request.is_none() && form.text.split_whitespace().next() == Some("/native")
        {
            return self.handle_native_command(session_id, &form.text).await;
        }
        if form.text.trim().is_empty() {
            return self
                .render_session_or_initial(session_id, "prompt cannot be empty")
                .await;
        }
        if form.managed_request.is_none()
            && let Some(session_id) = session_id
        {
            let retained = self
                .managed_composer_pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&session_id)
                .cloned();
            if let Some(retained) = retained {
                return self.managed_composer_confirmation(&retained,
                        "Native input is already prepared or unresolved. Retry only this exact captured attempt.");
            }
        }
        if let Some(encoded) = form.managed_request.as_deref() {
            return self
                .submit_retained_html_composer(&form, session_id, encoded)
                .await;
        }
        if let Some(session_id) = session_id {
            let identities = (form.submission_id.clone(), form.submission_id.clone());
            let steering = form.placement == PromptPlacementView::Steering;
            // Ordinary input steers when the harness can and is otherwise queued for the next
            // native turn; steering an explicitly named native turn stays exact or refused.
            let prepared = if form.expected_native_turn_id.is_some() {
                self.client
                    .prepare_managed_composer_submission(
                        session_id,
                        identities,
                        form.text.clone(),
                        steering,
                        form.expected_native_turn_id.clone(),
                    )
                    .await
                    .map(|prepared| prepared.map(|retained| (retained, None)))
            } else {
                self.client
                    .prepare_managed_composer_send(
                        session_id,
                        identities,
                        form.text.clone(),
                        steering,
                        None,
                    )
                    .await
            };
            match prepared {
                Ok(Some((retained, fallback))) => {
                    let notice = fallback.map_or_else(
                        || "Confirm native input. The exact target and attempt are retained; Send does not imply settlement.".to_owned(),
                        |reason| format!("Confirm native input, queued as a follow-up: {reason}. The exact target and attempt are retained; Send does not imply settlement."),
                    );
                    return self.managed_composer_confirmation(&retained, &notice);
                }
                Ok(None) if form.native_only => {
                    return error_page("Native target unavailable; no model fallback");
                }
                Ok(None) => {}
                Err(error) => {
                    return self
                        .render_session_or_initial(Some(session_id), &client_error_message(&error))
                        .await;
                }
            }
        }
        self.submit_model_html_composer(form, session_id).await
    }

    async fn submit_model_html_composer(
        &self,
        form: PromptForm,
        session_id: Option<SessionId>,
    ) -> hyperchad::template::Containers {
        let launch_working_directory = session_id
            .is_none()
            .then(|| self.launch_working_directory.as_ref().clone());
        let action = SessionViewAction::SubmitMessage {
            submission_id: bcode_session_models::SubmissionId(form.submission_id),
            session_id,
            launch_working_directory,
            text: form.text,
            placement: form.placement,
            execution: Box::default(),
        };
        match execute_session_view_action(&self.client, action).await {
            Ok(bcode_session_view_models::SessionViewActionOutcome::SubmissionAccepted {
                session_id,
                ..
            }) => {
                self.render_session_or_initial(
                    Some(session_id),
                    "submission accepted; activation pending",
                )
                .await
            }
            Ok(bcode_session_view_models::SessionViewActionOutcome::MessageAccepted {
                session_id,
                queue_position,
                disposition,
                ..
            }) => {
                let status = message_acceptance_status(disposition, queue_position);
                self.render_session_or_initial(Some(session_id), &status)
                    .await
            }
            Ok(_) => {
                self.render_session_or_initial(session_id, "message accepted")
                    .await
            }
            Err(error) => {
                self.render_session_or_initial(session_id, &client_error_message(&error))
                    .await
            }
        }
    }

    async fn submit_retained_html_composer(
        &self,
        form: &PromptForm,
        session_id: Option<SessionId>,
        encoded: &str,
    ) -> hyperchad::template::Containers {
        let Ok(retained) =
            serde_json::from_str::<bcode_session_models::ExternalHarnessRequest>(encoded)
        else {
            return error_page("Invalid retained native submission");
        };
        let bcode_session_models::ExternalHarnessRequestKind::Submit { submission, .. } =
            &retained.kind
        else {
            return error_page("Expected a retained native submission");
        };
        if Some(submission.session_id.as_str()) != form.session_id.as_deref()
            || submission.submission_id != form.submission_id
            || submission.text != form.text
        {
            return error_page("Retained native submission does not match the form");
        }
        if let Err(reason) = self.retain_managed_composer(&retained) {
            return error_page(reason);
        }
        let response = self
            .client
            .submit_managed_composer_request(retained.clone())
            .await;
        let status = match response {
            Ok(response) => match response.kind {
                bcode_session_models::ExternalHarnessResponseKind::Receipt(receipt)
                    if receipt.state != bcode_harness_models::HarnessDeliveryState::Uncertain
                        && receipt.state
                            != bcode_harness_models::HarnessDeliveryState::DeliveryAttempted =>
                {
                    if let Some(session_id) = session_id {
                        self.managed_composer_pending
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remove(&session_id);
                    }
                    return self.render_session_or_initial(session_id,
                            &format!("Native delivery {:?}; not native settlement or assignment completion", receipt.state)).await;
                }
                _ => "Native delivery unresolved. Only the exact retained input may be retried."
                    .to_owned(),
            },
            Err(_) => "Native delivery unresolved. Only the exact retained input may be retried."
                .to_owned(),
        };
        self.managed_composer_confirmation(&retained, &status)
    }

    fn retain_managed_composer(
        &self,
        retained: &bcode_session_models::ExternalHarnessRequest,
    ) -> Result<(), &'static str> {
        retained
            .request()
            .map_err(|_| "Invalid native composer envelope")?
            .validate()
            .map_err(|_| "Invalid native composer envelope")?;
        let bcode_session_models::ExternalHarnessRequestKind::Submit { submission, .. } =
            &retained.kind
        else {
            return Err("Expected native composer submission");
        };
        let session_id = submission
            .session_id
            .parse::<SessionId>()
            .map_err(|_| "Invalid native session")?;
        let mut pending = self
            .managed_composer_pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(previous) = pending.get(&session_id) {
            if previous != retained {
                return Err(
                    "Another native attempt is unresolved; inspect the retained confirmation before sending",
                );
            }
        } else {
            if pending.len() >= 128 {
                return Err("Native confirmation limit reached; unresolved input was not replaced");
            }
            pending.insert(session_id, retained.clone());
        }
        drop(pending);
        Ok(())
    }

    fn managed_composer_confirmation(
        &self,
        retained: &bcode_session_models::ExternalHarnessRequest,
        status: &str,
    ) -> hyperchad::template::Containers {
        use bcode_hyperchad_ui::context::PresentationContext as _;
        let bcode_session_models::ExternalHarnessRequestKind::Submit { submission, .. } =
            &retained.kind
        else {
            return error_page("Invalid native submission confirmation");
        };
        if let Err(reason) = self.retain_managed_composer(retained) {
            return error_page(reason);
        }
        let Ok(encoded) = serde_json::to_string(retained) else {
            return error_page("Native confirmation unavailable");
        };
        #[cfg(feature = "renderer-html-actix")]
        let context = html_actix::HtmlActixPresentationContext::new(Arc::clone(&self.access_token));
        #[cfg(not(feature = "renderer-html-actix"))]
        let context = bcode_hyperchad_ui::context::StaticPresentationContext;
        hyperchad::template::container! {
            div #bcode-web-shell {
                h2 { "Managed native input" }
                div { (status) }
                div { (format!("Generation {} · submission {} · attempt {} · {:?}", submission.generation, submission.submission_id, submission.attempt_id, submission.placement)) }
                div white-space="preserve-wrap" { (&submission.text) }
                form hx-post=(context.action_target(bcode_hyperchad_ui::context::PresentationAction::SubmitMessage)) hx-target="#bcode-web-shell" hx-swap=this {
                    input type=hidden name="session_id" value=(&submission.session_id);
                    input type=hidden name="submission_id" value=(&submission.submission_id);
                    input type=hidden name="text" value=(&submission.text);
                    input type=hidden name="managed_request" value=(encoded);
                    button type=submit { "Send exact retained native input" }
                }
                div { "After an ambiguous response, retry this same form; do not create another attempt." }
            }
        }
    }

    async fn handle_cancel_turn(&self, request: RouteRequest) -> hyperchad::template::Containers {
        if !self.authorizes(&request) {
            return unauthorized_page();
        }
        let Ok(form) = request.parse_form::<CancelTurnForm>() else {
            return error_page(
                "The submitted form could not be read. Review the fields and try again.",
            );
        };
        let Some(session_id) = parse_session_id(&form.session_id) else {
            return error_page("invalid session id");
        };
        let action = SessionViewAction::CancelTurn {
            session_id,
            clear_queue: form.clear_queue,
        };
        match execute_session_view_action(&self.client, action).await {
            Ok(_) => {
                self.render_session_or_initial(Some(session_id), "turn cancelled")
                    .await
            }
            Err(error) => {
                self.render_session_or_initial(Some(session_id), &client_error_message(&error))
                    .await
            }
        }
    }

    async fn handle_queue_recovery(
        &self,
        request: RouteRequest,
        resume: bool,
        cancel: bool,
    ) -> hyperchad::template::Containers {
        if !self.authorizes(&request) {
            return unauthorized_page();
        }
        let Ok(form) = request.parse_form::<QueueRecoveryForm>() else {
            return error_page("Invalid queue recovery form");
        };
        let Some(session_id) = parse_session_id(&form.session_id) else {
            return error_page("invalid session id");
        };
        let action = if resume {
            if !form.confirmed {
                return error_page("Confirm the displayed execution settings before resuming.");
            }
            let Ok(confirmation) = serde_json::from_str(&form.confirmation) else {
                return error_page("Invalid resume confirmation");
            };
            SessionViewAction::ResumeSubmission {
                session_id,
                confirmation,
                operation_id: form.operation_id,
            }
        } else if cancel {
            SessionViewAction::CancelPendingSubmission {
                session_id,
                submission_id: bcode_session_models::SubmissionId(form.submission_id),
                expected_accepted_sequence: form.expected_accepted_sequence,
                operation_id: form.operation_id,
            }
        } else {
            SessionViewAction::PrepareSubmissionResume {
                session_id,
                submission_id: bcode_session_models::SubmissionId(form.submission_id),
                expected_accepted_sequence: form.expected_accepted_sequence,
            }
        };
        match execute_session_view_action(&self.client, action).await {
            Ok(bcode_session_view_models::SessionViewActionOutcome::SubmissionResumePrepared {
                confirmation,
            }) => {
                use bcode_hyperchad_ui::context::PresentationContext as _;
                let settings = bcode_session_view_models::submission_resume_settings(&confirmation);
                let Ok(encoded) = serde_json::to_string(&confirmation) else {
                    return error_page("Resume confirmation unavailable");
                };
                let operation_id = SessionId::new().to_string();
                #[cfg(feature = "renderer-html-actix")]
                let context =
                    html_actix::HtmlActixPresentationContext::new(Arc::clone(&self.access_token));
                #[cfg(not(feature = "renderer-html-actix"))]
                let context = bcode_hyperchad_ui::context::StaticPresentationContext;
                hyperchad::template::container! {
                    div #bcode-web-shell {
                        h2 { "Confirm queued message resume" }
                        div white-space="preserve-wrap" { (settings) }
                        form hx-post=(context.action_target(bcode_hyperchad_ui::context::PresentationAction::ResumeSubmission)) hx-target="#bcode-web-shell" hx-swap=this {
                            input type=hidden name="session_id" value=(session_id.to_string());
                            input type=hidden name="confirmation" value=(encoded);
                            input type=hidden name="operation_id" value=(operation_id);
                            input type=hidden name="confirmed" value="true";
                            button type=submit { "Confirm settings and resume this message" }
                        }
                        anchor href=(context.session_target(session_id)) { "Back without resuming" }
                    }
                }
            }
            Ok(_) => {
                self.render_session_or_initial(Some(session_id), "Queued message updated")
                    .await
            }
            Err(error) => {
                self.render_session_or_initial(Some(session_id), &client_error_message(&error))
                    .await
            }
        }
    }

    async fn handle_update_draft(&self, request: RouteRequest) -> hyperchad::template::Containers {
        if !self.authorizes(&request) {
            return unauthorized_page();
        }
        let Some(session_id) = request
            .path
            .strip_prefix("/actions/update-draft/")
            .and_then(parse_session_id)
        else {
            return error_page("invalid session path");
        };
        let Ok(form) = request.parse_form::<UpdateDraftForm>() else {
            return error_page(
                "The submitted form could not be read. Review the fields and try again.",
            );
        };
        let action = SessionViewAction::UpdateDraft {
            scope: ComposerDraftViewScope::Session { session_id },
            text: form.text,
        };
        match execute_session_view_action(&self.client, action).await {
            Ok(_) => {
                self.render_session_or_initial(Some(session_id), "draft saved")
                    .await
            }
            Err(error) => {
                self.render_session_or_initial(Some(session_id), &client_error_message(&error))
                    .await
            }
        }
    }

    async fn handle_permission(&self, request: RouteRequest) -> hyperchad::template::Containers {
        if !self.authorizes(&request) {
            return unauthorized_page();
        }
        let Ok(form) = request.parse_form::<PermissionForm>() else {
            return error_page(
                "The submitted form could not be read. Review the fields and try again.",
            );
        };
        let (session_id, action) = match permission_action(form) {
            Ok(value) => value,
            Err(message) => return error_page(message),
        };
        match execute_session_view_action(&self.client, action).await {
            Ok(_) => {
                self.render_session_or_initial(Some(session_id), "permission resolved")
                    .await
            }
            Err(error) => {
                self.render_session_or_initial(Some(session_id), &client_error_message(&error))
                    .await
            }
        }
    }

    async fn handle_permission_batch(
        &self,
        request: RouteRequest,
    ) -> hyperchad::template::Containers {
        if !self.authorizes(&request) {
            return unauthorized_page();
        }
        let Ok(form) = request.parse_form::<PermissionBatchForm>() else {
            return error_page(
                "The submitted form could not be read. Review the fields and try again.",
            );
        };
        let (session_id, action) = match permission_batch_action(form) {
            Ok(value) => value,
            Err(message) => return error_page(message),
        };
        match execute_session_view_action(&self.client, action).await {
            Ok(bcode_session_view_models::SessionViewActionOutcome::PermissionBatchResolved {
                resolved_count,
            }) => {
                self.render_session_or_initial(
                    Some(session_id),
                    &format!("resolved {resolved_count} batched permissions"),
                )
                .await
            }
            Ok(_) => {
                self.render_session_or_initial(Some(session_id), "permission batch resolved")
                    .await
            }
            Err(error) => {
                self.render_session_or_initial(Some(session_id), &client_error_message(&error))
                    .await
            }
        }
    }

    async fn handle_history_window(
        &self,
        request: RouteRequest,
    ) -> hyperchad::template::Containers {
        if !self.authorizes(&request) {
            return unauthorized_page();
        }
        let Ok(form) = request.parse_form::<HistoryWindowForm>() else {
            return error_page(
                "The submitted form could not be read. Review the fields and try again.",
            );
        };
        let Some(session_id) = parse_session_id(&form.session_id) else {
            return error_page("invalid session id");
        };
        let (anchor, direction) = match form.direction {
            HistoryWindowDirection::Older => (
                ProjectionWindowAnchor::BeforeSequence(form.anchor_sequence),
                ProjectionWindowDirection::Backward,
            ),
            HistoryWindowDirection::Newer => (
                ProjectionWindowAnchor::AfterSequence(form.anchor_sequence),
                ProjectionWindowDirection::Forward,
            ),
        };
        let request = hyperchad_projection_window_request_for_anchor(anchor, direction);
        let mut connection = match self.client.connect("bcode-hyperchad-history").await {
            Ok(connection) => connection,
            Err(error) => return error_page(&client_error_message(&error)),
        };
        let attached = match attach_hyperchad_projection_window_with_request(
            &mut connection,
            session_id,
            request.clone(),
        )
        .await
        {
            Ok(attached) => attached,
            Err(error) => return error_page(&client_error_message(&error)),
        };
        let at_tail = attached
            .projection_window
            .as_ref()
            .is_none_or(|window| !window.has_newer);
        if at_tail {
            self.history_windows
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&session_id);
        } else {
            self.history_windows
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(session_id, request);
        }
        let session_list = match self.client.list_sessions_with_status().await {
            Ok(list) => list,
            Err(error) => return error_page(&client_error_message(&error)),
        };
        let sessions = session_list.sessions.clone();
        let mut snapshot = match session_view_from_attached_history(
            &self.client,
            attached,
            &self.interaction_controllers,
            self.reasoning_presentation_policy,
        )
        .await
        {
            Ok(snapshot) => snapshot,
            Err(error) => return error_page(&client_error_message(&error)),
        };
        snapshot.catalog_status = catalog_view_status(session_list.catalog_status);
        self.render_home(&snapshot, &sessions)
    }

    fn apply_local_interaction_input(
        &self,
        exchange: &bcode_session_models::ToolExchangeRequest,
        input: bcode_tool::InteractionInput,
    ) -> Result<Option<bcode_tool::InteractionOutput>, ClientError> {
        let mut controllers = self.interaction_controllers.lock().map_err(|_| {
            ClientError::Protocol("interaction controller state is unavailable".to_owned())
        })?;
        let output = controllers
            .controller_for(exchange)?
            .map(|controller| controller.handle_input(input));
        drop(controllers);
        Ok(output)
    }

    #[allow(clippy::too_many_lines)]
    async fn handle_interaction(&self, request: RouteRequest) -> hyperchad::template::Containers {
        if !self.authorizes(&request) {
            return unauthorized_page();
        }
        let Ok(form) = request.parse_form::<InteractionForm>() else {
            return error_page(
                "The submitted form could not be read. Review the fields and try again.",
            );
        };
        let Some(session_id) = parse_session_id(&form.session_id) else {
            return error_page("invalid session id");
        };
        let input = match interaction_input_from_form(&form) {
            Ok(input) => input,
            Err(message) => {
                return self
                    .render_session_or_initial(Some(session_id), &message)
                    .await;
            }
        };
        let interaction_id = form.interaction_id.clone();
        let Ok(semantic) = interaction_input_from_form(&form) else {
            return error_page("invalid interaction input");
        };
        // A retained network retry must reach its original receipt even after
        // terminal discovery no longer lists the exchange.
        let retry = match self.interaction_controllers.lock() {
            Ok(controllers) => controllers.pending_operations.contains_key(&interaction_id),
            Err(_) => return error_page("interaction controller state is unavailable"),
        };
        if !retry {
            // Rejoin obtains the binding from canonical discovery before legacy input.
            if let Err(error) = self.session_snapshot(session_id).await {
                return error_page(&client_error_message(&error));
            }
        }
        match self
            .durable_interaction_input(session_id, &interaction_id, semantic)
            .await
        {
            Ok(true) => return self.render_session_or_initial(Some(session_id), "").await,
            Err(error) => return error_page(&client_error_message(&error)),
            Ok(false) => {}
        }
        let exchanges = match self.client.list_pending_tool_exchanges().await {
            Ok(exchanges) => exchanges,
            Err(error) => {
                return self
                    .render_session_or_initial(Some(session_id), &client_error_message(&error))
                    .await;
            }
        };
        let Some(exchange) = exchanges
            .into_iter()
            .find(|pending| {
                pending.session_id == session_id && pending.request.exchange_id == interaction_id
            })
            .map(|pending| pending.request)
        else {
            return self
                .render_session_or_initial(Some(session_id), "interaction is no longer pending")
                .await;
        };
        // Fence controller mutation as well as the subsequent canonical resolution.
        let _submission = match InteractionSubmissionGuard::acquire(
            &self.interaction_submissions,
            &exchange.exchange_id,
        ) {
            Ok(guard) => guard,
            Err(InteractionSubmissionError::Unavailable) => {
                return error_page(
                    "Interaction submission state is unavailable. Reopen the frontend to retry.",
                );
            }
            Err(InteractionSubmissionError::Busy) => {
                return self
                    .render_interaction_status(
                        session_id,
                        &exchange.exchange_id,
                        bcode_session_view_models::InteractionViewState::Submitting,
                        "Interaction response is already being submitted.",
                    )
                    .await;
            }
        };
        let controller_output = match self.apply_local_interaction_input(&exchange, input) {
            Ok(output) => output,
            Err(error) => return error_page(&client_error_message(&error)),
        };
        let resolution_and_status = if let Some(output) = controller_output {
            match output {
                bcode_tool::InteractionOutput::None | bcode_tool::InteractionOutput::Redraw => {
                    return self
                        .render_session_or_initial(Some(session_id), "interaction input accepted")
                        .await;
                }
                bcode_tool::InteractionOutput::Submitted { payload } => (
                    bcode_session_models::ToolExchangeResolution::Responded { payload },
                    "interaction submitted",
                ),
                bcode_tool::InteractionOutput::Cancelled => (
                    bcode_session_models::ToolExchangeResolution::Cancelled,
                    "interaction cancelled",
                ),
            }
        } else {
            match generic_interaction_resolution(&form) {
                Ok(Some(resolution)) => resolution,
                Ok(None) => {
                    return self
                        .render_session_or_initial(
                            Some(session_id),
                            "This interaction supports only submit or cancel in the generic controls.",
                        )
                        .await;
                }
                Err(message) => {
                    return self
                        .render_session_or_initial(Some(session_id), &message)
                        .await;
                }
            }
        };
        let (resolution, status) = resolution_and_status;
        // Scope the per-request client so its runtime context is dropped before the tail renders;
        // the boxed future keeps this handler's frame under clippy's stack-size threshold.
        let result = {
            let client = if local_interaction_adapter(&exchange).is_none() {
                self.client
                    .clone()
                    .with_interaction_adapter(generic_interaction_adapter(&exchange))
            } else {
                self.client.clone()
            };
            Box::pin(client.resolve_tool_exchange(exchange.exchange_id.clone(), resolution)).await
        };
        match result {
            Ok(resolved) => {
                if let Err(error) = release_interaction_controller(
                    &self.interaction_controllers,
                    &exchange.exchange_id,
                ) {
                    return error_page(&client_error_message(&error));
                }
                let status = if resolved {
                    status
                } else {
                    "interaction is no longer pending"
                };
                self.render_session_or_initial(Some(session_id), status)
                    .await
            }
            Err(error) => {
                self.render_interaction_status(
                    session_id,
                    &exchange.exchange_id,
                    bcode_session_view_models::InteractionViewState::ActionError,
                    client_error_message(&error),
                )
                .await
            }
        }
    }

    #[cfg(feature = "renderer-html-actix")]
    async fn handle_artifact(&self, request: RouteRequest) -> hyperchad::renderer::Content {
        const MAX_INLINE_IMAGE_BYTES: u32 = 1024 * 1024;

        let error = |message: &str| hyperchad::renderer::Content::Raw {
            data: message.as_bytes().to_vec().into(),
            content_type: "text/plain; charset=utf-8".to_owned(),
        };
        if !self.authorizes(&request) {
            return error("artifact access is not authorized");
        }
        let Some(session_id) = request
            .path
            .strip_prefix("/artifacts/")
            .and_then(parse_session_id)
        else {
            return error("invalid session artifact path");
        };
        let Some(artifact_id) = request.query.get("artifact_id") else {
            return error("missing artifact id");
        };
        let Some(reference_key) = request.query.get("reference_key") else {
            return error("missing artifact reference key");
        };
        let range = match self
            .client
            .session_artifact_range(
                session_id,
                artifact_id.clone(),
                reference_key.clone(),
                0,
                MAX_INLINE_IMAGE_BYTES,
            )
            .await
        {
            Ok(range) => range,
            Err(client_error) => return error(artifact_read_error_message(&client_error)),
        };
        let Some(content_type) = range.content_type.as_deref() else {
            return error("artifact has no declared content type");
        };
        if !is_safe_inline_image_content_type(content_type) {
            return error("artifact is not a supported image resource");
        }
        if !range.is_eof() || range.complete == Some(false) {
            return error("image artifact exceeds the safe inline preview limit");
        }
        hyperchad::renderer::Content::Raw {
            data: range.bytes.into(),
            content_type: content_type.to_owned(),
        }
    }

    async fn render_interaction_status(
        &self,
        session_id: SessionId,
        interaction_id: &str,
        state: bcode_session_view_models::InteractionViewState,
        detail: impl Into<String>,
    ) -> hyperchad::template::Containers {
        let session_list = match self.client.list_sessions_with_status().await {
            Ok(list) => list,
            Err(error) => return error_page(&client_error_message(&error)),
        };
        let sessions = session_list.sessions;
        match self.session_snapshot(session_id).await {
            Ok(mut snapshot) => {
                if let Some(interaction) = snapshot
                    .interactions
                    .iter_mut()
                    .find(|interaction| interaction.interaction_id == interaction_id)
                {
                    interaction.state = state;
                    interaction.status_detail = Some(detail.into());
                }
                self.render_home(&snapshot, &sessions)
            }
            Err(error) => error_page(&client_error_message(&error)),
        }
    }

    async fn render_session_or_initial(
        &self,
        session_id: Option<SessionId>,
        status: &str,
    ) -> hyperchad::template::Containers {
        let (notice_level, notice_message) = semantic_notice(status);
        let session_list = match self.client.list_sessions_with_status().await {
            Ok(list) => list,
            Err(error) => return error_page(&client_error_message(&error)),
        };
        let catalog_status = catalog_view_status(session_list.catalog_status);
        let sessions = session_list.sessions;
        match session_id {
            Some(session_id) => {
                self.render_session_with_status(session_id, &sessions, catalog_status, status)
                    .await
            }
            None => match self.initial_state().await {
                Ok((mut snapshot, sessions)) => {
                    snapshot.notice = Some(bcode_session_view_models::SessionViewNotice {
                        level: notice_level,
                        message: notice_message,
                    });
                    self.render_home(&snapshot, &sessions)
                }
                Err(error) => error_page(&client_error_message(&error)),
            },
        }
    }

    async fn render_session(
        &self,
        session_id: SessionId,
        sessions: &[SessionSummary],
        catalog_status: bcode_session_view_models::SessionCatalogViewStatus,
    ) -> hyperchad::template::Containers {
        // Finish the initial bounded attach before the watcher opens its own
        // connection. The watcher attaches independently to current session state.
        let rendered = self
            .render_session_with_status(session_id, sessions, catalog_status, "connected")
            .await;
        self.ensure_session_watcher(session_id);
        rendered
    }

    fn render_session_with_status<'a>(
        &'a self,
        session_id: SessionId,
        sessions: &'a [SessionSummary],
        catalog_status: bcode_session_view_models::SessionCatalogViewStatus,
        status: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = hyperchad::template::Containers> + Send + 'a>,
    > {
        Box::pin(async move {
            match self.session_snapshot(session_id).await {
                Ok(mut snapshot) => {
                    snapshot.catalog_status = catalog_status;
                    let (level, message) = semantic_notice(status);
                    snapshot.notice =
                        Some(bcode_session_view_models::SessionViewNotice { level, message });
                    let page = self.render_home(&snapshot, sessions);
                    if self
                        .client
                        .managed_session_binding(session_id)
                        .await
                        .ok()
                        .flatten()
                        .is_some()
                    {
                        return self.managed_composer_page(page, session_id);
                    }
                    page
                }
                Err(error) => error_page(&client_error_message(&error)),
            }
        })
    }

    fn managed_composer_page(
        &self,
        page: hyperchad::template::Containers,
        session_id: SessionId,
    ) -> hyperchad::template::Containers {
        use hyperchad::renderer::transformer::{Container, Element, Input};
        let retained = self
            .managed_composer_pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&session_id)
            .cloned();
        if let Some(retained) = retained {
            return self.managed_composer_confirmation(&retained,
                "Native input is prepared or unresolved. Live updates never replace its captured target or retry identity.");
        }
        #[cfg(feature = "renderer-html-actix")]
        let context = html_actix::HtmlActixPresentationContext::new(Arc::clone(&self.access_token));
        #[cfg(not(feature = "renderer-html-actix"))]
        let context = bcode_hyperchad_ui::context::StaticPresentationContext;
        let action = bcode_hyperchad_ui::context::PresentationContext::action_target(
            &context,
            bcode_hyperchad_ui::context::PresentationAction::SubmitMessage,
        );
        let fields = [
            ("session_id", session_id.to_string()),
            ("submission_id", SessionId::new().to_string()),
            ("native_only", "true".to_owned()),
        ]
        .into_iter()
        .map(|(name, value)| Container {
            element: Element::Input {
                input: Input::Hidden { value: Some(value) },
                name: Some(name.to_owned()),
                autofocus: None,
            },
            ..Container::default()
        })
        .collect::<Vec<_>>();
        let expected_turn = Container {
            element: Element::Input {
                input: Input::Text {
                    value: None,
                    placeholder: Some("Expected native turn (steering only)".to_owned()),
                },
                name: Some("expected_native_turn_id".to_owned()),
                autofocus: None,
            },
            ..Container::default()
        };
        let mut page = page;
        let controls = hyperchad::template::container! {
            div {
                h2 { "Native session composer" }
                div { "Send queues a native follow-up. Steering requires the exact native turn displayed by native history; unsupported placement fails closed. Model settings are not applied." }
                form hx-post=(action) hx-target="#bcode-web-shell" hx-swap=this {
                    (fields)
                    textarea name="text" placeholder="Message the managed native session" { }
                    select name="placement" selected="follow_up" {
                        option value="follow_up" { "Queue native follow-up" }
                        option value="steering" { "Steer exact native turn" }
                    }
                    (expected_turn)
                    button type=submit { "Prepare native input" }
                }
            }
        };
        if let Some(shell) = page.first_mut() {
            shell.children.splice(0..0, controls);
        }
        page
    }
}

fn semantic_notice(status: &str) -> (bcode_session_view_models::SessionViewNoticeLevel, String) {
    let normalized = status.to_ascii_lowercase();
    let level = if [
        "error",
        "failed",
        "invalid",
        "cannot",
        "unavailable",
        "no longer",
    ]
    .iter()
    .any(|term| normalized.contains(term))
    {
        bcode_session_view_models::SessionViewNoticeLevel::Error
    } else if ["reconnect", "resync", "degraded", "repair", "pending"]
        .iter()
        .any(|term| normalized.contains(term))
    {
        bcode_session_view_models::SessionViewNoticeLevel::Warning
    } else {
        bcode_session_view_models::SessionViewNoticeLevel::Info
    };
    let message = match normalized.as_str() {
        "connected" => "Connected to the session.".to_owned(),
        "interaction is no longer pending" => {
            "This interaction was already resolved elsewhere.".to_owned()
        }
        _ => status.to_owned(),
    };
    (level, message)
}

fn generic_interaction_resolution(
    form: &InteractionForm,
) -> Result<Option<(bcode_session_models::ToolExchangeResolution, &'static str)>, String> {
    match form.kind {
        InteractionInputKind::Cancel => Ok(Some((
            bcode_session_models::ToolExchangeResolution::Cancelled,
            "interaction cancelled",
        ))),
        InteractionInputKind::Submit => {
            let payload = match form.value.as_deref() {
                Some(value) if form.value_is_json => serde_json::from_str(value)
                    .map_err(|_| "invalid interaction response JSON".to_owned())?,
                Some(value) => serde_json::Value::String(value.to_owned()),
                None => return Err("interaction response is required".to_owned()),
            };
            Ok(Some((
                bcode_session_models::ToolExchangeResolution::Responded { payload },
                "interaction submitted",
            )))
        }
        InteractionInputKind::Activate
        | InteractionInputKind::Change
        | InteractionInputKind::Focus
        | InteractionInputKind::Blur
        | InteractionInputKind::Navigate => Ok(None),
    }
}

fn generic_interaction_adapter(
    exchange: &bcode_session_models::ToolExchangeRequest,
) -> bcode_plugin_sdk::interaction::PluginInteractionAdapterCapability {
    bcode_plugin_sdk::interaction::PluginInteractionAdapterCapability {
        producer_id: exchange.producer_id.clone(),
        exchange_schema: exchange.schema.clone(),
        min_schema_version: exchange.schema_version,
        max_schema_version: exchange.schema_version,
        platform_id: "web-generic".to_owned(),
        priority: 0,
        interaction_kind: exchange.schema.clone(),
        tui_surface_kind: None,
    }
}

fn interaction_input_from_form(
    form: &InteractionForm,
) -> Result<bcode_tool::InteractionInput, String> {
    use bcode_tool::{
        InteractionControlId, InteractionInput, InteractionNavigation, InteractionValue,
    };

    let control_id = || {
        form.control_id
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .map(InteractionControlId::new)
            .ok_or_else(|| "interaction control id is required".to_owned())
    };

    match form.kind {
        InteractionInputKind::Activate => Ok(InteractionInput::Activate {
            control_id: control_id()?,
        }),
        InteractionInputKind::Change => {
            let value = form
                .value
                .as_deref()
                .ok_or_else(|| "interaction value is required".to_owned())?;
            let value = if form.value_is_json {
                serde_json::from_str::<InteractionValue>(value)
                    .map_err(|_| "invalid interaction value JSON".to_owned())?
            } else {
                InteractionValue::String(value.to_owned())
            };
            Ok(InteractionInput::Change {
                control_id: control_id()?,
                value,
            })
        }
        InteractionInputKind::Focus => Ok(InteractionInput::Focus {
            control_id: control_id()?,
        }),
        InteractionInputKind::Blur => Ok(InteractionInput::Blur {
            control_id: control_id()?,
        }),
        InteractionInputKind::Navigate => match form.direction.as_deref() {
            Some("next") => Ok(InteractionInput::Navigate {
                direction: InteractionNavigation::Next,
            }),
            Some("previous") => Ok(InteractionInput::Navigate {
                direction: InteractionNavigation::Previous,
            }),
            _ => Err("interaction navigation direction must be next or previous".to_owned()),
        },
        InteractionInputKind::Submit => Ok(InteractionInput::Submit),
        InteractionInputKind::Cancel => Ok(InteractionInput::Cancel),
    }
}

#[cfg(feature = "renderer-html-actix")]
fn is_safe_inline_image_content_type(content_type: &str) -> bool {
    matches!(
        content_type.split(';').next().map(str::trim),
        Some("image/png" | "image/jpeg" | "image/gif" | "image/webp")
    )
}

fn session_id_from_path(path: &str) -> Option<SessionId> {
    path.strip_prefix("/session/").and_then(parse_session_id)
}

fn parse_session_id(value: &str) -> Option<SessionId> {
    SessionId::from_str(value).ok()
}

fn unauthorized_page() -> hyperchad::template::Containers {
    error_page("missing or invalid HyperChad application access capability")
}

fn error_page(message: &str) -> hyperchad::template::Containers {
    let mut snapshot = SessionViewSnapshot::empty();
    snapshot.title = Some("HyperChad application error".to_owned());
    snapshot.connection_status = bcode_session_view_models::SessionConnectionViewStatus::Error(
        "The application could not load session data.".to_owned(),
    );
    snapshot.notice = Some(bcode_session_view_models::SessionViewNotice {
        level: bcode_session_view_models::SessionViewNoticeLevel::Error,
        message: message.to_owned(),
    });
    bcode_hyperchad_ui::pages::home::home(
        &snapshot,
        &[],
        &bcode_hyperchad_ui::context::StaticPresentationContext,
    )
}

/// Build the application router for the current snapshot and session list.
///
/// It serves these fixed values at `/` and `/session` without checking a token or `Origin`.
#[must_use]
pub fn router(snapshot: SessionViewSnapshot, sessions: Vec<SessionSummary>) -> Router {
    let snapshot = Arc::new(snapshot);
    let sessions = Arc::new(sessions);
    Router::new().with_static_route(&["/", "/session"], move |_| {
        let snapshot = Arc::clone(&snapshot);
        let sessions = Arc::clone(&sessions);
        async move {
            bcode_hyperchad_ui::pages::home::home(
                &snapshot,
                &sessions,
                &bcode_hyperchad_ui::context::StaticPresentationContext,
            )
        }
    })
}

async fn attach_watched_session(
    client: &BcodeClient,
    session_id: SessionId,
    interaction_controllers: &Arc<Mutex<LocalInteractionControllers>>,
    reasoning_presentation_policy: ReasoningPresentationPolicy,
    streaming_presentation_policy: StreamingPresentationPolicy,
) -> Result<(SessionWatcher, AttachedSessionHistory, SessionView), ClientError> {
    let mut watcher = client
        .watch_session_projection_window(session_id, hyperchad_projection_window_request())
        .await?;
    let attached = watcher
        .take_initial()
        .ok_or(ClientError::UnexpectedResponse)?;
    let mut view = view_from_attached_history(&attached);
    view.set_reasoning_presentation_policy(reasoning_presentation_policy);
    let _ = view.set_streaming_presentation_policy(streaming_presentation_policy);
    hydrate_session_model_status(client, session_id, &mut view).await?;
    hydrate_pending_permissions(client, session_id, &mut view).await?;
    hydrate_pending_interactions(client, session_id, &mut view, interaction_controllers).await?;
    Ok((watcher, attached, view))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DurableEventDisposition {
    Apply,
    IgnoreDuplicate,
    ResyncGap,
}

const fn durable_event_disposition(
    latest_sequence: Option<u64>,
    sequence: u64,
) -> DurableEventDisposition {
    match latest_sequence {
        Some(latest) if sequence <= latest => DurableEventDisposition::IgnoreDuplicate,
        Some(latest) if sequence > latest.saturating_add(1) => DurableEventDisposition::ResyncGap,
        _ => DurableEventDisposition::Apply,
    }
}

fn browser_update_sender(
    renderer_tx: &Arc<Mutex<Option<Arc<LatestSnapshotUpdates>>>>,
) -> Option<Arc<LatestSnapshotUpdates>> {
    renderer_tx
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

async fn watched_session_snapshot(
    client: &BcodeClient,
    session_id: SessionId,
    attached: &AttachedSessionHistory,
    view: &SessionView,
    history_windows: &Arc<Mutex<BTreeMap<SessionId, ProjectionWindowRequest>>>,
    interaction_controllers: &Arc<Mutex<LocalInteractionControllers>>,
    reasoning_presentation_policy: ReasoningPresentationPolicy,
) -> Result<SessionViewSnapshot, ClientError> {
    let history_request = history_windows
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&session_id)
        .cloned();
    if let Some(request) = history_request {
        let mut connection = client.connect("bcode-hyperchad-history-refresh").await?;
        let historical =
            attach_hyperchad_projection_window_with_request(&mut connection, session_id, request)
                .await?;
        session_view_from_attached_history(
            client,
            historical,
            interaction_controllers,
            reasoning_presentation_policy,
        )
        .await
    } else {
        Ok(snapshot_from_view(view, attached))
    }
}

fn apply_watched_event(
    view: &mut SessionView,
    session_id: SessionId,
    event: SessionWatchEvent,
) -> bool {
    match event {
        SessionWatchEvent::Durable(event) => {
            match durable_event_disposition(view.snapshot().latest_sequence, event.sequence) {
                DurableEventDisposition::Apply => view.apply_event(&event),
                DurableEventDisposition::IgnoreDuplicate => {}
                DurableEventDisposition::ResyncGap => {
                    tracing::warn!(
                        "HyperChad session watcher detected event gap for {session_id}: latest={:?}, received={}",
                        view.snapshot().latest_sequence,
                        event.sequence
                    );
                    return true;
                }
            }
            false
        }
        SessionWatchEvent::Live(event) => {
            view.apply_live_event(&event);
            false
        }
        SessionWatchEvent::ResyncRequired => true,
    }
}

type AttachedWatchState = (SessionWatcher, AttachedSessionHistory, SessionView);

async fn attach_watch_with_retry(
    context: &SessionWatchContext,
    operation: &str,
) -> Result<Option<AttachedWatchState>, ClientError> {
    loop {
        match attach_watched_session(
            &context.client,
            context.session_id,
            &context.interaction_controllers,
            context.reasoning_presentation_policy,
            context.streaming_presentation_policy,
        )
        .await
        {
            Ok(state) => return Ok(Some(state)),
            Err(error) => {
                if browser_update_sender(&context.renderer_tx).is_none() {
                    return Ok(None);
                }
                tracing::warn!(
                    "HyperChad session watcher {operation} failed for {}: {error}",
                    context.session_id
                );
                tokio::time::sleep(WATCH_RECONNECT_DELAY).await;
            }
        }
    }
}

#[cfg(test)]
fn scoped_snapshot_patch(
    previous: &mut Option<SessionViewSnapshot>,
    snapshot: &SessionViewSnapshot,
) -> Option<SessionViewPatch> {
    let patch = previous
        .as_ref()
        .map(|base| SessionViewPatch::between_snapshots(base, snapshot));
    *previous = Some(snapshot.clone());
    patch
}

fn scoped_snapshot_update(
    context: &SessionWatchContext,
    snapshot: SessionViewSnapshot,
    sessions: Vec<SessionSummary>,
) -> ScopedSnapshotUpdate {
    ScopedSnapshotUpdate {
        scope: context.render_scope.clone(),
        snapshot,
        patch: None,
        sessions,
    }
}

async fn send_connection_update(
    context: &SessionWatchContext,
    attached: &AttachedSessionHistory,
    view: &SessionView,
    status: bcode_session_view_models::SessionConnectionViewStatus,
) -> Result<bool, ClientError> {
    let Some(sender) = browser_update_sender(&context.renderer_tx) else {
        return Ok(false);
    };
    let session_list = context.client.list_sessions_with_status().await;
    let (sessions, catalog_status) = match session_list {
        Ok(list) => (list.sessions, catalog_view_status(list.catalog_status)),
        Err(_) => (
            vec![attached.session.clone()],
            bcode_session_view_models::SessionCatalogViewStatus::Degraded(
                "Session navigation is temporarily unavailable while reconnecting.".to_owned(),
            ),
        ),
    };
    let mut snapshot = watched_session_snapshot(
        &context.client,
        context.session_id,
        attached,
        view,
        &context.history_windows,
        &context.interaction_controllers,
        context.reasoning_presentation_policy,
    )
    .await
    .unwrap_or_else(|error| {
        let mut snapshot = snapshot_from_view(view, attached);
        snapshot.interactions.clear();
        snapshot.transcript.items.retain(|item| {
            !matches!(
                item.kind,
                bcode_session_view_models::TranscriptViewItemKind::Interaction { .. }
            )
        });
        snapshot.notice = Some(bcode_session_view_models::SessionViewNotice {
            level: bcode_session_view_models::SessionViewNoticeLevel::Error,
            message: client_error_message(&error),
        });
        snapshot
    });
    snapshot.connection_status = status;
    snapshot.catalog_status = catalog_status;
    sender.publish(scoped_snapshot_update(context, snapshot, sessions));
    Ok(true)
}

async fn send_watched_snapshot(
    context: &SessionWatchContext,
    attached: &mut AttachedSessionHistory,
    view: &SessionView,
) -> Result<bool, ClientError> {
    let session_list = context.client.list_sessions_with_status().await?;
    if let Some(summary) = session_list
        .sessions
        .iter()
        .find(|summary| summary.id == context.session_id)
    {
        attached.session.clone_from(summary);
    }
    let mut snapshot = watched_session_snapshot(
        &context.client,
        context.session_id,
        attached,
        view,
        &context.history_windows,
        &context.interaction_controllers,
        context.reasoning_presentation_policy,
    )
    .await?;
    snapshot.catalog_status = catalog_view_status(session_list.catalog_status);
    let Some(sender) = browser_update_sender(&context.renderer_tx) else {
        return Ok(false);
    };
    sender.publish(scoped_snapshot_update(
        context,
        snapshot,
        session_list.sessions,
    ));
    Ok(true)
}

async fn watch_session_updates(context: SessionWatchContext) -> Result<(), ClientError> {
    let Some((watcher, attached, initial_view)) =
        Box::pin(attach_watch_with_retry(&context, "attach")).await?
    else {
        return Ok(());
    };
    let view = Box::new(initial_view);

    Box::pin(watch_session_event_loop(&context, watcher, attached, view)).await
}

async fn apply_watched_event_hydrated(
    context: &SessionWatchContext,
    view: &mut SessionView,
    session_id: SessionId,
    event: SessionWatchEvent,
) -> Result<bool, ClientError> {
    let cancelled = match &event {
        SessionWatchEvent::Durable(event) => match &event.kind {
            bcode_session_models::SessionEventKind::SubmissionCancelled { submission_id }
            | bcode_session_models::SessionEventKind::SubmissionPendingCancelled {
                submission_id,
                ..
            }
            | bcode_session_models::SessionEventKind::SubmissionRecoveryAuthorized {
                submission_id,
                ..
            }
            | bcode_session_models::SessionEventKind::SubmissionContextObserved {
                submission_id,
                ..
            } => Some(submission_id.clone()),
            _ => None,
        },
        _ => None,
    };
    let refresh_queue = matches!(&event, SessionWatchEvent::Durable(event) if bcode_session_view::submission_queue_needs_refresh(&event.kind));
    let resync = apply_watched_event(view, session_id, event);
    if refresh_queue {
        bcode_session_view::hydrate_submission_queue(&context.client, session_id, view).await?;
    }
    if let Some(id) = cancelled {
        let record = context
            .client
            .get_submission(session_id, id)
            .await?
            .ok_or_else(|| ClientError::Protocol("submission lifecycle unavailable".to_owned()))?;
        view.apply_submission_record(&record);
    }

    Ok(resync)
}

async fn watch_session_event_loop(
    context: &SessionWatchContext,
    mut watcher: SessionWatcher,
    mut attached: AttachedSessionHistory,
    mut view: Box<SessionView>,
) -> Result<(), ClientError> {
    let SessionWatchContext {
        client,
        session_id,
        renderer_tx,
        interaction_controllers,
        ..
    } = context;

    loop {
        let presentation_deadline =
            view.next_streaming_presentation_deadline(std::time::Instant::now());
        let event = if let Some(deadline) = presentation_deadline {
            let delay = deadline.saturating_duration_since(std::time::Instant::now());
            tokio::select! {
                event = watcher.next_event() => Some(event.map(Box::new)),
                () = tokio::time::sleep(delay) => None,
            }
        } else {
            Some(watcher.next_event().await.map(Box::new))
        };
        let Some(event) = event else {
            if view.advance_streaming_presentation(std::time::Instant::now())
                && !send_watched_snapshot(context, &mut attached, &view).await?
            {
                return Ok(());
            }
            continue;
        };
        let event = match event {
            Ok(event) => event,
            Err(error) => {
                if browser_update_sender(renderer_tx).is_none() {
                    return Ok(());
                }
                tracing::warn!("HyperChad session watcher disconnected for {session_id}: {error}");
                if !send_connection_update(
                    context,
                    &attached,
                    &view,
                    bcode_session_view_models::SessionConnectionViewStatus::Reconnecting,
                )
                .await?
                {
                    return Ok(());
                }
                tokio::time::sleep(WATCH_RECONNECT_DELAY).await;
                let Some((new_watcher, new_attached, new_view)) =
                    Box::pin(attach_watch_with_retry(context, "reconnect")).await?
                else {
                    return Ok(());
                };
                watcher = new_watcher;
                attached = new_attached;
                *view = new_view;
                if !send_connection_update(
                    context,
                    &attached,
                    &view,
                    bcode_session_view_models::SessionConnectionViewStatus::Attached,
                )
                .await?
                {
                    return Ok(());
                }
                continue;
            }
        };

        let resync = apply_watched_event_hydrated(context, &mut view, *session_id, *event).await?;

        if resync {
            if !send_connection_update(
                context,
                &attached,
                &view,
                bcode_session_view_models::SessionConnectionViewStatus::Resyncing,
            )
            .await?
            {
                return Ok(());
            }
            let Some((new_watcher, new_attached, new_view)) =
                Box::pin(attach_watch_with_retry(context, "resync")).await?
            else {
                return Ok(());
            };
            watcher = new_watcher;
            attached = new_attached;
            *view = new_view;
        } else {
            hydrate_session_model_status(client, *session_id, &mut view).await?;
            hydrate_pending_permissions(client, *session_id, &mut view).await?;
            hydrate_pending_interactions(client, *session_id, &mut view, interaction_controllers)
                .await?;
        }

        if !send_watched_snapshot(context, &mut attached, &view).await? {
            return Ok(());
        }
    }
}

#[cfg(any(test, feature = "renderer-html-actix"))]
#[cfg(feature = "renderer-html-actix")]
fn live_update_fragment(
    snapshot: &SessionViewSnapshot,
    sessions: &[SessionSummary],
    context: &impl bcode_hyperchad_ui::context::PresentationContext,
) -> Option<hyperchad::renderer::transformer::Container> {
    let mut containers = bcode_hyperchad_ui::pages::home::home_content(snapshot, sessions, context);
    (containers.len() == 1).then(|| containers.remove(0))
}

#[cfg(all(test, feature = "renderer-html-actix"))]
fn live_update_view(
    snapshot: &SessionViewSnapshot,
    sessions: &[SessionSummary],
    context: &impl bcode_hyperchad_ui::context::PresentationContext,
) -> Option<hyperchad::renderer::View> {
    live_update_fragment(snapshot, sessions, context).map(|fragment| {
        hyperchad::renderer::View::builder()
            .with_fragment(fragment)
            .build()
    })
}

/// Configure scoped live snapshot rendering through a `HyperChad` renderer.
///
/// # Panics
///
/// Panics if called outside a Tokio runtime.
#[cfg(feature = "renderer-html-actix")]
pub fn configure_live_updates<R>(renderer: &R, state: &HyperChadAppState)
where
    R: hyperchad::renderer::Renderer + Clone + 'static,
{
    let updates = Arc::new(LatestSnapshotUpdates::default());
    *state
        .renderer_tx
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&updates));
    let renderer = renderer.clone();
    let application = state.clone();
    let access_token = Arc::clone(&state.access_token);
    tokio::spawn(async move {
        loop {
            let update = updates.next().await;
            if let Some(patch) = &update.patch {
                tracing::trace!(
                    base_revision = patch.base_revision,
                    revision = patch.revision,
                    transcript_operations = patch.transcript.len(),
                    reset = patch.reset.is_some(),
                    "rendering scoped HyperChad session-view patch"
                );
            }
            let context = html_actix::HtmlActixPresentationContext::new(Arc::clone(&access_token));
            let Some(mut fragment) =
                live_update_fragment(&update.snapshot, &update.sessions, &context)
            else {
                tracing::error!("HyperChad live update produced no application fragment");
                continue;
            };
            if let Some(session_id) = update.snapshot.session_id
                && application
                    .client
                    .managed_session_binding(session_id)
                    .await
                    .ok()
                    .flatten()
                    .is_some()
            {
                let mut page = application.managed_composer_page(vec![fragment], session_id);
                fragment = page.remove(0);
            }
            if update.snapshot.execution_lifecycle.session_id.is_some() {
                let mut page = HyperChadAppState::lifecycle_page(vec![fragment], &update.snapshot);
                fragment = page.remove(0);
            }
            let view = hyperchad::renderer::View::builder()
                .with_fragment(fragment)
                .build();
            if let Err(error) = renderer.render_scoped(update.scope.0, view).await {
                tracing::error!("failed to render scoped HyperChad snapshot: {error}");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_retained_field(containers: &[hyperchad::renderer::transformer::Container]) -> bool {
        containers.iter().any(|container| matches!(&container.element,
            hyperchad::renderer::transformer::Element::Input { name: Some(name), .. } if name == "managed_request")
            || has_retained_field(&container.children))
    }

    fn lifecycle_test_text(
        containers: &[hyperchad::renderer::transformer::Container],
        output: &mut String,
    ) {
        for container in containers {
            if let hyperchad::renderer::transformer::Element::Text { value } = &container.element {
                output.push_str(value);
            }
            assert!(!matches!(
                container.element,
                hyperchad::renderer::transformer::Element::Input { .. }
            ));
            lifecycle_test_text(&container.children, output);
        }
    }

    #[test]
    fn lifecycle_html_uses_portable_summary_and_keeps_native_text_escaped() {
        use bcode_session_view_models::execution::{
            ExecutionAttemptView, ExecutionItemView, ExecutionLifecycleView,
            ExecutionNotificationView, ExecutionStateView,
        };
        let item = |id: &str, state| ExecutionItemView {
            generation: 3,
            id: id.into(),
            native_id: None,
            origin: Some(ExecutionAttemptView {
                submission_id: "s".into(),
                attempt_id: "a".into(),
            }),
            source_work_id: None,
            label: "<script>native</script>".into(),
            state,
            notification: ExecutionNotificationView::Pending,
        };
        let lifecycle = ExecutionLifecycleView {
            session_id: Some(SessionId::new().to_string()),
            generation: Some(3),
            submissions: vec![item("reply", ExecutionStateView::Completed)],
            background: vec![
                item("one", ExecutionStateView::Running),
                item("two", ExecutionStateView::Running),
            ],
            continuations: vec![item("automatic", ExecutionStateView::Pending)],
            ..ExecutionLifecycleView::default()
        };
        let mut snapshot = SessionViewSnapshot::empty();
        snapshot.execution_lifecycle = lifecycle;
        snapshot.execution_lifecycle.uncertain = true; // Same sticky fence published after page/status coverage loss.
        let page = HyperChadAppState::lifecycle_page(
            hyperchad::template::container! { div { } },
            &snapshot,
        );
        let mut visible = String::new();
        lifecycle_test_text(&page, &mut visible);
        assert!(visible.contains("Reply complete + 2 background"));
        assert!(visible.contains("1 continuation pending"));
        assert!(visible.contains("coverage unknown"));
        assert!(
            visible.contains("<script>native</script>"),
            "native content remains escaped Text, never Raw markup"
        );
    }

    #[test]
    fn managed_html_confirmation_survives_live_render_and_rejects_replacement() {
        use bcode_harness_models::{
            HarnessAuthBinding, HarnessAuthCustody, HarnessInstance, HarnessPlacement,
            HarnessPreparedSession, HarnessRequest, HarnessRequestKind, HarnessSessionTarget,
            HarnessSubmission,
        };
        let session_id = SessionId::new();
        let retained =
            bcode_session_models::ExternalHarnessRequest::from_request(&HarnessRequest {
                schema_version: 1,
                request_id: "original".into(),
                instance: HarnessInstance {
                    instance_id: "native".into(),
                    plugin_id: "native.plugin".into(),
                    executable: "/native".into(),
                    config_namespace: "isolated".into(),
                    auth: HarnessAuthBinding {
                        provider_id: "native".into(),
                        profile: "work".into(),
                        credential_namespace: "isolated".into(),
                        custody: HarnessAuthCustody::NativeManaged,
                    },
                },
                kind: HarnessRequestKind::Submit {
                    target: HarnessSessionTarget::Prepared {
                        session: HarnessPreparedSession {
                            open_id: "open".into(),
                            session_id: session_id.to_string(),
                            instance_id: "native".into(),
                            generation: 3,
                            native_version: "1".into(),
                            requested_native_session_id: None,
                        },
                    },
                    submission: HarnessSubmission {
                        submission_id: "original".into(),
                        attempt_id: "attempt-original".into(),
                        session_id: session_id.to_string(),
                        generation: 3,
                        text: "native input".into(),
                        placement: HarnessPlacement::NextTurn,
                    },
                },
            })
            .unwrap();
        let app = HyperChadAppState::new(BcodeClient::default_endpoint(), "test-token");
        app.retain_managed_composer(&retained).unwrap();
        let page = app.managed_composer_page(Vec::new(), session_id);

        assert!(
            has_retained_field(&page),
            "live rendering must preserve the exact confirmation form"
        );
        let mut changed = retained.clone();
        changed.request_id = "replacement".into();
        if let bcode_session_models::ExternalHarnessRequestKind::Submit { submission, .. } =
            &mut changed.kind
        {
            submission.submission_id = "replacement".into();
            submission.attempt_id = "replacement-attempt".into();
        }
        assert!(app.retain_managed_composer(&changed).is_err());
        assert_eq!(
            app.managed_composer_pending
                .lock()
                .unwrap()
                .get(&session_id),
            Some(&retained)
        );
        for _ in 1..128 {
            let mut next = retained.clone();
            let session_id = SessionId::new();
            if let bcode_session_models::ExternalHarnessRequestKind::Submit { target, submission } =
                &mut next.kind
            {
                submission.session_id = session_id.to_string();
                if let HarnessSessionTarget::Prepared { session: prepared } = target {
                    prepared.session_id = session_id.to_string();
                }
            }
            app.retain_managed_composer(&next).unwrap();
        }
        let mut overflow = retained;
        let overflow_session = SessionId::new();
        if let bcode_session_models::ExternalHarnessRequestKind::Submit { target, submission } =
            &mut overflow.kind
        {
            submission.session_id = overflow_session.to_string();
            if let HarnessSessionTarget::Prepared { session: prepared } = target {
                prepared.session_id = overflow_session.to_string();
            }
        }
        assert!(app.retain_managed_composer(&overflow).is_err());
        assert_eq!(app.managed_composer_pending.lock().unwrap().len(), 128);
    }

    #[test]
    fn hyperchad_streaming_policies_preserve_multibyte_text_for_every_mode() {
        let session_id = bcode_session_models::SessionId::new();
        let text = "e\u{301}clair 🙂 stream";
        let mut policies = vec![StreamingPresentationPolicy::immediate()];
        policies.extend(
            ["linear", "ease_in", "ease_out", "ease_in_out"]
                .into_iter()
                .map(|curve| {
                    serde_json::from_value::<StreamingPresentationPolicy>(serde_json::json!({
                        "enabled": true,
                        "curve": curve,
                        "graphemes_per_second": 300,
                        "max_lag_ms": 40
                    }))
                    .expect("serialized stream policy")
                }),
        );
        for policy in policies {
            let mut view = SessionView::new();
            let _ = view.set_streaming_presentation_policy(policy);
            view.apply_live_event(&bcode_session_models::SessionLiveEvent {
                session_id,
                kind: bcode_session_models::SessionLiveEventKind::AssistantTextStreamUpdated {
                    output_position: None,
                    turn_id: "turn-1".to_owned(),
                    segment_id: "segment-1".to_owned(),
                    segment_order: 0,
                    update: bcode_session_models::TextStreamUpdate {
                        generation: 0,
                        first_revision: 1,
                        revision: 1,
                        operation: bcode_session_models::TextStreamOperation::Append {
                            expected_offset: 0,
                            text: text.to_owned(),
                        },
                    },
                },
            });
            if let Some(deadline) =
                view.next_streaming_presentation_deadline(std::time::Instant::now())
            {
                assert!(view.advance_streaming_presentation(
                    deadline + std::time::Duration::from_millis(100)
                ));
            }
            let snapshot = view.snapshot();
            assert!(snapshot.transcript.items.iter().any(|item| matches!(
                &item.kind,
                bcode_session_view_models::TranscriptViewItemKind::AssistantMessage { message }
                    if message.text == text
            )));
        }
    }

    #[tokio::test]
    async fn latest_snapshot_updates_keep_newest_state_independently_per_scope() {
        let updates = LatestSnapshotUpdates::default();
        let scope_a = RenderSubscriptionScope("a".to_owned());
        let scope_b = RenderSubscriptionScope("b".to_owned());
        for (scope, revision) in [
            (scope_a.clone(), 1),
            (scope_b.clone(), 4),
            (scope_a.clone(), 7),
        ] {
            let mut snapshot = SessionViewSnapshot::empty();
            snapshot.revision = revision;
            updates.publish(ScopedSnapshotUpdate {
                scope,
                snapshot,
                patch: None,
                sessions: Vec::new(),
            });
        }
        let first = updates.next().await;
        let second = updates.next().await;
        assert_eq!(first.scope, scope_a);
        assert_eq!(first.snapshot.revision, 7);
        assert_eq!(second.scope, scope_b);
        assert_eq!(second.snapshot.revision, 4);
    }

    #[tokio::test]
    async fn latest_snapshot_updates_coalesce_by_scope_without_blocking_publishers() {
        let updates = LatestSnapshotUpdates::default();
        let scope = RenderSubscriptionScope("scope".to_owned());
        for revision in 1..=3 {
            let mut snapshot = SessionViewSnapshot::empty();
            snapshot.revision = revision;
            updates.publish(ScopedSnapshotUpdate {
                scope: scope.clone(),
                snapshot,
                patch: None,
                sessions: Vec::new(),
            });
        }
        let received = updates.next().await;
        assert_eq!(received.snapshot.revision, 3);
        assert!(
            updates
                .by_scope
                .lock()
                .expect("latest update lock")
                .is_empty()
        );
    }

    fn durable(
        session_id: bcode_session_models::SessionId,
        sequence: u64,
        kind: bcode_session_models::SessionEventKind,
    ) -> bcode_session_models::SessionEvent {
        bcode_session_models::SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence,
            timestamp_ms: sequence,
            session_id,
            provenance: None,
            kind,
        }
    }

    #[test]
    fn screenshot_scale_snapshot_keeps_one_tool_item_per_invocation() {
        let session_id = bcode_session_models::SessionId::new();
        let tools = [
            "filesystem_read",
            "filesystem_grep",
            "filesystem_list",
            "shell",
        ];
        let mut view = SessionView::new();
        let mut sequence = 1_u64;
        for (index, tool_name) in tools.iter().enumerate() {
            let invocation_id = format!("tool_call_{index}_{tool_name}");
            let work_id = bcode_session_models::WorkId::new(format!("raw-work-{index}"));
            for kind in [
                bcode_session_models::SessionEventKind::ToolCallRequested {
                    tool_call_id: invocation_id.clone(),
                    producer_plugin_id: None,
                    tool_name: (*tool_name).to_owned(),
                    arguments_json: "{}".to_owned(),
                    working_directory: None,
                },
                bcode_session_models::SessionEventKind::ModelUsage {
                    turn_id: format!("turn-{index}"),
                    usage: bcode_session_models::SessionTokenUsage {
                        total_tokens: Some(10),
                        ..bcode_session_models::SessionTokenUsage::default()
                    },
                },
                bcode_session_models::SessionEventKind::RuntimeWorkStarted {
                    work_id: work_id.clone(),
                    kind: bcode_session_models::RuntimeWorkKind::Tool,
                    label: (*tool_name).to_owned(),
                    tool_call_id: Some(invocation_id.clone()),
                    plugin_id: None,
                    service_interface: None,
                    operation: None,
                    parent_work_id: None,
                    started_at_ms: Some(sequence),
                    cancellable: true,
                },
                bcode_session_models::SessionEventKind::RuntimeWorkFinished {
                    work_id,
                    status: bcode_session_models::RuntimeWorkStatus::Completed,
                    finished_at_ms: Some(sequence),
                    message: Some("done".to_owned()),
                },
                bcode_session_models::SessionEventKind::ToolInvocationResultRecorded {
                    record: bcode_session_models::ToolInvocationResultRecord {
                        invocation_id,
                        model_output: "complete".to_owned(),
                        is_error: false,
                        presentation: None,
                        result: None,
                        content: Vec::new(),
                    },
                },
            ] {
                view.apply_event(&durable(session_id, sequence, kind));
                sequence += 1;
            }
        }

        let snapshot = view.snapshot();
        assert_eq!(snapshot.transcript.items.len(), tools.len());
        assert_eq!(
            snapshot.runtime_work,
            [] as [bcode_session_view_models::RuntimeWorkView; 0]
        );
        assert!(snapshot.transcript.items.iter().all(|item| matches!(
            item.kind,
            bcode_session_view_models::TranscriptViewItemKind::ToolInvocation { .. }
        )));
    }

    #[test]
    fn scoped_snapshot_patch_replaces_and_removes_legacy_progress_supplemental() {
        let session_id = bcode_session_models::SessionId::new();
        let progress_event =
            |sequence, operation, frame: &str| bcode_session_models::SessionLiveEvent {
                session_id,
                kind: bcode_session_models::SessionLiveEventKind::ToolContributionPlaced {
                    envelope: bcode_session_models::ToolContributionEnvelope::new(
                        bcode_session_models::ToolContributionPlacement::Progress,
                        bcode_session_models::ToolContributionEvent {
                            invocation_id: "call-progress".to_owned(),
                            contribution_id: "vim-live".to_owned(),
                            sequence,
                            producer_id: "bcode.vim-edit".to_owned(),
                            schema: "bcode.vim-edit.live".to_owned(),
                            schema_version: 1,
                            operation,
                            persistence:
                                bcode_session_models::ToolContributionPersistence::Transient,
                            artifact: None,
                            payload: serde_json::json!({"frame": frame}),
                        },
                    ),
                },
            };
        let mut view = SessionView::new();
        view.apply_live_event(&progress_event(
            1,
            bcode_session_models::ToolContributionOperation::Upsert,
            "first",
        ));
        let first = view.snapshot().clone();
        let item_id = first.transcript.items[0].id.clone();
        view.apply_live_event(&progress_event(
            2,
            bcode_session_models::ToolContributionOperation::Upsert,
            "second",
        ));
        let second = view.snapshot().clone();
        assert_eq!(second.transcript.items.len(), 1);
        assert_eq!(second.transcript.items[0].id, item_id);
        let mut previous = Some(first);
        let replacement = scoped_snapshot_patch(&mut previous, &second).expect("replacement patch");
        assert!(replacement.reset.is_none());
        assert!(matches!(
            replacement.transcript.as_slice(),
            [bcode_session_view_models::TranscriptViewPatchOp::Replace { item }]
                if item.id == item_id
        ));

        view.apply_live_event(&progress_event(
            3,
            bcode_session_models::ToolContributionOperation::Remove,
            "removed",
        ));
        let removed = view.snapshot().clone();
        assert_eq!(
            removed.transcript.items,
            [] as [bcode_session_view_models::TranscriptViewItem; 0]
        );
        let removal = scoped_snapshot_patch(&mut previous, &removed).expect("removal patch");
        assert!(removal.reset.is_none());
        assert!(matches!(
            removal.transcript.as_slice(),
            [bcode_session_view_models::TranscriptViewPatchOp::Remove { id, .. }]
                if id == &item_id
        ));
    }

    #[test]
    fn scoped_snapshot_patch_replaces_stable_primary_tool_item() {
        let item_id = bcode_session_view_models::TranscriptViewItemId::tool("call-1");
        let draft = bcode_session_view_models::TranscriptViewItem {
            output_location: None,
            id: item_id.clone(),
            revision: 1,
            sequence: None,
            timestamp_ms: None,
            streaming: true,
            kind: bcode_session_view_models::TranscriptViewItemKind::ToolRequestDraft {
                draft: bcode_session_view_models::ToolRequestDraftView {
                    output_location: None,
                    turn_id: "turn-1".to_owned(),
                    tool_call_id: "call-1".to_owned(),
                    tool_name: "filesystem.write".to_owned(),
                    producer_plugin_id: Some("bcode.filesystem".to_owned()),
                    schema: "bcode.filesystem.request-draft.write".to_owned(),
                    schema_version: 1,
                    placement: bcode_session_models::ToolContributionPlacement::Result,
                    generation: 1,
                    revision: 1,
                    argument_bytes: 1,
                    preview_start_offset: 0,
                    preview: "{".to_owned(),
                    truncated: false,
                },
            },
        };
        let final_item = bcode_session_view_models::TranscriptViewItem {
            output_location: None,
            id: item_id,
            revision: 2,
            sequence: Some(2),
            timestamp_ms: Some(1),
            streaming: false,
            kind: bcode_session_view_models::TranscriptViewItemKind::SystemMessage {
                message: bcode_session_view_models::ChatMessageView::plain("final"),
            },
        };
        let mut base = SessionViewSnapshot::empty();
        base.revision = 1;
        base.transcript.revision = 1;
        base.transcript.items.push(draft);
        let mut next = base.clone();
        next.revision = 2;
        next.transcript.revision = 2;
        next.transcript.items[0] = final_item.clone();
        let mut previous = Some(base);

        let patch = scoped_snapshot_patch(&mut previous, &next).expect("incremental patch");
        assert!(patch.reset.is_none());
        assert_eq!(
            patch.transcript,
            vec![bcode_session_view_models::TranscriptViewPatchOp::Replace { item: final_item }]
        );
        assert_eq!(previous, Some(next));
    }

    #[cfg(feature = "static-bundled-question-plugin")]
    #[test]
    fn question_controller_snapshot_survives_authoritative_rehydration() {
        let exchange = bcode_session_models::ToolExchangeRequest {
            invocation_id: "call-1".to_owned(),
            exchange_id: "exchange-1".to_owned(),
            producer_id: "bcode.question".to_owned(),
            schema: "bcode.question.request".to_owned(),
            schema_version: 1,
            payload: serde_json::json!({
                "questions": [{
                    "header": null,
                    "question": "Explain?",
                    "options": [{"label": "Keep", "value": "keep", "description": null}],
                    "control": "radio",
                    "selection_mode": "single",
                    "custom": true,
                    "custom_mode": "additional",
                    "required": true
                }]
            }),
            response_policy: bcode_session_models::ToolExchangeResponsePolicy::Required,
        };
        let controllers = Arc::new(Mutex::new(LocalInteractionControllers::default()));
        let first = local_interaction_snapshot(&exchange, &controllers).unwrap();
        assert_eq!(first["answers"][0]["custom"], serde_json::Value::Null);
        let output = {
            let mut controllers = controllers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            controllers
                .entries
                .get_mut(&exchange.exchange_id)
                .expect("question controller")
                .1
                .handle_input(bcode_tool::InteractionInput::Change {
                    control_id: bcode_tool::InteractionControlId::new("question-0.custom"),
                    value: bcode_tool::InteractionValue::String("preserved answer".to_owned()),
                })
        };
        assert_eq!(output, bcode_tool::InteractionOutput::Redraw);

        let rerendered = local_interaction_snapshot(&exchange, &controllers).unwrap();
        let reconnected = local_interaction_snapshot(&exchange, &controllers).unwrap();
        assert_eq!(rerendered["answers"][0]["custom"], "preserved answer");
        assert_eq!(reconnected, rerendered);
    }

    #[test]
    fn interaction_submission_guard_rejects_duplicates_and_releases_on_drop() {
        let submissions = Arc::new(Mutex::new(BTreeSet::new()));
        let guard = InteractionSubmissionGuard::acquire(&submissions, "interaction-1")
            .expect("first submission should acquire the guard");
        assert_eq!(
            InteractionSubmissionGuard::acquire(&submissions, "interaction-1").err(),
            Some(InteractionSubmissionError::Busy)
        );
        assert!(InteractionSubmissionGuard::acquire(&submissions, "interaction-2").is_ok());
        drop(guard);
        assert!(InteractionSubmissionGuard::acquire(&submissions, "interaction-1").is_ok());
    }

    #[test]
    fn poisoned_submission_state_rejects_acquisition_and_allows_cleanup() {
        let submissions = Arc::new(Mutex::new(BTreeSet::new()));
        let guard = InteractionSubmissionGuard::acquire(&submissions, "interaction-1")
            .expect("acquire before poisoning");
        let poisoned = Arc::clone(&submissions);
        assert!(
            std::thread::spawn(move || {
                let _lock = poisoned.lock().unwrap();
                panic!("poison submission state");
            })
            .join()
            .is_err()
        );
        assert_eq!(
            InteractionSubmissionGuard::acquire(&submissions, "interaction-1").err(),
            Some(InteractionSubmissionError::Unavailable)
        );
        assert_eq!(
            InteractionSubmissionGuard::acquire(&submissions, "interaction-2").err(),
            Some(InteractionSubmissionError::Unavailable)
        );
        drop(guard);
        assert!(submissions.lock().unwrap_err().into_inner().is_empty());
        assert_eq!(
            InteractionSubmissionGuard::acquire(&submissions, "interaction-1").err(),
            Some(InteractionSubmissionError::Unavailable)
        );
    }

    #[tokio::test]
    async fn cancelled_submission_releases_guard_for_retry() {
        let submissions = Arc::new(Mutex::new(BTreeSet::new()));
        let task_submissions = Arc::clone(&submissions);
        let (ready, acquired) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _guard = InteractionSubmissionGuard::acquire(&task_submissions, "interaction-1")
                .expect("acquire submission guard");
            ready.send(()).expect("notify test of acquisition");
            std::future::pending::<()>().await;
        });
        acquired.await.expect("submission acquired guard");
        assert_eq!(
            InteractionSubmissionGuard::acquire(&submissions, "interaction-1").err(),
            Some(InteractionSubmissionError::Busy)
        );
        task.abort();
        assert!(task.await.expect_err("submission aborted").is_cancelled());
        let retry = InteractionSubmissionGuard::acquire(&submissions, "interaction-1")
            .expect("cancelled submission must allow retry");
        drop(retry);
        assert!(submissions.lock().unwrap().is_empty());
    }

    #[cfg(feature = "static-bundled-question-plugin")]
    #[test]
    fn hyperchad_runs_question_adapter_locally_from_opaque_exchange() {
        let exchange = bcode_session_models::ToolExchangeRequest {
            invocation_id: "call-1".to_owned(),
            exchange_id: "exchange-1".to_owned(),
            producer_id: "bcode.question".to_owned(),
            schema: "bcode.question.request".to_owned(),
            schema_version: 1,
            payload: serde_json::json!({
                "questions": [{
                    "header": null,
                    "question": "Proceed?",
                    "options": [{
                        "label": "Yes",
                        "value": "yes",
                        "description": null
                    }],
                    "control": "radio",
                    "selection_mode": "single",
                    "custom": false,
                    "custom_mode": "additional",
                    "required": false
                }]
            }),
            response_policy: bcode_session_models::ToolExchangeResponsePolicy::Required,
        };
        let mut controller = local_interaction_controller(&exchange)
            .expect("question controller should initialize")
            .expect("question adapter should be available locally");
        assert_eq!(
            controller.handle_input(bcode_tool::InteractionInput::Activate {
                control_id: bcode_tool::InteractionControlId::new("question-0.option-0"),
            }),
            bcode_tool::InteractionOutput::Redraw
        );
        let snapshot = controller.snapshot_json().unwrap();

        assert_eq!(snapshot["revision"], 1);
        assert_eq!(snapshot["layout_revision"], 0);
        assert_eq!(snapshot["focus"]["type"], "option");
        assert_eq!(snapshot["focus"]["question_index"], 0);
        assert_eq!(snapshot["focus"]["option_index"], 0);
        assert_eq!(snapshot["focused_control_id"], "question-0.option-0");
        assert_eq!(snapshot["selected_option_indices"][0][0], 0);
        assert_eq!(snapshot["answers"][0]["selected"][0], "yes");
        assert_eq!(
            controller.handle_input(bcode_tool::InteractionInput::Submit),
            bcode_tool::InteractionOutput::Submitted {
                payload: serde_json::json!({
                    "status": "answered",
                    "questions": [{
                        "question_index": 0,
                        "selected": ["yes"],
                        "custom": null
                    }]
                }),
            }
        );
        let adapter = local_interaction_adapter(&exchange).expect("question adapter capability");
        assert_eq!(adapter.interaction_kind, "bcode.question");
        assert_eq!(adapter.platform_id, "web");
        assert_eq!(adapter.tui_surface_kind, None);
        let controllers = Arc::new(Mutex::new(LocalInteractionControllers::default()));
        let initial = local_interaction_snapshot(&exchange, &controllers).unwrap();
        assert_ne!(initial, serde_json::Value::Null);
        let mut conflicting = exchange.clone();
        conflicting.payload = serde_json::json!({"private": "different request"});
        let error = local_interaction_snapshot(&conflicting, &controllers).unwrap_err();
        assert!(
            matches!(&error, ClientError::Protocol(message) if message == "interaction request changed for an existing controller")
        );
        assert!(!error.to_string().contains("different request"));
        let mut app = HyperChadAppState::new(BcodeClient::default_endpoint(), "test-token");
        app.interaction_controllers = Arc::clone(&controllers);
        assert_controller_identity_rejected(&app, &exchange, &initial);
        assert!(matches!(
            app.apply_local_interaction_input(&conflicting, bcode_tool::InteractionInput::Submit),
            Err(ClientError::Protocol(_))
        ));
        assert_eq!(
            local_interaction_snapshot(&exchange, &controllers).unwrap(),
            initial
        );
        let poisoned = Arc::clone(&controllers);
        assert!(
            std::thread::spawn(move || {
                let _lock = poisoned.lock().unwrap();
                panic!("private plugin panic details");
            })
            .join()
            .is_err()
        );
        assert!(matches!(
            local_interaction_snapshot(&exchange, &controllers),
            Err(ClientError::Protocol(message)) if message == "interaction controller state is unavailable"
        ));
        assert!(matches!(
            app.apply_local_interaction_input(&exchange, bcode_tool::InteractionInput::Submit),
            Err(ClientError::Protocol(message)) if message == "interaction controller state is unavailable"
        ));
    }

    #[cfg(feature = "static-bundled-question-plugin")]
    fn assert_controller_identity_rejected(
        app: &HyperChadAppState,
        exchange: &bcode_session_models::ToolExchangeRequest,
        initial: &serde_json::Value,
    ) {
        for field in 0..5 {
            let mut changed = exchange.clone();
            match field {
                0 => changed.invocation_id = "other-invocation".to_owned(),
                1 => changed.producer_id = "other-producer".to_owned(),
                2 => changed.schema = "other-schema".to_owned(),
                3 => changed.schema_version = u32::MAX,
                _ => {
                    changed.response_policy =
                        bcode_session_models::ToolExchangeResponsePolicy::Optional;
                }
            }
            assert!(matches!(
                local_interaction_snapshot(&changed, &app.interaction_controllers),
                Err(ClientError::Protocol(message))
                    if message == "interaction request changed for an existing controller"
            ));
            assert!(matches!(
                app.apply_local_interaction_input(&changed, bcode_tool::InteractionInput::Submit),
                Err(ClientError::Protocol(message))
                    if message == "interaction request changed for an existing controller"
            ));
            assert_eq!(
                &local_interaction_snapshot(exchange, &app.interaction_controllers).unwrap(),
                initial
            );
        }
    }

    #[test]
    fn stale_controller_cleanup_rejects_poisoned_state() {
        use bcode_plugin_sdk::interaction::{
            PluginInteractionController, PluginInteractionSnapshotError,
        };
        struct Controller;
        impl PluginInteractionController for Controller {
            fn kind(&self) -> &'static str {
                "example.preserved"
            }
            fn snapshot_json(&self) -> Result<serde_json::Value, PluginInteractionSnapshotError> {
                Ok(serde_json::json!({"draft": "preserved"}))
            }
            fn handle_input(
                &mut self,
                _: bcode_tool::InteractionInput,
            ) -> bcode_tool::InteractionOutput {
                panic!("cleanup must not dispatch input")
            }
        }
        let request = bcode_session_models::ToolExchangeRequest {
            invocation_id: "call-1".to_owned(),
            exchange_id: "preserved".to_owned(),
            producer_id: "example.plugin".to_owned(),
            schema: "example.request".to_owned(),
            schema_version: 1,
            payload: serde_json::json!({"request": "original"}),
            response_policy: bcode_session_models::ToolExchangeResponsePolicy::Required,
        };
        let controllers = Arc::new(Mutex::new(LocalInteractionControllers::default()));
        controllers.lock().unwrap().entries.insert(
            request.exchange_id.clone(),
            (request.clone(), Box::new(Controller)),
        );
        let worker_controllers = Arc::clone(&controllers);
        assert!(
            std::thread::spawn(move || {
                let _guard = worker_controllers.lock().unwrap();
                panic!("simulate interrupted controller mutation");
            })
            .join()
            .is_err()
        );
        assert!(matches!(
            retire_stale_interaction_controllers(&controllers, &BTreeSet::new()),
            Err(ClientError::Protocol(message))
                if message == "interaction controller state is unavailable"
        ));
        assert!(matches!(
            release_interaction_controller(&controllers, "preserved"),
            Err(ClientError::Protocol(message))
                if message == "interaction controller state is unavailable"
        ));
        assert!(controllers.is_poisoned());
        let state = controllers.lock().unwrap_err().into_inner();
        assert_eq!(state.entries.len(), 1);
        let (original, controller) = state.entries.get("preserved").unwrap();
        assert_eq!(original, &request);
        assert_eq!(
            controller.snapshot_json().unwrap(),
            serde_json::json!({"draft": "preserved"})
        );
        drop(state);
    }

    #[test]
    fn stale_controller_cleanup_runs_destructors_outside_map_lock() {
        use bcode_plugin_sdk::interaction::{
            PluginInteractionController, PluginInteractionSnapshotError,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Controller {
            controllers: std::sync::Weak<Mutex<LocalInteractionControllers>>,
            drops: Arc<AtomicUsize>,
        }
        impl Drop for Controller {
            fn drop(&mut self) {
                let controllers = self.controllers.upgrade().unwrap();
                assert!(controllers.try_lock().is_ok());
                self.drops.fetch_add(1, Ordering::SeqCst);
            }
        }
        impl PluginInteractionController for Controller {
            fn kind(&self) -> &'static str {
                "example.cleanup"
            }
            fn snapshot_json(&self) -> Result<serde_json::Value, PluginInteractionSnapshotError> {
                panic!("cleanup must not inspect snapshots")
            }
            fn handle_input(
                &mut self,
                _: bcode_tool::InteractionInput,
            ) -> bcode_tool::InteractionOutput {
                panic!("cleanup must not dispatch input")
            }
        }
        let controllers = Arc::new(Mutex::new(LocalInteractionControllers::default()));
        let drops = Arc::new(AtomicUsize::new(0));
        for id in ["stale", "pending"] {
            let request = bcode_session_models::ToolExchangeRequest {
                invocation_id: "call-1".to_owned(),
                exchange_id: id.to_owned(),
                producer_id: "example.plugin".to_owned(),
                schema: "example.request".to_owned(),
                schema_version: 1,
                payload: serde_json::Value::Null,
                response_policy: bcode_session_models::ToolExchangeResponsePolicy::Required,
            };
            controllers.lock().unwrap().entries.insert(
                id.to_owned(),
                (
                    request,
                    Box::new(Controller {
                        controllers: Arc::downgrade(&controllers),
                        drops: Arc::clone(&drops),
                    }),
                ),
            );
        }
        let pending = BTreeSet::from(["pending"]);
        retire_stale_interaction_controllers(&controllers, &pending).unwrap();
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(controllers.lock().unwrap().entries.contains_key("pending"));
        retire_stale_interaction_controllers(&controllers, &pending).unwrap();
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        retire_stale_interaction_controllers(&controllers, &BTreeSet::new()).unwrap();
        assert_eq!(drops.load(Ordering::SeqCst), 2);
        assert!(controllers.lock().unwrap().entries.is_empty());
    }

    #[test]
    fn releasing_controller_drops_only_the_matching_entry() {
        use bcode_plugin_sdk::interaction::{
            PluginInteractionController, PluginInteractionSnapshotError,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Controller {
            controllers: std::sync::Weak<Mutex<LocalInteractionControllers>>,
            drops: Arc<AtomicUsize>,
        }
        impl Drop for Controller {
            fn drop(&mut self) {
                let controllers = self.controllers.upgrade().unwrap();
                assert!(controllers.try_lock().is_ok());
                self.drops.fetch_add(1, Ordering::SeqCst);
            }
        }
        impl PluginInteractionController for Controller {
            fn kind(&self) -> &'static str {
                "example.release"
            }
            fn snapshot_json(&self) -> Result<serde_json::Value, PluginInteractionSnapshotError> {
                panic!("release must not inspect snapshots")
            }
            fn handle_input(
                &mut self,
                _: bcode_tool::InteractionInput,
            ) -> bcode_tool::InteractionOutput {
                panic!("release must not dispatch input")
            }
        }
        let drops = Arc::new(AtomicUsize::new(0));
        let controllers = Arc::new(Mutex::new(LocalInteractionControllers::default()));
        for id in ["first", "second"] {
            let request = bcode_session_models::ToolExchangeRequest {
                invocation_id: "call-1".to_owned(),
                exchange_id: id.to_owned(),
                producer_id: "example.plugin".to_owned(),
                schema: "example.request".to_owned(),
                schema_version: 1,
                payload: serde_json::Value::Null,
                response_policy: bcode_session_models::ToolExchangeResponsePolicy::Required,
            };
            controllers.lock().unwrap().entries.insert(
                id.to_owned(),
                (
                    request,
                    Box::new(Controller {
                        controllers: Arc::downgrade(&controllers),
                        drops: Arc::clone(&drops),
                    }),
                ),
            );
        }
        release_interaction_controller(&controllers, "first").unwrap();
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(!controllers.lock().unwrap().entries.contains_key("first"));
        assert!(controllers.lock().unwrap().entries.contains_key("second"));
        release_interaction_controller(&controllers, "first").unwrap();
        release_interaction_controller(&controllers, "missing").unwrap();
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        release_interaction_controller(&controllers, "second").unwrap();
        assert_eq!(drops.load(Ordering::SeqCst), 2);
        assert!(controllers.lock().unwrap().entries.is_empty());
    }

    #[test]
    fn controller_snapshot_failure_does_not_fall_back_to_request() {
        use bcode_plugin_sdk::interaction::{
            PluginInteractionController, PluginInteractionSnapshotError,
        };

        struct FailingController;
        impl PluginInteractionController for FailingController {
            fn kind(&self) -> &'static str {
                "example.failing"
            }

            fn snapshot_json(&self) -> Result<serde_json::Value, PluginInteractionSnapshotError> {
                Err(PluginInteractionSnapshotError)
            }

            fn handle_input(
                &mut self,
                _: bcode_tool::InteractionInput,
            ) -> bcode_tool::InteractionOutput {
                panic!("snapshot failure must not dispatch input")
            }
        }

        let exchange = bcode_session_models::ToolExchangeRequest {
            invocation_id: "call-1".to_owned(),
            exchange_id: "failing-snapshot".to_owned(),
            producer_id: "example.plugin".to_owned(),
            schema: "example.request".to_owned(),
            schema_version: 1,
            payload: serde_json::json!({"private": "request content"}),
            response_policy: bcode_session_models::ToolExchangeResponsePolicy::Required,
        };
        let controllers = Arc::new(Mutex::new(LocalInteractionControllers::default()));
        controllers.lock().unwrap().entries.insert(
            exchange.exchange_id.clone(),
            (exchange.clone(), Box::new(FailingController)),
        );
        for _ in 0..2 {
            let error = local_interaction_snapshot(&exchange, &controllers).unwrap_err();
            assert!(matches!(
                &error,
                ClientError::Protocol(message)
                    if message == "interaction snapshot serialization failed"
            ));
            assert!(!error.to_string().contains("request content"));
        }
        assert_eq!(controllers.lock().unwrap().entries.len(), 1);
    }

    #[cfg(feature = "static-bundled-question-plugin")]
    #[test]
    fn malformed_question_controller_does_not_fall_back() {
        let exchange = bcode_session_models::ToolExchangeRequest {
            invocation_id: "call-1".to_owned(),
            exchange_id: "malformed-question".to_owned(),
            producer_id: "bcode.question".to_owned(),
            schema: "bcode.question.request".to_owned(),
            schema_version: 1,
            payload: serde_json::json!({"questions": "private invalid request"}),
            response_policy: bcode_session_models::ToolExchangeResponsePolicy::Required,
        };
        let app = HyperChadAppState::new(BcodeClient::default_endpoint(), "test-token");
        assert!(matches!(
            local_interaction_snapshot(&exchange, &app.interaction_controllers),
            Err(ClientError::Protocol(message)) if message == "interaction controller initialization failed"
        ));
        assert!(matches!(
            app.apply_local_interaction_input(&exchange, bcode_tool::InteractionInput::Submit),
            Err(ClientError::Protocol(message)) if message == "interaction controller initialization failed"
        ));
        assert!(
            app.interaction_controllers
                .lock()
                .unwrap()
                .entries
                .is_empty()
        );
        let mut valid = exchange.clone();
        valid.payload = serde_json::json!({
            "questions": [{
                "header": null,
                "question": "Proceed?",
                "options": [{"label": "Yes", "value": "yes", "description": null}],
                "control": "radio",
                "selection_mode": "single",
                "custom": false,
                "custom_mode": "additional",
                "required": false
            }]
        });
        let snapshot = local_interaction_snapshot(&valid, &app.interaction_controllers).unwrap();
        assert_ne!(snapshot, serde_json::Value::Null);
        assert_eq!(app.interaction_controllers.lock().unwrap().entries.len(), 1);
        assert!(matches!(
            local_interaction_snapshot(&exchange, &app.interaction_controllers),
            Err(ClientError::Protocol(message))
                if message == "interaction request changed for an existing controller"
        ));
        assert_eq!(
            local_interaction_snapshot(&valid, &app.interaction_controllers).unwrap(),
            snapshot
        );
    }

    #[cfg(feature = "static-bundled-question-plugin")]
    #[test]
    fn unsupported_question_version_remains_opaque() {
        let exchange = bcode_session_models::ToolExchangeRequest {
            invocation_id: "call-future".to_owned(),
            exchange_id: "future-question".to_owned(),
            producer_id: "bcode.question".to_owned(),
            schema: "bcode.question.request".to_owned(),
            schema_version: u32::MAX,
            payload: serde_json::json!({
                "questions": "opaque future representation",
                "validation_error": "not a host validation error"
            }),
            response_policy: bcode_session_models::ToolExchangeResponsePolicy::Required,
        };
        let app = HyperChadAppState::new(BcodeClient::default_endpoint(), "test-token");
        assert!(local_interaction_adapter(&exchange).is_none());
        assert_eq!(
            local_interaction_validation_error(
                &exchange.payload,
                local_interaction_adapter(&exchange).as_ref()
            ),
            None
        );
        assert_eq!(
            local_interaction_snapshot(&exchange, &app.interaction_controllers).unwrap(),
            exchange.payload
        );
        for input in [
            bcode_tool::InteractionInput::Submit,
            bcode_tool::InteractionInput::Cancel,
        ] {
            assert_eq!(
                app.apply_local_interaction_input(&exchange, input).unwrap(),
                None
            );
        }
        assert!(
            app.interaction_controllers
                .lock()
                .unwrap()
                .entries
                .is_empty()
        );
        let adapter = generic_interaction_adapter(&exchange);
        assert_eq!(adapter.exchange_schema, exchange.schema);
        assert_eq!(adapter.min_schema_version, exchange.schema_version);
        assert_eq!(adapter.max_schema_version, exchange.schema_version);
    }

    #[test]
    fn hyperchad_projection_closes_resolved_permission_but_preserves_transcript_record() {
        let session_id = SessionId::new();
        let mut view = SessionView::new();
        let event = |sequence, kind| bcode_session_models::SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence,
            timestamp_ms: sequence,
            session_id,
            provenance: None,
            kind,
        };
        view.apply_event(&event(
            1,
            bcode_session_models::SessionEventKind::PermissionRequested {
                permission_id: "permission-1".to_owned(),
                tool_call_id: "call-1".to_owned(),
                producer_plugin_id: Some("example.plugin".to_owned()),
                tool_name: "example.tool".to_owned(),
                arguments_json: "{}".to_owned(),
                batch: None,
                policy_source: None,
                policy_reason: None,
                owner: None,
            },
        ));
        assert_eq!(view.snapshot().permissions.len(), 1);

        view.apply_event(&event(
            2,
            bcode_session_models::SessionEventKind::PermissionResolved {
                permission_id: "permission-1".to_owned(),
                approved: false,
            },
        ));

        assert_eq!(
            view.snapshot().permissions,
            [] as [bcode_session_view_models::PermissionView; 0]
        );
        assert!(view.snapshot().transcript.items.iter().any(|item| {
            matches!(
                &item.kind,
                bcode_session_view_models::TranscriptViewItemKind::Permission { permission }
                    if permission.resolved && permission.approved == Some(false)
            )
        }));
    }

    #[test]
    fn hyperchad_preserves_compact_single_tool_activity_until_terminal_event() {
        let session_id = SessionId::new();
        let mut view = SessionView::new();
        view.apply_event(&bcode_session_models::SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: 1,
            timestamp_ms: 1,
            session_id,
            provenance: None,
            kind: bcode_session_models::SessionEventKind::ToolInvocationLifecycle {
                event: bcode_session_models::ToolInvocationLifecycleEvent {
                    invocation_id: "opaque-call".to_owned(),
                    sequence: 0,
                    stage: bcode_session_models::ToolInvocationLifecycleStage::Waiting,
                    message: Some("waiting generically".to_owned()),
                    metadata: serde_json::json!({"opaque": true}),
                },
            },
        });

        let rendered = format!(
            "{:?}",
            bcode_hyperchad_ui::pages::home::home(
                view.snapshot(),
                &[],
                &bcode_hyperchad_ui::context::StaticPresentationContext
            )
        );
        assert!(rendered.contains("active tool"));
        assert!(!rendered.contains("active invocations"));
        assert!(rendered.contains("opaque-call"));
        assert!(rendered.contains("waiting generically"));

        view.apply_event(&bcode_session_models::SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: 2,
            timestamp_ms: 2,
            session_id,
            provenance: None,
            kind: bcode_session_models::SessionEventKind::ToolInvocationLifecycle {
                event: bcode_session_models::ToolInvocationLifecycleEvent {
                    invocation_id: "opaque-call".to_owned(),
                    sequence: 1,
                    stage: bcode_session_models::ToolInvocationLifecycleStage::Completed,
                    message: None,
                    metadata: serde_json::Value::Null,
                },
            },
        });
        let completed = format!(
            "{:?}",
            bcode_hyperchad_ui::pages::home::home(
                view.snapshot(),
                &[],
                &bcode_hyperchad_ui::context::StaticPresentationContext
            )
        );
        assert!(!completed.contains("active tool"));
        assert!(!completed.contains("active invocations"));
    }

    #[test]
    fn hyperchad_uses_grouped_heading_only_for_multiple_active_invocations() {
        let session_id = SessionId::new();
        let mut view = SessionView::new();
        for (sequence, invocation_id) in [(1, "first"), (2, "second")] {
            view.apply_event(&bcode_session_models::SessionEvent {
                schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
                sequence,
                timestamp_ms: sequence,
                session_id,
                provenance: None,
                kind: bcode_session_models::SessionEventKind::ToolInvocationLifecycle {
                    event: bcode_session_models::ToolInvocationLifecycleEvent {
                        invocation_id: invocation_id.to_owned(),
                        sequence: 0,
                        stage: bcode_session_models::ToolInvocationLifecycleStage::Started,
                        message: None,
                        metadata: serde_json::Value::Null,
                    },
                },
            });
        }

        let rendered = format!(
            "{:?}",
            bcode_hyperchad_ui::pages::home::home(
                view.snapshot(),
                &[],
                &bcode_hyperchad_ui::context::StaticPresentationContext
            )
        );
        assert!(rendered.contains("active invocations"));
        assert!(!rendered.contains("active tool"));
    }

    #[test]
    fn external_canonical_question_is_visible_in_the_real_home_page_without_plugin() {
        use bcode_harness_models::{
            HarnessCompleteness, HarnessInteraction, HarnessInteractionKind, HarnessObservation,
            HarnessObservationKind,
        };
        use bcode_session_models::external_backend::{
            ExternalBackendEnvelope, ExternalBackendRecord,
        };
        let session_id = SessionId::new();
        let event = bcode_session_models::SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            session_id,
            sequence: 1,
            timestamp_ms: 0,
            provenance: None,
            kind: ExternalBackendEnvelope {
                version: 1,
                record: ExternalBackendRecord::Observation {
                    observation: HarnessObservation {
                        observation_id: "native-question".into(),
                        session_id: session_id.to_string(),
                        generation: 4,
                        native_correlations: vec![],
                        completeness: HarnessCompleteness::Partial,
                        kind: HarnessObservationKind::Interaction {
                            interaction: HarnessInteraction {
                                input_preview: None,
                                tool_name: None,
                                request_id: "question-4".into(),
                                session_id: session_id.to_string(),
                                generation: 4,
                                kind: HarnessInteractionKind::Question,
                                prompt: "native-question-visible-marker".into(),
                                scope: "workspace".into(),
                                choices: vec![],
                            },
                        },
                    },
                },
            }
            .into_event_kind()
            .unwrap(),
        };
        let mut view = SessionView::new();
        view.apply_event(&event);
        let rendered = format!(
            "{:?}",
            bcode_hyperchad_ui::pages::home::home(
                view.snapshot(),
                &[],
                &bcode_hyperchad_ui::context::StaticPresentationContext
            )
        );
        assert!(rendered.contains("native-question-visible-marker"));
        assert!(rendered.contains("question-4"));
        // The question renders as an answerable notice, not raw `/native respond` usage.
        assert!(rendered.contains("Type your answer and send it."));
        assert!(view.snapshot().tools.is_empty());
    }

    #[test]
    fn hyperchad_projection_keeps_active_sibling_and_does_not_revive_terminal_work() {
        let session_id = SessionId::new();
        let first = bcode_session_models::WorkId::new("work-first");
        let second = bcode_session_models::WorkId::new("work-second");
        let mut view = SessionView::new();
        let event = |sequence, kind| bcode_session_models::SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence,
            timestamp_ms: sequence,
            session_id,
            provenance: None,
            kind,
        };
        let started = |work_id: bcode_session_models::WorkId, label: &str| {
            bcode_session_models::SessionEventKind::RuntimeWorkStarted {
                work_id,
                kind: bcode_session_models::RuntimeWorkKind::Tool,
                label: label.to_owned(),
                tool_call_id: None,
                plugin_id: None,
                service_interface: None,
                operation: None,
                parent_work_id: None,
                started_at_ms: Some(1),
                cancellable: true,
            }
        };
        view.apply_event(&event(1, started(first.clone(), "first")));
        view.apply_event(&event(2, started(second.clone(), "second")));
        view.apply_event(&event(
            3,
            bcode_session_models::SessionEventKind::RuntimeWorkFinished {
                work_id: first.clone(),
                status: bcode_session_models::RuntimeWorkStatus::Completed,
                finished_at_ms: Some(3),
                message: None,
            },
        ));
        view.apply_event(&event(4, started(first, "revived-marker-unique")));

        let snapshot = view.snapshot();
        assert_eq!(snapshot.runtime_work.len(), 1);
        assert_eq!(snapshot.runtime_work[0].work_id, second);
        let rendered = format!(
            "{:?}",
            bcode_hyperchad_ui::pages::home::home(
                snapshot,
                &[],
                &bcode_hyperchad_ui::context::StaticPresentationContext
            )
        );
        assert!(rendered.contains("work-second"));
        assert!(!rendered.contains("revived-marker-unique"));
    }

    #[test]
    fn projection_window_metadata_populates_history_availability() {
        let mut snapshot = SessionViewSnapshot::empty();
        let window = ProjectionWindow {
            projection: SessionProjectionKind::Transcript,
            transcript_items: Vec::new(),
            source_range: None,
            has_older: true,
            has_newer: false,
            scanned_events: 12,
        };

        apply_projection_window_metadata(&mut snapshot, Some(&window));

        assert_eq!(snapshot.transcript.source_start_sequence, None);
        assert_eq!(snapshot.transcript.source_end_sequence, None);
        assert!(snapshot.transcript.has_older_history);
        assert!(!snapshot.transcript.has_newer_history);
    }

    #[test]
    fn history_window_requests_use_strict_source_anchored_directions() {
        let older = hyperchad_projection_window_request_for_anchor(
            ProjectionWindowAnchor::BeforeSequence(10),
            ProjectionWindowDirection::Backward,
        );
        assert_eq!(older.anchor, ProjectionWindowAnchor::BeforeSequence(10));
        assert_eq!(older.direction, ProjectionWindowDirection::Backward);

        let newer = hyperchad_projection_window_request_for_anchor(
            ProjectionWindowAnchor::AfterSequence(20),
            ProjectionWindowDirection::Forward,
        );
        assert_eq!(newer.anchor, ProjectionWindowAnchor::AfterSequence(20));
        assert_eq!(newer.direction, ProjectionWindowDirection::Forward);
    }

    #[test]
    fn attached_runtime_selection_populates_authoritative_agent() {
        let session_id = SessionId::new();
        let mut attached = AttachedSessionHistory {
            submissions: Vec::new(),
            session: SessionSummary {
                origin: None,
                id: session_id,
                name: Some("session".to_owned()),
                explicit_name: Some("session".to_owned()),
                derived_title: None,
                automatic_title: None,
                automatic_title_source_sequence: None,
                title_source: bcode_session_models::SessionTitleSource::Explicit,
                client_count: 0,
                created_at_ms: 1,
                updated_at_ms: 1,
                working_directory: std::path::PathBuf::from("/tmp"),
                import: None,
                execution: None,
                parent_id: None,
                location: None,
            },
            history: Vec::new(),
            input_history: Vec::new(),
            usage_summary: bcode_session_models::SessionUsageSummary::default(),
            import_warnings: Vec::new(),
            draft: None,
            runtime_selection: bcode_ipc::SessionRuntimeSelection::default(),
            projection_window: None,
        };
        attached.runtime_selection.agent_id = Some("build".to_owned());

        let snapshot = snapshot_from_attached_history(&attached);

        assert_eq!(snapshot.runtime.agent_id.as_deref(), Some("build"));
    }

    #[test]
    fn permission_forms_preserve_individual_remember_and_batch_semantics() {
        let session_id = SessionId::new();
        for (approved, remember) in [(true, false), (false, false), (true, true), (false, true)] {
            assert_eq!(
                permission_action(PermissionForm {
                    session_id: session_id.to_string(),
                    permission_id: "permission-1".to_owned(),
                    approved,
                    remember,
                    remember_scope: None,
                }),
                Ok((
                    session_id,
                    SessionViewAction::ResolvePermission {
                        permission_id: "permission-1".to_owned(),
                        approved,
                        remember,
                        remember_scope: None,
                    },
                ))
            );
        }
        // A remember choice posted by its form names the scope the policy proposed.
        let form: PermissionForm = serde_json::from_value(serde_json::json!({
            "session_id": session_id.to_string(),
            "permission_id": "permission-1",
            "approved": true,
            "remember_scope": "hosts",
        }))
        .unwrap();
        assert!(matches!(
            permission_action(form),
            Ok((
                _,
                SessionViewAction::ResolvePermission {
                    remember_scope: Some(bcode_session_models::PermissionRememberScope::Hosts),
                    ..
                }
            ))
        ));
        for approved in [true, false] {
            assert_eq!(
                permission_batch_action(PermissionBatchForm {
                    session_id: session_id.to_string(),
                    batch_id: "batch-1".to_owned(),
                    approved,
                }),
                Ok((
                    session_id,
                    SessionViewAction::ResolvePermissionBatch {
                        batch_id: "batch-1".to_owned(),
                        approved,
                    },
                ))
            );
        }
    }

    #[test]
    fn message_acceptance_status_preserves_every_authoritative_disposition() {
        assert_eq!(
            message_acceptance_status(MessageAcceptanceDispositionView::AppliedSteering, None),
            "steering accepted; awaiting activation"
        );
        assert_eq!(
            message_acceptance_status(MessageAcceptanceDispositionView::QueuedFollowUp, Some(2)),
            "message queued as follow-up 2"
        );
        assert_eq!(
            message_acceptance_status(MessageAcceptanceDispositionView::QueuedFollowUp, None),
            "message queued as a follow-up"
        );
        assert_eq!(
            message_acceptance_status(MessageAcceptanceDispositionView::QueuedTurn, Some(3)),
            "message queued for future turn 3"
        );
        assert_eq!(
            message_acceptance_status(MessageAcceptanceDispositionView::QueuedTurn, None),
            "message queued for a future turn"
        );
        assert_eq!(
            message_acceptance_status(MessageAcceptanceDispositionView::StartedTurn, None),
            "message started a new turn"
        );
    }

    #[test]
    fn watched_events_preserve_full_snapshot_resync_fallback() {
        let session_id = SessionId::new();
        let event = |sequence, text: &str| bcode_session_models::SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence,
            timestamp_ms: sequence,
            session_id,
            provenance: None,
            kind: bcode_session_models::SessionEventKind::UserMessage {
                client_id: bcode_session_models::ClientId::new(),
                text: text.to_owned(),
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
            },
        };
        let mut view = SessionView::new();
        assert!(!apply_watched_event(
            &mut view,
            session_id,
            SessionWatchEvent::Durable(Box::new(event(1, "first"))),
        ));
        let applied = view.snapshot().clone();
        assert_eq!(applied.latest_sequence, Some(1));

        for stale in [event(1, "duplicate"), event(0, "stale")] {
            assert!(!apply_watched_event(
                &mut view,
                session_id,
                SessionWatchEvent::Durable(Box::new(stale)),
            ));
            assert_eq!(view.snapshot(), &applied);
        }
        assert!(apply_watched_event(
            &mut view,
            session_id,
            SessionWatchEvent::Durable(Box::new(event(3, "gap"))),
        ));
        assert_eq!(view.snapshot(), &applied);
        assert!(apply_watched_event(
            &mut view,
            session_id,
            SessionWatchEvent::ResyncRequired,
        ));
    }

    #[test]
    fn durable_event_disposition_detects_duplicates_and_gaps() {
        assert_eq!(
            durable_event_disposition(None, 7),
            DurableEventDisposition::Apply
        );
        assert_eq!(
            durable_event_disposition(Some(7), 7),
            DurableEventDisposition::IgnoreDuplicate
        );
        assert_eq!(
            durable_event_disposition(Some(7), 6),
            DurableEventDisposition::IgnoreDuplicate
        );
        assert_eq!(
            durable_event_disposition(Some(7), 8),
            DurableEventDisposition::Apply
        );
        assert_eq!(
            durable_event_disposition(Some(7), 9),
            DurableEventDisposition::ResyncGap
        );
    }

    #[cfg(feature = "renderer-html-actix")]
    #[test]
    fn html_actix_accessibility_css_guarantees_focus_and_control_targets() {
        assert!(html_actix::accessibility_css().contains(":focus-visible"));
        assert!(html_actix::accessibility_css().contains("outline: 3px solid #58a6ff"));
        assert!(html_actix::accessibility_css().contains("min-height: 44px"));
        assert!(html_actix::accessibility_css().contains("min-width: 44px"));
        assert!(html_actix::accessibility_css().contains("overflow-x: hidden"));
        assert!(html_actix::accessibility_css().contains("overflow-wrap: anywhere"));
        assert!(html_actix::accessibility_css().contains("white-space: pre-wrap"));
        assert!(html_actix::accessibility_css().contains("word-break: break-word"));
        assert!(html_actix::accessibility_css().contains("min-width: 0"));
        assert!(html_actix::accessibility_css().contains("overflow-x: auto"));
        assert!(html_actix::accessibility_css().contains("max-width: 100%"));
        assert!(html_actix::accessibility_css().contains("height: auto"));
        assert!(html_actix::accessibility_css().contains("@media (max-width: 900px)"));
        assert!(html_actix::accessibility_css().contains("@media (max-width: 600px)"));
        assert!(html_actix::accessibility_css().contains("flex-direction: column"));
    }

    #[cfg(feature = "renderer-html-actix")]
    #[test]
    fn html_actix_renderer_init_smoke_test() {
        let builder = init_with_snapshot(SessionViewSnapshot::empty(), Vec::new());
        drop(builder);
    }

    #[cfg(feature = "renderer-html-actix")]
    #[test]
    fn html_actix_launch_url_opens_the_exact_guarded_session() {
        let address = "127.0.0.1:4321".parse().expect("socket address");
        let session_id = SessionId::new();

        assert_eq!(
            build_launch_url(address, "secret-token", None),
            "http://127.0.0.1:4321/?token=secret-token"
        );
        assert_eq!(
            build_launch_url(address, "secret-token", Some(session_id)),
            format!(
                "http://127.0.0.1:4321/session/{session_id}?token=secret-token&hyperchad-event-scope=secret-token:{session_id}"
            )
        );
    }

    #[cfg(feature = "renderer-html-actix")]
    #[test]
    fn html_actix_artifact_target_is_guarded_and_percent_encoded() {
        use bcode_hyperchad_ui::context::PresentationContext as _;

        let session_id = SessionId::new();
        let context = html_actix::HtmlActixPresentationContext::new(Arc::from("secret token"));
        let target = context
            .artifact_target(session_id, "artifact / one", "inline image")
            .expect("HTML backend exposes guarded artifact bytes");

        assert_eq!(
            target,
            format!(
                "/artifacts/{session_id}?token=secret+token&artifact_id=artifact+%2F+one&reference_key=inline+image"
            )
        );
        assert!(!target.contains("bcode-artifact://"));
    }

    #[cfg(feature = "renderer-html-actix")]
    #[test]
    fn bind_address_policy_requires_non_loopback_opt_in() {
        let loopback = "127.0.0.1".parse().expect("loopback should parse");
        let external = "0.0.0.0".parse().expect("external address should parse");

        assert_eq!(validate_bind_address(loopback, false), Ok(loopback));
        assert!(validate_bind_address(external, false).is_err());
        assert_eq!(validate_bind_address(external, true), Ok(external));
    }

    #[test]
    fn browser_capability_is_redacted_from_debug_output() {
        let token = "browser-capability-must-not-appear";
        let state = HyperChadAppState::new(BcodeClient::default_endpoint(), token);
        let state_debug = format!("{state:?}");
        assert!(state_debug.contains("[REDACTED]"));
        assert!(!state_debug.contains(token));

        let scope = RenderSubscriptionScope(format!("{token}:{}", SessionId::new()));
        assert!(!format!("{scope:?}").contains(token));

        #[cfg(feature = "renderer-html-actix")]
        {
            let context =
                html_actix::HtmlActixPresentationContext::new(Arc::from(token.to_owned()));
            let context_debug = format!("{context:?}");
            assert!(context_debug.contains("[REDACTED]"));
            assert!(!context_debug.contains(token));
        }
    }

    #[test]
    fn client_errors_use_stable_user_facing_language() {
        let cases = [
            (
                ClientError::RequestTimeout {
                    timeout: std::time::Duration::from_secs(15),
                },
                "The local Bcode service did not respond in time. Try again.",
            ),
            (
                ClientError::Server {
                    code: "session_repair_required".to_owned(),
                    message: "projection index tail mismatch at event 42".to_owned(),
                },
                "This session needs repair before its full history is available.",
            ),
            (
                ClientError::Server {
                    code: "permission_resolution_failed".to_owned(),
                    message: "internal permission provider detail".to_owned(),
                },
                "The action could not be completed. Try again.",
            ),
        ];

        for (error, expected) in cases {
            let message = client_error_message(&error);
            assert_eq!(message, expected);
            assert!(!message.contains("projection index"));
            assert!(!message.contains("provider detail"));
        }
    }

    #[test]
    fn browser_policy_launch_accepts_byte_limit_and_rejects_one_more() {
        let state = HyperChadAppState::new(BcodeClient::default_endpoint(), "secret");
        let mut encoded = serde_json::json!({
            "schema_version": 1, "revision": "test", "styles": {}, "bindings": [],
        })
        .to_string();
        encoded.push_str(&" ".repeat(1024 * 1024 - encoded.len()));
        assert!(state.clone().with_browser_policy(&encoded).is_ok());
        encoded.push(' ');
        assert!(state.with_browser_policy(&encoded).is_err());
    }

    #[test]
    fn access_token_authorization_requires_exact_query_value() {
        let state = HyperChadAppState::new(BcodeClient::default_endpoint(), "secret-token");
        let valid = RouteRequest::from_path(
            "/?token=secret-token",
            hyperchad::router::RequestInfo::default(),
        );
        let missing = RouteRequest::from_path("/", hyperchad::router::RequestInfo::default());
        let invalid = RouteRequest::from_path(
            "/?token=other-token",
            hyperchad::router::RequestInfo::default(),
        );

        assert!(state.authorizes(&valid));
        assert!(!state.authorizes(&missing));
        assert!(!state.authorizes(&invalid));
    }

    #[test]
    fn interaction_forms_cover_all_renderer_neutral_input_kinds() {
        use bcode_tool::{InteractionControlId, InteractionInput, InteractionNavigation};

        let form = |kind, control_id: Option<&str>, direction: Option<&str>| InteractionForm {
            session_id: SessionId::new().to_string(),
            interaction_id: "interaction-1".to_owned(),
            kind,
            control_id: control_id.map(str::to_owned),
            value: None,
            value_is_json: false,
            direction: direction.map(str::to_owned),
        };
        let cases = [
            (
                form(InteractionInputKind::Activate, Some("control"), None),
                InteractionInput::Activate {
                    control_id: InteractionControlId::new("control"),
                },
            ),
            (
                form(InteractionInputKind::Focus, Some("control"), None),
                InteractionInput::Focus {
                    control_id: InteractionControlId::new("control"),
                },
            ),
            (
                form(InteractionInputKind::Blur, Some("control"), None),
                InteractionInput::Blur {
                    control_id: InteractionControlId::new("control"),
                },
            ),
            (
                form(InteractionInputKind::Navigate, None, Some("next")),
                InteractionInput::Navigate {
                    direction: InteractionNavigation::Next,
                },
            ),
            (
                form(InteractionInputKind::Navigate, None, Some("previous")),
                InteractionInput::Navigate {
                    direction: InteractionNavigation::Previous,
                },
            ),
            (
                form(InteractionInputKind::Submit, None, None),
                InteractionInput::Submit,
            ),
            (
                form(InteractionInputKind::Cancel, None, None),
                InteractionInput::Cancel,
            ),
        ];

        for (form, expected) in cases {
            assert_eq!(interaction_input_from_form(&form), Ok(expected));
        }
    }

    #[test]
    fn interaction_change_form_preserves_plain_text_that_looks_like_json() {
        let form = InteractionForm {
            session_id: SessionId::new().to_string(),
            interaction_id: "interaction-1".to_owned(),
            kind: InteractionInputKind::Change,
            control_id: Some("answer".to_owned()),
            value: Some("true".to_owned()),
            value_is_json: false,
            direction: None,
        };

        assert_eq!(
            interaction_input_from_form(&form),
            Ok(bcode_tool::InteractionInput::Change {
                control_id: bcode_tool::InteractionControlId::new("answer"),
                value: bcode_tool::InteractionValue::String("true".to_owned()),
            })
        );
    }

    #[test]
    fn interaction_change_json_errors_do_not_echo_submitted_values() {
        for value in [
            r#"{"secret-answer": "private-value",}"#,
            r#"["private-value",]"#,
            "private-value",
        ] {
            let form = InteractionForm {
                session_id: SessionId::new().to_string(),
                interaction_id: "interaction-1".to_owned(),
                kind: InteractionInputKind::Change,
                control_id: Some("answer".to_owned()),
                value: Some(value.to_owned()),
                value_is_json: true,
                direction: None,
            };
            assert_eq!(
                interaction_input_from_form(&form),
                Err("invalid interaction value JSON".to_owned())
            );
        }
    }

    #[test]
    fn interaction_change_form_parses_explicit_json_values() {
        let form = InteractionForm {
            session_id: SessionId::new().to_string(),
            interaction_id: "interaction-1".to_owned(),
            kind: InteractionInputKind::Change,
            control_id: Some("toggle".to_owned()),
            value: Some("true".to_owned()),
            value_is_json: true,
            direction: None,
        };

        assert_eq!(
            interaction_input_from_form(&form),
            Ok(bcode_tool::InteractionInput::Change {
                control_id: bcode_tool::InteractionControlId::new("toggle"),
                value: bcode_tool::InteractionValue::Bool(true),
            })
        );
    }

    #[test]
    fn generic_unknown_interactions_support_submit_cancel_and_reject_controller_only_inputs() {
        let exchange = bcode_session_models::ToolExchangeRequest {
            invocation_id: "call-unknown".to_owned(),
            exchange_id: "exchange-unknown".to_owned(),
            producer_id: "unknown.plugin".to_owned(),
            schema: "unknown.request".to_owned(),
            schema_version: 7,
            payload: serde_json::json!({"original": true}),
            response_policy: bcode_session_models::ToolExchangeResponsePolicy::Required,
        };
        let form = |kind, value: Option<&str>, value_is_json| InteractionForm {
            session_id: SessionId::new().to_string(),
            interaction_id: exchange.exchange_id.clone(),
            kind,
            control_id: None,
            value: value.map(str::to_owned),
            value_is_json,
            direction: None,
        };

        assert_eq!(
            generic_interaction_resolution(&form(
                InteractionInputKind::Submit,
                Some("{\"accepted\":true}"),
                true
            ),),
            Ok(Some((
                bcode_session_models::ToolExchangeResolution::Responded {
                    payload: serde_json::json!({"accepted": true}),
                },
                "interaction submitted",
            )))
        );
        assert_eq!(
            generic_interaction_resolution(&form(InteractionInputKind::Submit, None, false),),
            Err("interaction response is required".to_owned())
        );
        for (value, is_json, payload) in [
            ("null", true, serde_json::Value::Null),
            ("", false, serde_json::Value::String(String::new())),
        ] {
            assert_eq!(
                generic_interaction_resolution(&form(
                    InteractionInputKind::Submit,
                    Some(value),
                    is_json
                ),),
                Ok(Some((
                    bcode_session_models::ToolExchangeResolution::Responded { payload },
                    "interaction submitted",
                )))
            );
        }
        assert_eq!(
            generic_interaction_resolution(&form(InteractionInputKind::Cancel, None, false),),
            Ok(Some((
                bcode_session_models::ToolExchangeResolution::Cancelled,
                "interaction cancelled",
            )))
        );
        assert_eq!(
            generic_interaction_resolution(&form(InteractionInputKind::Focus, None, false),),
            Ok(None)
        );
        for invalid in ["{", r#"{"private-answer":"secret",}"#, "private-answer"] {
            assert_eq!(
                generic_interaction_resolution(&form(
                    InteractionInputKind::Submit,
                    Some(invalid),
                    true
                ),),
                Err("invalid interaction response JSON".to_owned())
            );
        }

        let adapter = generic_interaction_adapter(&exchange);
        assert_eq!(adapter.producer_id, exchange.producer_id);
        assert_eq!(adapter.exchange_schema, exchange.schema);
        assert_eq!(adapter.min_schema_version, 7);
        assert_eq!(adapter.max_schema_version, 7);
    }

    #[test]
    fn interaction_navigation_form_requires_valid_direction() {
        let form = InteractionForm {
            session_id: SessionId::new().to_string(),
            interaction_id: "interaction-1".to_owned(),
            kind: InteractionInputKind::Navigate,
            control_id: None,
            value: None,
            value_is_json: false,
            direction: Some("sideways".to_owned()),
        };

        assert_eq!(
            interaction_input_from_form(&form),
            Err("interaction navigation direction must be next or previous".to_owned())
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn daemon_failure_route_renders_semantic_unavailable_state() {
        let socket_dir = tempfile::Builder::new()
            .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .tempdir()
            .expect("missing daemon socket directory");
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(socket_dir.path().join("missing.sock"));
        let state = HyperChadAppState::new(BcodeClient::new(endpoint), "failure-token");
        let content = router_from_state(state)
            .navigate(hyperchad::router::RouteRequest::from_path(
                "/?token=failure-token",
                hyperchad::router::RequestInfo::default(),
            ))
            .await
            .expect("failure route")
            .expect("failure content");
        let rendered = format!("{content:?}");

        assert!(rendered.contains("The local Bcode service is unavailable."));
        assert!(rendered.contains("Session unavailable"));
        assert!(!rendered.contains("IPC transport"));
        assert!(!rendered.contains("missing.sock"));
    }

    #[cfg(feature = "renderer-html-actix")]
    #[test]
    fn live_updates_target_stable_application_content_fragment() {
        let context =
            html_actix::HtmlActixPresentationContext::new(Arc::<str>::from("fragment-token"));
        let fragment = live_update_fragment(&SessionViewSnapshot::empty(), &[], &context)
            .expect("application fragment");
        assert_eq!(
            fragment.str_id.as_deref(),
            Some("bcode-application-content")
        );
        assert!(format!("{fragment:?}").contains("composer-region"));

        let view = live_update_view(&SessionViewSnapshot::empty(), &[], &context)
            .expect("application fragment view");
        assert!(view.primary.is_none());
        assert_eq!(view.fragments.len(), 1);
        assert!(matches!(
            &view.fragments[0].selector,
            hyperchad::renderer::transformer::models::Selector::Id(id)
                if id == "bcode-application-content"
        ));
    }

    #[cfg(feature = "renderer-html-actix")]
    #[test]
    fn representative_long_snapshot_render_measurement_stays_bounded() {
        const LIVE_UPDATES: u32 = 20;

        let mut snapshot = SessionViewSnapshot::empty();
        snapshot.session_id = Some(SessionId::new());
        snapshot.connection_status =
            bcode_session_view_models::SessionConnectionViewStatus::Attached;
        snapshot.composer.can_submit = true;
        snapshot.transcript.items = (0..500)
            .map(|index| bcode_session_view_models::TranscriptViewItem {
                output_location: None,
                id: bcode_session_view_models::TranscriptViewItemId::new(format!(
                    "performance:{index}"
                )),
                revision: 1,
                sequence: Some(index + 1),
                timestamp_ms: Some(index + 1),
                streaming: index == 499,
                kind: bcode_session_view_models::TranscriptViewItemKind::AssistantMessage {
                    message: bcode_session_view_models::ChatMessageView::markdown(format!(
                        "## Streamed response {index}\n\n{}",
                        "representative bounded content ".repeat(20)
                    )),
                },
            })
            .collect();
        snapshot.transcript.revision = 1;
        snapshot.transcript.source_start_sequence = Some(1);
        snapshot.transcript.source_end_sequence = Some(500);

        let context = html_actix::HtmlActixPresentationContext::new(Arc::from("measure-token"));
        let started = std::time::Instant::now();
        let initial_fragment = live_update_fragment(&snapshot, &[], &context)
            .expect("representative application fragment");
        let build_elapsed = started.elapsed();
        let started = std::time::Instant::now();
        let html = hyperchad::renderer_html::html::container_to_html(
            &initial_fragment,
            &hyperchad::renderer_html::DefaultHtmlTagRenderer::default(),
        )
        .expect("representative HTML");
        let html_elapsed = started.elapsed();

        let live_started = std::time::Instant::now();
        let mut transferred_bytes = 0_usize;
        for update_index in 1..=LIVE_UPDATES {
            let revision = u64::from(update_index) + 1;
            snapshot.revision = revision;
            snapshot.transcript.revision = revision;
            let last = snapshot
                .transcript
                .items
                .last_mut()
                .expect("streaming transcript item");
            last.revision = revision;
            last.kind = bcode_session_view_models::TranscriptViewItemKind::AssistantMessage {
                message: bcode_session_view_models::ChatMessageView::markdown(format!(
                    "## Streamed response 499\n\n{} update {revision}",
                    "representative bounded content ".repeat(20)
                )),
            };
            let fragment =
                live_update_fragment(&snapshot, &[], &context).expect("live application fragment");
            assert_eq!(
                fragment.str_id.as_deref(),
                Some("bcode-application-content")
            );
            let update_html = hyperchad::renderer_html::html::container_to_html(
                &fragment,
                &hyperchad::renderer_html::DefaultHtmlTagRenderer::default(),
            )
            .expect("live update HTML");
            assert!(!update_html.contains("id=\"bcode-web-shell\""));
            transferred_bytes = transferred_bytes.saturating_add(update_html.len());
        }
        let live_elapsed = live_started.elapsed();
        let updates_per_second =
            f64::from(LIVE_UPDATES) / live_elapsed.as_secs_f64().max(f64::EPSILON);

        eprintln!(
            "HyperChad representative scoped snapshot: build={build_elapsed:?} html={html_elapsed:?} bytes={} live_updates={LIVE_UPDATES} live_elapsed={live_elapsed:?} updates_per_second={updates_per_second:.1} transferred_bytes={transferred_bytes}",
            html.len()
        );
        assert!(html.contains("Streamed response 499"));
        assert!(html.len() < 4 * 1024 * 1024);
        assert!(build_elapsed < std::time::Duration::from_secs(2));
        assert!(html_elapsed < std::time::Duration::from_secs(2));
        assert!(live_elapsed < std::time::Duration::from_secs(5));
        assert!(updates_per_second >= 4.0);
        assert!(transferred_bytes < 80 * 1024 * 1024);
    }

    #[cfg(feature = "renderer-html-actix")]
    #[tokio::test]
    async fn html_actix_app_build_smoke_test() {
        tokio::task::yield_now().await;
        let state = HyperChadAppState::new(BcodeClient::default_endpoint(), "scope-token");
        let builder = init_with_snapshot(SessionViewSnapshot::empty(), Vec::new());
        let app = build_app(builder).expect("HTML/Actix application should build");
        let renderer = app.renderer.clone();
        configure_live_updates(&renderer, &state);
        assert!(
            state
                .renderer_tx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
        );
        drop(app);
    }

    #[cfg(feature = "renderer-html-actix")]
    #[test]
    fn html_actix_owned_runtime_app_build_smoke_test() {
        let builder = init_with_snapshot(SessionViewSnapshot::empty(), Vec::new());
        let (app, runtime) =
            build_app_with_runtime(builder).expect("HTML/Actix application runtime should build");
        drop(app);
        drop(runtime);
    }

    #[test]
    fn hyperchad_state_retains_explicit_launch_working_directory() {
        let launch_working_directory = std::path::PathBuf::from("/tmp/hyperchad-workspace");
        let state = HyperChadAppState::new_in_working_directory(
            BcodeClient::default_endpoint(),
            "scope-token",
            launch_working_directory.clone(),
        );

        assert_eq!(
            state.launch_working_directory.as_ref(),
            &launch_working_directory
        );
    }

    #[test]
    fn hyperchad_router_smoke_test() {
        let app_router = router(SessionViewSnapshot::empty(), Vec::new());
        drop(app_router);
    }
}
