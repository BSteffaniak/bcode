//! `/workflows` inside bcode's terminal UI, and run cards in the transcript.
//!
//! * The `workflows` surface embeds [`WorkflowUi`] full screen. Its host ([`SurfaceHost`])
//!   reaches the daemon's workflow service through [`ServiceHost`] and adapts the plugin TUI
//!   host for the rest: the theme bcode presents, the clipboard, redraws and opening an agent
//!   step's session (bcode's own session navigation).
//! * Keybindings are the workflow UI's `workflows.*` actions, registered with bcode so that
//!   `[tui.keybindings.scopes."workflows.*"]` overrides are validated like any other; the
//!   surface applies those overrides.
//! * A `workflow.run` result shows in the transcript as a run card: the run, its status and
//!   its steps ([`card`]).

pub mod card;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use bcode_plugin_sdk::tui::{
    BoxedPluginTuiSurface, PluginTuiAction, PluginTuiEventResult, PluginTuiHost, PluginTuiRegistry,
    PluginTuiSurface, PluginTuiSurfaceFactory, PluginTuiSurfaceFuture, PluginTuiSurfaceOpenRequest,
    PluginTuiTheme,
};
use bcode_session_models::SessionId;
use bcode_workflow_ui::keymap::Action;
use bcode_workflow_ui::models::{RunId, Timestamp};
use bcode_workflow_ui::ui_models::{
    AbortTarget, CatalogSnapshot, PersonRequest, RetryTarget, RunList, RunSnapshot, SessionGlance,
    SignalTarget, StartRun,
};
use bcode_workflow_ui::{
    ComponentTheme, Feed, HostError, HostFuture, HostTask, UiOptions, WorkflowUi, WorkflowUiHost,
};
use bcode_workflow_ui_client::person::DaemonPersonRequests;
use bcode_workflow_ui_client::{LaunchSelection, ServiceHost, ServiceHostOptions, WorkflowClient};
use bmux_tui::event::{Event, EventOutcome};
use bmux_tui::geometry::Rect;
use bmux_tui::paint::PaintCx;

pub use crate::{SURFACE_KIND, TARGET_OPTION};

/// Option naming a run to open at once.
pub const RUN_OPTION: &str = "run";

/// Register the workflow surface, its keymap actions, the `/workflows` composer grammar and
/// the run card.
#[must_use]
pub fn tui_registry() -> PluginTuiRegistry {
    let mut registry = PluginTuiRegistry::default();
    for action in Action::ALL {
        registry.register_keymap_action(action.definition());
    }
    registry.register_factory(Box::new(Factory));
    // A fresh registry has no contributor of this kind, so registering cannot conflict.
    let _ = registry.register_composer_contributor(Box::new(crate::completion::TargetContributor));
    registry.register_visual_adapter([card::ADAPTER_ID], Box::new(card::RunCardAdapter));
    registry
}

struct Factory;

impl PluginTuiSurfaceFactory for Factory {
    fn surface_kind(&self) -> &'static str {
        SURFACE_KIND
    }

    fn open(&self, request: PluginTuiSurfaceOpenRequest) -> PluginTuiSurfaceFuture {
        Box::pin(async move {
            let runtime = tokio::runtime::Handle::try_current()
                .map_err(|error| format!("workflows need bcode's runtime: {error}"))?;
            let host = Arc::new(SurfaceHost::new(ServiceHost::new(
                WorkflowClient::daemon(),
                ServiceHostOptions {
                    workspace: request.repo_path.filter(|path| path.is_absolute()),
                    session: request.session_id.map(|session| session.to_string()),
                    keymap_overrides: crate::config::ui_keymap_overrides(),
                    person_requests: Some(Arc::new(DaemonPersonRequests::default_endpoint())),
                    launch_selection: LaunchSelection::Client,
                    ..ServiceHostOptions::default()
                },
                runtime,
            )));
            let target = [TARGET_OPTION, RUN_OPTION]
                .iter()
                .find_map(|option| request.options.get(*option))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|target| !target.is_empty())
                .map(str::to_owned);
            Ok(Box::new(WorkflowSurface::new(host, target.as_deref())) as BoxedPluginTuiSurface)
        })
    }
}

/// What the surface owes bcode after the UI asked its host for something.
#[derive(Default)]
struct Pending {
    /// Sessions to open, oldest first.
    sessions: Vec<String>,
    /// Text to copy.
    copies: Vec<String>,
    /// The inbox was asked for.
    inbox: bool,
}

/// bcode's host, once a call has lent it.
type RetainedHost = Arc<Mutex<Option<Arc<dyn PluginTuiHost>>>>;

/// The workflow UI's host inside bcode's terminal UI.
pub struct SurfaceHost {
    service: ServiceHost,
    /// bcode's host, retained from the first call that lends it. The service's feeds ask it
    /// for a frame whenever they deliver.
    bcode: RetainedHost,
    theme: Mutex<(ComponentTheme, u64)>,
    pending: Mutex<Pending>,
}

impl SurfaceHost {
    /// A host over `service`. Every feed the service delivers asks bcode for a frame, so
    /// the surface follows the daemon without waiting for input.
    #[must_use]
    pub fn new(service: ServiceHost) -> Self {
        let bcode: RetainedHost = Arc::new(Mutex::new(None));
        let retained = Arc::clone(&bcode);
        service.connect_redraw(Arc::new(move || {
            let host = retained
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            if let Some(host) = host {
                host.request_redraw();
            }
        }));
        Self {
            service,
            bcode,
            theme: Mutex::new((ComponentTheme::default(), 0)),
            pending: Mutex::new(Pending::default()),
        }
    }

    /// Keep bcode's host for calls that arrive without one (feeds, finished actions).
    fn retain(&self, host: &dyn PluginTuiHost) {
        let mut retained = self.bcode.lock().unwrap_or_else(PoisonError::into_inner);
        if retained.is_none() {
            *retained = host.retained_product_host();
        }
    }

    fn bcode(&self) -> Option<Arc<dyn PluginTuiHost>> {
        self.bcode
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Present `theme`; the UI restyles when it differs from the last one.
    fn present_theme(&self, theme: Option<&PluginTuiTheme>) {
        let Some(component) = theme.and_then(PluginTuiTheme::component_theme) else {
            return;
        };
        let mut current = self.theme.lock().unwrap_or_else(PoisonError::into_inner);
        if current.0 != component {
            *current = (component, current.1 + 1);
        }
    }

    fn take_pending(&self) -> Pending {
        std::mem::take(&mut *self.pending.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl WorkflowUiHost for SurfaceHost {
    fn theme(&self) -> ComponentTheme {
        self.theme.lock().unwrap_or_else(PoisonError::into_inner).0
    }

    fn theme_generation(&self) -> u64 {
        self.theme.lock().unwrap_or_else(PoisonError::into_inner).1
    }

    fn keymap_overrides(&self) -> BTreeMap<String, BTreeMap<String, String>> {
        self.service.keymap_overrides()
    }

    fn now(&self) -> Timestamp {
        self.service.now()
    }

    fn subscribe_catalog(&self) -> Result<Feed<CatalogSnapshot>, HostError> {
        self.service.subscribe_catalog()
    }

    fn subscribe_runs(&self) -> Result<Feed<RunList>, HostError> {
        self.service.subscribe_runs()
    }

    fn subscribe_run(&self, run: RunId) -> Result<Feed<RunSnapshot>, HostError> {
        self.service.subscribe_run(run)
    }

    fn start_run(&self, request: StartRun) -> HostFuture<RunId> {
        self.service.start_run(request)
    }

    fn abort(&self, target: AbortTarget, reason: Option<String>) -> HostFuture<()> {
        self.service.abort(target, reason)
    }

    fn signal(
        &self,
        target: SignalTarget,
        value: serde_json::Value,
    ) -> HostFuture<bcode_workflow_ui::models::SignalDelivery> {
        self.service.signal(target, value)
    }

    fn retry(&self, target: RetryTarget) -> HostFuture<RunId> {
        self.service.retry(target)
    }

    fn detach(&self, run: RunId) -> HostFuture<()> {
        self.service.detach(run)
    }

    fn session_glance(&self, session_id: String) -> HostFuture<SessionGlance> {
        self.service.session_glance(session_id)
    }

    fn person_requests(&self, session_id: String) -> HostFuture<Vec<PersonRequest>> {
        self.service.person_requests(session_id)
    }

    fn resolve_permission(
        &self,
        permission_id: String,
        approved: bool,
        remember: bool,
    ) -> HostFuture<bool> {
        self.service
            .resolve_permission(permission_id, approved, remember)
    }

    /// bcode opens the inbox through the inbox plugin's own command, as `/inbox` does. When
    /// the inbox plugin is disabled, bcode reports that the command is unavailable.
    fn open_inbox(&self) -> HostFuture<()> {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .inbox = true;
        self.request_redraw();
        Box::pin(async { Ok(()) })
    }

    /// bcode opens the session in its chat view in place of the surface.
    fn open_session(&self, session_id: String) -> HostFuture<()> {
        let valid = session_id.parse::<SessionId>().is_ok();
        if valid {
            self.pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .sessions
                .push(session_id.clone());
            self.request_redraw();
        }
        Box::pin(async move {
            if valid {
                Ok(())
            } else {
                Err(HostError::rejected(format!(
                    "{session_id} is not a session id"
                )))
            }
        })
    }

    fn save_definition(
        &self,
        path: Option<std::path::PathBuf>,
        workflow: bcode_workflow_ui::models::Workflow,
    ) -> HostFuture<std::path::PathBuf> {
        self.service.save_definition(path, workflow)
    }

    /// Copied through bcode's clipboard once the surface next holds bcode's host.
    fn copy_to_clipboard(&self, text: &str) -> Result<(), HostError> {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .copies
            .push(text.to_owned());
        self.request_redraw();
        Ok(())
    }

    fn open_url(&self, url: &str) -> Result<(), HostError> {
        bcode_workflow_ui::desktop::open_url(url)
    }

    fn spawn(&self, task: HostTask) {
        match self.bcode() {
            Some(bcode) => bcode.spawn(task),
            None => self.service.spawn(task),
        }
    }

    fn request_redraw(&self) {
        if let Some(bcode) = self.bcode() {
            bcode.request_redraw();
        }
    }
}

/// What opens the inbox: the inbox plugin's own open command, as `/inbox` and `alt+i` run it.
#[must_use]
pub fn open_inbox_action() -> PluginTuiAction {
    PluginTuiAction::InvokePluginCommand {
        plugin_id: bcode_inbox_plugin_models::INBOX_PLUGIN_ID.to_owned(),
        command_id: bcode_inbox_plugin_models::INBOX_OPEN_COMMAND.to_owned(),
        arguments: None,
    }
}

/// The `/workflows` surface: [`WorkflowUi`] over a [`SurfaceHost`].
pub struct WorkflowSurface {
    host: Arc<SurfaceHost>,
    ui: WorkflowUi,
    /// Where the last frame put the UI, to bring pointer events into its coordinates.
    origin: (u16, u16),
    /// When the animation asked for its next frame.
    next_frame: Arc<Mutex<Option<Instant>>>,
}

impl WorkflowSurface {
    /// The UI over `host`, opening `target` when given: a catalog entry's launch form or a
    /// run.
    #[must_use]
    pub fn new(host: Arc<SurfaceHost>, target: Option<&str>) -> Self {
        let mut ui = WorkflowUi::new(
            Arc::clone(&host) as Arc<dyn WorkflowUiHost>,
            UiOptions::default(),
        );
        if let Some(target) = target {
            ui.open_target(target, Instant::now());
        }
        Self {
            host,
            ui,
            origin: (0, 0),
            next_frame: Arc::new(Mutex::new(None)),
        }
    }

    /// The embedded UI.
    #[must_use]
    pub const fn ui(&self) -> &WorkflowUi {
        &self.ui
    }

    /// What the UI asked of bcode since the last call: open the inbox or a session, or
    /// nothing. Copies run through `host` at once.
    fn settle(&self, host: &dyn PluginTuiHost) -> Option<PluginTuiAction> {
        self.host.retain(host);
        let pending = self.host.take_pending();
        for text in pending.copies {
            if let Err(error) = host.copy_text(text) {
                tracing::debug!(%error, "workflow: clipboard unavailable");
            }
        }
        if pending.inbox {
            return Some(open_inbox_action());
        }
        pending
            .sessions
            .into_iter()
            .find_map(|session| session.parse::<SessionId>().ok())
            .map(|session_id| PluginTuiAction::OpenSession { session_id })
    }

    /// Ask bcode for a frame when the animation's next one is due.
    fn schedule_frame(&self, now: Instant, due: Option<Instant>) {
        let Some(due) = due else { return };
        let mut scheduled = self
            .next_frame
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if scheduled.is_some_and(|at| at <= due && at > now) {
            return;
        }
        *scheduled = Some(due);
        drop(scheduled);
        let Some(bcode) = self.host.bcode() else {
            return;
        };
        let next_frame = Arc::clone(&self.next_frame);
        let redraw = Arc::clone(&bcode);
        bcode.spawn(Box::pin(async move {
            tokio::time::sleep_until(tokio::time::Instant::from_std(due)).await;
            let mut scheduled = next_frame.lock().unwrap_or_else(PoisonError::into_inner);
            if *scheduled == Some(due) {
                *scheduled = None;
            }
            drop(scheduled);
            redraw.request_redraw();
        }));
    }

    /// `event` in the UI's coordinates.
    fn local(&self, event: &Event) -> Event {
        match event {
            Event::Mouse(mouse) if self.origin != (0, 0) => {
                let mut mouse = *mouse;
                mouse.position.x = mouse.position.x.saturating_sub(self.origin.0);
                mouse.position.y = mouse.position.y.saturating_sub(self.origin.1);
                Event::Mouse(mouse)
            }
            other => other.clone(),
        }
    }
}

impl PluginTuiSurface for WorkflowSurface {
    fn id(&self) -> &'static str {
        SURFACE_KIND
    }

    fn title(&self) -> &'static str {
        "Workflows"
    }

    fn prepare_keymap(&mut self, host: &dyn PluginTuiHost) {
        self.host.retain(host);
    }

    fn preferred_height(&mut self, _width: u16) -> u16 {
        u16::MAX
    }

    fn render(&mut self, area: Rect, frame: &mut PaintCx<'_, '_>) {
        self.render_with_theme(area, frame, None);
    }

    fn render_with_theme(
        &mut self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        theme: Option<&PluginTuiTheme>,
    ) {
        self.host.present_theme(theme);
        let now = Instant::now();
        self.ui.poll(now);
        self.origin = (area.x, area.y);
        let local = bmux_tui::paint::LocalRect::new(0, 0, area.width, area.height);
        let ui = &mut self.ui;
        frame.with_child(i32::from(area.x), i64::from(area.y), local, |cx| {
            ui.paint(cx, now);
        });
        let due = self.ui.advance(now);
        self.schedule_frame(now, due);
    }

    fn render_with_host(
        &mut self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        theme: Option<&PluginTuiTheme>,
        host: &dyn PluginTuiHost,
    ) {
        self.host.retain(host);
        self.render_with_theme(area, frame, theme);
    }

    fn handle_event(&mut self, event: &Event, host: &dyn PluginTuiHost) -> PluginTuiAction {
        self.handle_event_result(event, host).action
    }

    fn handle_event_result(
        &mut self,
        event: &Event,
        host: &dyn PluginTuiHost,
    ) -> PluginTuiEventResult {
        self.host.retain(host);
        let now = Instant::now();
        self.ui.poll(now);
        let response = self.ui.handle_event(&self.local(event), now);
        if response.exit {
            return PluginTuiEventResult {
                outcome: EventOutcome::Handled,
                action: PluginTuiAction::Close { outcome: None },
            };
        }
        if let Some(action) = self.settle(host) {
            return PluginTuiEventResult {
                outcome: EventOutcome::Handled,
                action,
            };
        }
        // The surface owns the whole screen: input it does not use goes nowhere else.
        if response.redraw {
            PluginTuiEventResult {
                outcome: EventOutcome::Redraw,
                action: PluginTuiAction::Redraw,
            }
        } else {
            PluginTuiEventResult::consumed()
        }
    }

    fn poll(&mut self, host: &dyn PluginTuiHost) -> PluginTuiAction {
        self.host.retain(host);
        let changed = self.ui.poll(Instant::now());
        if let Some(action) = self.settle(host) {
            return action;
        }
        if changed {
            PluginTuiAction::Redraw
        } else {
            PluginTuiAction::None
        }
    }

    fn has_pending_effects(&self) -> bool {
        false
    }

    fn session_navigation_finished(&mut self, session_id: SessionId, result: Result<(), String>) {
        if let Err(error) = result {
            tracing::debug!(%session_id, %error, "workflow: session navigation failed");
        }
        self.host.request_redraw();
    }
}
