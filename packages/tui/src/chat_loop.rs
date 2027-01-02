//! Main chat event loop for the TUI.

use bcode_plugin_sdk::path::display_from_current_dir;
use std::collections::{BTreeSet, VecDeque};
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bcode_client::{BcodeClient, ClientError};
use bcode_command::CommandAction;
use bcode_config::TuiConfig;
use bcode_ipc::{ComposerDraftScope, Event as BcodeEvent};
use bcode_session_models::SessionEventKind;
use bcode_tui_theme::appearance::NO_PROFILE;
use bmux_keyboard::KeyStroke;
use bmux_tui::event::Event;
use bmux_tui::geometry::Rect;
use bmux_tui::terminal::Terminal;

use super::activity::ActivityState;
use super::artifact_stream::{ActiveArtifactFetchCompletion, ArtifactStreamCoordinator};
use super::command_palette::BmuxCommandPalette;
use super::daemon_issue;
use super::effects::{DaemonObservation, LimitWaitRead, TuiEffect, TuiEffectResult};
use super::interactive_surface::{
    InteractiveSurfaceEventOutcome, InteractiveSurfaceQueue, InteractiveSurfaceRequest,
    InteractiveSurfaceState,
};
use super::keymap::BmuxKeyMap;
use super::permission_dialog::PermissionDialogState;
use super::session_flow::{self, ActiveChat};
use super::{
    TuiError, command_palette_render, history_flow, permission_dialog_render, render,
    slash_palette, slash_palette_render, thinking_dialog_render, timeline_dialog_render,
};

const DRAFT_SAVE_DEBOUNCE: Duration = Duration::from_millis(900);
#[derive(Debug, Clone)]
pub struct DraftAutosave {
    launch_working_directory: std::path::PathBuf,
    last_seen_text: String,
    last_saved_text: Option<String>,
    dirty: bool,
    save_at: Option<Instant>,
}

impl DraftAutosave {
    pub fn new(launch_working_directory: std::path::PathBuf, initial_text: String) -> Self {
        Self {
            launch_working_directory,
            last_seen_text: initial_text.clone(),
            last_saved_text: Some(initial_text),
            dirty: false,
            save_at: None,
        }
    }

    fn scope(&self, chat: &ActiveChat) -> ComposerDraftScope {
        chat.attached_session_id().map_or_else(
            || ComposerDraftScope::DraftSession {
                launch_working_directory: self.launch_working_directory.clone(),
            },
            |session_id| ComposerDraftScope::Session { session_id },
        )
    }

    pub(super) fn observe(&mut self, chat: &ActiveChat, now: Instant) {
        let text = chat.app.unsent_text();
        if text == self.last_seen_text {
            return;
        }
        self.last_seen_text = text.into_owned();
        self.dirty = true;
        self.save_at = Some(now + DRAFT_SAVE_DEBOUNCE);
    }

    pub(super) fn next_save_at(&self) -> Option<Instant> {
        self.dirty.then_some(self.save_at).flatten()
    }

    pub(super) fn reset_for_session_change(&mut self) {
        self.last_saved_text = None;
        self.dirty = true;
        self.save_at = Some(Instant::now());
    }

    const fn mark_save_started(&mut self) {
        self.dirty = false;
        self.save_at = None;
    }

    fn mark_save_completed(&mut self, saved_text: String) {
        self.last_saved_text = Some(saved_text);
    }

    fn pending_save(&self, chat: &ActiveChat) -> Option<(ComposerDraftScope, String)> {
        let text = chat.app.unsent_text();
        if !self.dirty && self.last_saved_text.as_deref() == Some(&*text) {
            return None;
        }
        Some((self.scope(chat), text.into_owned()))
    }

    /// Whether the composer or a waiting message differs from what the daemon has, as far as this
    /// view knows. Another client may have written there since, which only a change may replace.
    pub(super) fn is_changed(&self, chat: &ActiveChat) -> bool {
        self.last_saved_text.as_deref() != Some(&*chat.app.unsent_text())
    }

    /// The text that this view begins with was not read from the daemon.
    pub(super) fn begin_unsaved(&mut self) {
        self.last_saved_text = None;
        self.mark_dirty_now();
    }

    pub(super) fn mark_dirty_now(&mut self) {
        self.dirty = true;
        self.save_at = Some(Instant::now());
    }
}

/// One command palette activation carrying its declared session applicability.
///
/// Keeping the requirement alongside the action ensures the host can enforce declared
/// applicability before dispatching any command side effect.
pub struct CommandDispatchRequest {
    pub action: CommandAction,
    pub session: bcode_command::CommandSessionRequirement,
}

impl CommandDispatchRequest {
    #[must_use]
    pub fn from_contribution(contribution: bcode_command::CommandContribution) -> Self {
        Self {
            action: contribution.action,
            session: contribution.session,
        }
    }
}

pub enum SlashPaletteRootOutcome {
    Unhandled,
    Handled,
    Submit,
}

pub enum ThinkingDialogRootOutcome {
    Unhandled,
    Handled,
    Apply {
        effort: Option<String>,
        summary: Option<String>,
        visible: bool,
        mode: bcode_config::TuiThinkingMode,
    },
}

pub enum TimelineDialogRootOutcome {
    Unhandled,
    Handled,
    Jump(super::timeline_dialog::TimelineEntry),
}

type PluginSurfaceOutcome = (String, bcode_plugin_sdk::tui::PluginTuiAction);

type PluginEffectCompletion = (
    bcode_plugin_sdk::tui::BoxedPluginTuiSurface,
    bcode_plugin_sdk::tui::PluginTuiAction,
);

/// Whether dispatched plugin effects still have a verifiable completion path.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PluginEffectIntegrity {
    Verifiable,
    UnknownEffects,
}

struct RootPluginSurface {
    plugin_id: String,
    surface: Option<bcode_plugin_sdk::tui::BoxedPluginTuiSurface>,
    drain: Option<tokio::sync::oneshot::Receiver<PluginEffectCompletion>>,
    drain_task: Option<tokio::task::JoinHandle<()>>,
    navigation_callback: Option<(bcode_session_models::SessionId, Result<(), String>)>,
    effect_integrity: PluginEffectIntegrity,
    close_after_drain: bool,
    close_outcome: Option<serde_json::Value>,
    effects_pending: bool,
    session_navigation_attached: bool,
    deferred_input: std::collections::VecDeque<Event>,
    invalidation: bmux_tui_runtime::InvalidationSignal,
    active_tasks: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    pending_session_navigation: Option<bcode_session_models::SessionId>,
    /// The session the chat showed when the surface opened. Opening a session from the
    /// surface lends the chat to it; closing the surface gives the chat back to this one.
    origin_session: Option<bcode_session_models::SessionId>,
}

/// Input held while an operation owns a plugin surface. Pointer motion and resizes coalesce,
/// so the bound is reached only by discrete input arriving faster than a stalled operation
/// settles; past it newer input is dropped and logged, and the surface stays open.
const DEFERRED_PLUGIN_INPUT_LIMIT: usize = 4096;

/// Whether `next` makes `previous` redundant when both are still queued: only the latest
/// pointer position (without a held button) and the latest terminal size matter.
fn deferred_input_supersedes(previous: &Event, next: &Event) -> bool {
    match (previous, next) {
        (Event::Resize(_), Event::Resize(_)) => true,
        (Event::Mouse(previous), Event::Mouse(next)) => {
            previous.kind == bmux_tui::event::MouseEventKind::Move
                && next.kind == bmux_tui::event::MouseEventKind::Move
                && previous.modifiers == next.modifiers
        }
        _ => false,
    }
}

impl RootPluginSurface {
    /// Queue input behind any already queued tail, coalescing superseded pointer motion and
    /// resizes. The queue is bounded; it never closes the surface.
    fn defer_input(&mut self, event: Event) {
        if let Some(previous) = self.deferred_input.back_mut()
            && deferred_input_supersedes(previous, &event)
        {
            *previous = event;
            return;
        }
        if self.deferred_input.len() >= DEFERRED_PLUGIN_INPUT_LIMIT {
            tracing::warn!(
                plugin_id = %self.plugin_id,
                limit = DEFERRED_PLUGIN_INPUT_LIMIT,
                "plugin surface input queue is full; dropping input"
            );
            return;
        }
        self.deferred_input.push_back(event);
    }

    /// Replay all queued input in order before any drain starts. Replay stops early only at
    /// an action the root must apply first (close, navigation, commands); the rest stays
    /// queued for the next poll.
    fn replay_deferred_input(
        &mut self,
        host: &dyn bcode_plugin_sdk::tui::PluginTuiHost,
    ) -> bcode_plugin_sdk::tui::PluginTuiAction {
        use bcode_plugin_sdk::tui::PluginTuiAction;
        let Some(active) = self.surface.as_mut() else {
            return PluginTuiAction::None;
        };
        let mut redraw = false;
        while let Some(event) = self.deferred_input.pop_front() {
            let result =
                super::plugin_surface_host::compose_surface_input(active.as_mut(), &event, host);
            self.effects_pending |= result.outcome != bmux_tui::event::EventOutcome::Ignored
                || !matches!(result.action, PluginTuiAction::None);
            redraw |= result.outcome == bmux_tui::event::EventOutcome::Redraw;
            match result.action {
                PluginTuiAction::None => {}
                PluginTuiAction::Redraw => redraw = true,
                action => {
                    if !self.deferred_input.is_empty() {
                        self.invalidation.request();
                    }
                    return action;
                }
            }
        }
        if redraw {
            PluginTuiAction::Redraw
        } else {
            PluginTuiAction::None
        }
    }

    fn observe_finished_drain_task(
        &mut self,
    ) -> Result<(), bcode_plugin_sdk::tui::PluginTuiAction> {
        // A task may have sent its result just before finishing its wakeup. Observe its
        // terminal result before allowing another exclusive operation to replace it.
        if self
            .drain_task
            .as_ref()
            .is_some_and(tokio::task::JoinHandle::is_finished)
        {
            let mut task = self.drain_task.take().expect("finished task exists");
            let mut context = std::task::Context::from_waker(std::task::Waker::noop());
            match std::future::Future::poll(std::pin::Pin::new(&mut task), &mut context) {
                std::task::Poll::Ready(Ok(())) => {}
                std::task::Poll::Ready(Err(_)) => {
                    self.drain = None;
                    self.effect_integrity = PluginEffectIntegrity::UnknownEffects;
                    return Err(bcode_plugin_sdk::tui::PluginTuiAction::None);
                }
                std::task::Poll::Pending => self.drain_task = Some(task),
            }
        }
        Ok(())
    }

    fn accept_drain_completion(
        &mut self,
        active: bcode_plugin_sdk::tui::BoxedPluginTuiSurface,
        action: bcode_plugin_sdk::tui::PluginTuiAction,
        host: &dyn bcode_plugin_sdk::tui::PluginTuiHost,
    ) -> bcode_plugin_sdk::tui::PluginTuiAction {
        self.surface = Some(active);
        self.drain = None;
        if let Some((session_id, result)) = self.navigation_callback.take() {
            self.surface
                .as_mut()
                .expect("settled surface available")
                .session_navigation_finished(session_id, result);
        }
        // Returning exclusive ownership must trigger one foreground poll so newly
        // linked subscriptions/navigation are admitted without another keypress.
        self.invalidation.request();
        if self.close_after_drain {
            if let bcode_plugin_sdk::tui::PluginTuiAction::Close { outcome } = action {
                self.close_outcome = outcome.or_else(|| self.close_outcome.take());
            }
            bcode_plugin_sdk::tui::PluginTuiAction::Close {
                outcome: self.close_outcome.take(),
            }
        } else if self.pending_session_navigation.is_some() {
            // Settlement retains the surface without changing the borrowed chat route.
            bcode_plugin_sdk::tui::PluginTuiAction::None
        } else if matches!(
            action,
            bcode_plugin_sdk::tui::PluginTuiAction::None
                | bcode_plugin_sdk::tui::PluginTuiAction::Redraw
        ) {
            // Foreground reconciliation is part of settlement, not a later user
            // event. In particular, effects can introduce observation subscriptions
            // whose first snapshot must be admitted before the next frame.
            let next = self
                .surface
                .as_mut()
                .expect("settled surface available")
                .poll(host);
            self.effects_pending |= matches!(next, bcode_plugin_sdk::tui::PluginTuiAction::Redraw);
            if matches!(next, bcode_plugin_sdk::tui::PluginTuiAction::None) {
                bcode_plugin_sdk::tui::PluginTuiAction::Redraw
            } else {
                next
            }
        } else {
            action
        }
    }
}

/// The end of a resume: the session with its new ownership, or why there is none.
type AgentResume =
    std::pin::Pin<Box<dyn Future<Output = Result<crate::StartedAgent, String>> + Send>>;

/// Ordinary-root request to reopen a session through the managed reattach route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedOpenRequest {
    /// Canonical managed session.
    pub session_id: bcode_session_models::SessionId,
    /// Configured harness instance bound to the session.
    pub instance_id: String,
    /// Ownership generation observed by the binding lookup.
    pub generation: u64,
    /// Ephemeral composer retained when returning from execution selection.
    pub draft: Option<String>,
}

pub enum AuthPoolPickerRootOutcome {
    Continue,
    Cancel,
    Apply(super::auth_pool_picker::AccountAction),
}

pub enum SessionPickerRootOutcome {
    Unhandled,
    Handled,
    Canceled,
    Create,
    Select(bcode_session_models::SessionId),
    SearchHit(bcode_session_search::HydratedSessionSearchHit),
}

pub enum WorkingDirectoryDialogRootOutcome {
    Unhandled,
    Handled,
    Canceled,
    Apply(std::path::PathBuf),
}

pub enum WorktreeCreateDialogRootOutcome {
    Unhandled,
    Handled,
    Canceled,
    Create {
        name: String,
        target: super::wt_create_dialog::WorktreeCreateTarget,
        base: super::wt_create_dialog::WorktreeCreateBase,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InteractiveSurfacePlacement {
    Transcript,
    Pinned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InteractiveSurfaceGeometry {
    pub placement: InteractiveSurfacePlacement,
    pub logical_height: u16,
    pub visible_logical_offset: u16,
    pub destination: Rect,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InteractiveSurfaceOpenCompletion {
    Opened,
    Stale,
    /// It did not open; carries the status to show, if the user should hear of it.
    Failed(Option<String>),
}

/// The connection that carries all input for running invocations. The daemon takes input for an
/// invocation from one connection only, so what is typed must go with the sizes of its card.
#[derive(Clone, Default)]
struct InvocationInputConnection(
    std::sync::Arc<tokio::sync::Mutex<Option<bcode_client::ClientConnection>>>,
);

impl InvocationInputConnection {
    async fn send(
        &self,
        client: &bcode_client::BcodeClient,
        session_id: bcode_session_models::SessionId,
        input: bcode_tool::ToolInvocationInput,
    ) -> Result<(), bcode_client::ClientError> {
        let mut shared = self.0.lock().await;
        // Kept only once the daemon answered: a failed connection may be gone with its daemon.
        let mut connection = match shared.take() {
            Some(connection) => connection,
            None => client.connect("bcode-invocation-input").await?,
        };
        let sent = connection.send_invocation_input(session_id, input).await;
        if matches!(sent, Ok(()) | Err(bcode_client::ClientError::Server { .. })) {
            *shared = Some(connection);
        }
        drop(shared);
        sent
    }
}

pub struct ChatLoopState {
    render_launch: Option<super::plugin_surface_host::FreshSessionSettings>,
    palette: Option<BmuxCommandPalette>,
    pub(crate) composer_interaction: super::composer_interaction::ComposerInteraction,
    slash_palette: Option<slash_palette::SlashPalette>,
    pub(crate) preset_import: std::sync::Arc<super::preset_import::Pending>,
    slash_completion: slash_palette::SlashCompletionState,
    xray_inspectors: super::xray_inspectors::Inspectors,
    foreground_client: Option<BcodeClient>,
    passive_client: Option<BcodeClient>,
    managed_commands: Option<bcode_client::ManagedSessionCommandHandle>,
    managed_generation: Option<u64>,
    managed_host: Option<super::effects::ManagedHostAccess>,
    pub(super) managed_interactions: super::managed_controls::ManagedInteractionTracker,
    pub(super) managed_configure_in_flight: Option<String>,
    managed_open: Option<ManagedOpenRequest>,
    /// The agent that starts behind this conversation, until the root listens to it.
    pub(crate) agent_start: Option<crate::AgentStart>,
    /// The agent has its session; the conversation goes over to it unless the user leaves first.
    ///
    /// With the start that it is the end of, as [`Self::failed_resume`] is.
    pub(crate) started_agent: Option<(u64, crate::StartedAgent)>,
    /// A command that was typed is carried out; it may lead to another conversation or end Bcode.
    pub(crate) command_running: bool,
    /// The conversation ends by going over to this session.
    pub(crate) handed_over: Option<crate::StartedAgent>,
    /// Why the agent of this managed conversation could not be resumed.
    pub(crate) failed_resume: Option<(u64, String)>,
    /// The conversation ends because of [`Self::failed_resume`], to be entered without its agent.
    pub(crate) resume_ended: Option<String>,
    /// How often the agent of this managed conversation may still be resumed.
    pub(crate) resumes: super::runtime::ManagedReentryBudget,
    /// How resuming the agent ends, without a daemon.
    #[cfg(test)]
    pub(crate) resume_outcome_for_test: Option<Result<crate::StartedAgent, String>>,
    /// How the root has its runner stop and resume reading the terminal.
    pub(crate) input_gate: std::sync::Arc<super::root_program::InputGate>,
    /// What was typed and not handled yet, by whichever view.
    pub(crate) typed_ahead: super::between_views::TypedAhead,
    pub(crate) execution_picker: Option<crate::ExecutionPickerRequest>,
    viewport_input_task: Option<tokio::task::JoinHandle<()>>,
    invocation_input_connection: InvocationInputConnection,
    viewport_input_retry_at: Instant,
    /// Input typed into running invocations, sent in order.
    typed_input: Option<
        tokio::sync::mpsc::UnboundedSender<(
            bcode_session_models::SessionId,
            bcode_tool::ToolInvocationInput,
        )>,
    >,
    typed_input_task: Option<tokio::task::JoinHandle<()>>,
    daemon_connection: DaemonConnectionMonitor,
    pub(super) workspace_review: Option<super::workspace_review::Review>,
    pub(super) permission_dialog: Option<PermissionDialogState>,
    /// Stepping sessions into and out of permission bypass during this launch.
    pub(super) bypass: super::permission_bypass::BypassLaunchState,
    /// The dock a docked permission dialog is painted into this frame, when the theme docks
    /// dialogs and one is shown.
    pub(super) permission_dock: Option<Rect>,
    thinking_dialog: Option<super::thinking_dialog::ThinkingDialogState>,
    appearance_picker: Option<super::appearance_picker::AppearancePickerState>,
    /// Profile to persist once a combined appearance apply has saved its theme.
    pending_profile_persist: Option<super::appearance_picker::PendingProfilePersist>,
    streaming_configurator: Option<super::streaming_configurator::StreamingConfiguratorState>,
    timeline_dialog: Option<super::timeline_dialog::TimelineDialogState>,
    milestone_requests: super::timeline_dialog::MilestonePageRequests,
    jobs_dialog: Option<super::jobs_dialog::JobsDialogState>,
    plugin_surface: Option<RootPluginSurface>,
    parent_plugin_surfaces: Vec<RootPluginSurface>,
    /// The origin session of the root surface that closed last, until the chat returns to it.
    closed_surface_origin: Option<bcode_session_models::SessionId>,
    /// The open model switcher.
    pub(crate) model_switcher: Option<super::model_switcher_host::ChatModelSwitcher>,
    pub(crate) model_switcher_generation: u64,
    /// Models known without asking anybody, once they were read.
    pub(crate) known_models: Option<std::sync::Arc<super::model_switcher::KnownModels>>,
    /// Switcher work for the root runtime to run.
    pub(crate) model_switcher_work: Vec<super::model_switcher_host::Work>,
    auth_pool_picker: Option<super::auth_pool_picker::AuthPoolPickerApp>,
    skill_picker: Option<super::skill_picker::SkillPickerApp>,
    pub(crate) child_follow_up: Option<super::child_follow_up::Dialog>,
    working_directory_dialog: Option<super::working_directory_dialog::WorkingDirectoryDialog>,
    worktree_create_dialog: Option<super::wt_create_dialog::WorktreeCreateDialog>,
    pub(super) interactive_surface: Option<InteractiveSurfaceState>,
    interactive_surface_geometry: Option<InteractiveSurfaceGeometry>,
    pinned_interaction_viewport: Option<(String, u16)>,
    session_picker: Option<super::session_picker::SessionPickerApp>,
    session_picker_generation: u64,
    /// What to tell in a just imported session once it is open.
    import_notice: Option<(bcode_session_models::SessionId, String)>,
    session_picker_launch_directory: std::path::PathBuf,
    /// The session of which it is known that no external agent works in it now.
    without_external_agent: Option<bcode_session_models::SessionId>,
    /// The session whose external agent is starting, for whichever window.
    starting_external_agent: Option<bcode_session_models::SessionId>,
    /// The session for which a model was chosen here after its external agent was gone.
    model_chosen_for: Option<bcode_session_models::SessionId>,
    pub(super) interactive_surface_queue: InteractiveSurfaceQueue,
    /// The user asked for the next open question, so it gets the keys when it opens.
    focus_next_surface: bool,
    /// Bring the open surface into view once its rows are part of the transcript.
    reveal_surface: bool,
    artifact_stream: Option<ArtifactStreamCoordinator>,
    markdown_image_loader: Option<super::markdown_image::MarkdownImageLoader>,
    markdown_image_compositor: bmux_image::tui::TuiImageCompositor,
    markdown_image_capabilities: bmux_image::HostImageCapabilities,
    markdown_image_config: bmux_image::ImageConfig,
    telemetry: Option<super::telemetry::TuiTelemetry>,
    runtime_stats: super::runtime_adapter::RuntimeStatsRecorder,
    request_draft_handoff: RequestDraftHandoff,
    pub(super) declarative_streaming_policy: bcode_config::PresentationStreamingConfig,
    pub(super) streaming_presentation_override: Option<bcode_config::StreamingPresentationOverride>,
    frame_index: u64,
}

impl Drop for ChatLoopState {
    fn drop(&mut self) {
        if let Some(task) = self.viewport_input_task.take() {
            task.abort();
        }
        if let Some(task) = self.typed_input_task.take() {
            task.abort();
        }
    }
}

impl ChatLoopState {
    pub fn new(
        foreground_client: &BcodeClient,
        passive_client: &BcodeClient,
        metrics_enabled: bool,
    ) -> Self {
        Self::new_access(
            Some(foreground_client.clone()),
            Some(passive_client),
            None,
            metrics_enabled,
        )
    }

    pub fn new_managed(
        commands: bcode_client::ManagedSessionCommandHandle,
        generation: u64,
    ) -> Self {
        let host = super::effects::ManagedHostAccess::for_commands(commands.clone());
        let mut state = Self::new_access(None, None, Some(commands), false);
        state.managed_generation = Some(generation);
        state.managed_host = Some(host);
        state
    }

    pub(super) fn new_access(
        foreground_client: Option<BcodeClient>,
        passive_client: Option<&BcodeClient>,
        managed_commands: Option<bcode_client::ManagedSessionCommandHandle>,
        metrics_enabled: bool,
    ) -> Self {
        Self {
            xray_inspectors: super::xray_inspectors::Inspectors::default(),
            render_launch: None,
            palette: None,
            slash_palette: None,
            composer_interaction: super::composer_interaction::ComposerInteraction::default(),
            preset_import: std::sync::Arc::default(),
            slash_completion: slash_palette::SlashCompletionState::default(),
            managed_commands,
            managed_generation: None,
            managed_host: None,
            managed_interactions: super::managed_controls::ManagedInteractionTracker::default(),
            managed_configure_in_flight: None,
            managed_open: None,
            agent_start: None,
            started_agent: None,
            command_running: false,
            handed_over: None,
            failed_resume: None,
            resume_ended: None,
            resumes: super::runtime::ManagedReentryBudget::default(),
            #[cfg(test)]
            resume_outcome_for_test: None,
            input_gate: std::sync::Arc::default(),
            typed_ahead: super::between_views::TypedAhead::default(),
            execution_picker: None,
            foreground_client,
            passive_client: passive_client.cloned(),
            viewport_input_task: None,
            invocation_input_connection: InvocationInputConnection::default(),
            viewport_input_retry_at: Instant::now(),
            typed_input: None,
            typed_input_task: None,
            daemon_connection: DaemonConnectionMonitor::default(),
            workspace_review: None,
            permission_dialog: None,
            bypass: super::permission_bypass::BypassLaunchState::default(),
            permission_dock: None,
            thinking_dialog: None,
            appearance_picker: None,
            pending_profile_persist: None,
            streaming_configurator: None,
            timeline_dialog: None,
            milestone_requests: super::timeline_dialog::MilestonePageRequests::default(),
            jobs_dialog: None,
            plugin_surface: None,
            parent_plugin_surfaces: Vec::new(),
            closed_surface_origin: None,
            model_switcher: None,
            model_switcher_generation: 0,
            known_models: None,
            model_switcher_work: Vec::new(),
            auth_pool_picker: None,
            skill_picker: None,
            child_follow_up: None,
            working_directory_dialog: None,
            worktree_create_dialog: None,
            interactive_surface: None,
            interactive_surface_geometry: None,
            pinned_interaction_viewport: None,
            session_picker: None,
            session_picker_generation: 0,
            import_notice: None,
            session_picker_launch_directory: std::path::PathBuf::new(),
            without_external_agent: None,
            starting_external_agent: None,
            model_chosen_for: None,
            interactive_surface_queue: InteractiveSurfaceQueue::default(),
            focus_next_surface: false,
            reveal_surface: false,
            artifact_stream: passive_client.cloned().map(ArtifactStreamCoordinator::new),
            markdown_image_loader: super::markdown_image::MarkdownImageLoader::new().ok(),
            markdown_image_compositor: bmux_image::tui::TuiImageCompositor::new(),
            markdown_image_capabilities: bmux_image::host_caps::detect_from_env(),
            markdown_image_config: bmux_image::ImageConfig::default(),
            telemetry: passive_client
                .cloned()
                .map(|client| super::telemetry::TuiTelemetry::new(client, metrics_enabled)),
            runtime_stats: super::runtime_adapter::RuntimeStatsRecorder::default(),
            request_draft_handoff: RequestDraftHandoff::default(),
            declarative_streaming_policy: bcode_config::PresentationStreamingConfig::default(),
            streaming_presentation_override: None,
            frame_index: 0,
        }
    }

    pub fn set_render_launch(&mut self, launch: super::plugin_surface_host::FreshSessionSettings) {
        if let Some(surface) = self.plugin_surface.as_mut()
            && let Some(client) = self.foreground_client.clone()
        {
            let host = super::plugin_surface_host::root_host(
                surface.invalidation.clone(),
                client,
                launch.clone(),
                std::sync::Arc::clone(&surface.active_tasks),
            );
            if let Some(surface) = surface.surface.as_mut() {
                surface.prepare_keymap(&host);
            }
        }
        self.render_launch = Some(launch);
    }

    pub fn streaming_configurator_deadline(&self, now: Instant) -> Option<Instant> {
        self.streaming_configurator
            .as_ref()
            .and_then(|configurator| configurator.next_deadline(now))
    }

    pub fn advance_streaming_configurator(&mut self, now: Instant) -> bool {
        self.streaming_configurator
            .as_mut()
            .is_some_and(|configurator| configurator.advance(now))
    }

    pub fn open_streaming_configurator(&mut self, chat: &mut ActiveChat) {
        let effective = bcode_config::effective_streaming_presentation(
            &self.declarative_streaming_policy,
            self.streaming_presentation_override.as_ref(),
        );
        self.thinking_dialog = None;
        // Closing the picker must not leave its live preview applied.
        self.cancel_appearance_picker(chat);
        self.timeline_dialog = None;
        self.milestone_requests.cancel();
        self.jobs_dialog = None;
        self.model_switcher = None;
        self.auth_pool_picker = None;
        self.skill_picker = None;
        self.child_follow_up = None;
        self.working_directory_dialog = None;
        self.worktree_create_dialog = None;
        self.session_picker = None;
        let theme_name = chat.app.tui_config().theme.name.clone();
        let preview_inputs = chat
            .app
            .resolve_theme_selection_cached(&theme_name)
            .map_or_default(
                |theme| super::streaming_configurator::StreamingPreviewInputs {
                    structure: super::transcript_v2_host::render_config::app_structure_config(
                        &chat.app, &theme,
                    ),
                    theme: std::sync::Arc::new(theme),
                },
            );
        self.streaming_configurator = Some(
            super::streaming_configurator::StreamingConfiguratorState::new(
                Instant::now(),
                effective,
                self.declarative_streaming_policy,
            )
            .with_preview_inputs(preview_inputs),
        );
        chat.app.set_status("streaming configurator".to_owned());
    }

    pub fn handle_streaming_configurator_mouse(
        &mut self,
        chat: &mut ActiveChat,
        mouse: bmux_tui::event::MouseEvent,
        frame_area: Rect,
    ) -> bool {
        let Some(configurator) = self.streaming_configurator.as_mut() else {
            return false;
        };
        let _ = frame_area;
        match configurator.handle_committed_mouse(mouse, Instant::now()) {
            super::streaming_configurator::StreamingConfiguratorOutcome::Handled
            | super::streaming_configurator::StreamingConfiguratorOutcome::Ignored => true,
            super::streaming_configurator::StreamingConfiguratorOutcome::Apply(policy) => {
                self.streaming_configurator = None;
                Self::request_streaming_presentation_override(
                    chat,
                    policy,
                    &self.declarative_streaming_policy,
                );
                true
            }
            super::streaming_configurator::StreamingConfiguratorOutcome::Reset => {
                self.streaming_configurator = None;
                Self::request_clear_streaming_presentation_override(
                    chat,
                    &self.declarative_streaming_policy,
                );
                true
            }
            super::streaming_configurator::StreamingConfiguratorOutcome::Cancel => {
                self.streaming_configurator = None;
                chat.app
                    .set_status("streaming presentation changes canceled".to_owned());
                true
            }
        }
    }

    pub fn handle_streaming_configurator_key(
        &mut self,
        chat: &mut ActiveChat,
        stroke: KeyStroke,
        keymap: &BmuxKeyMap,
    ) -> bool {
        let Some(configurator) = self.streaming_configurator.as_mut() else {
            return false;
        };
        match configurator.handle_key_with_keymap(stroke, Instant::now(), keymap) {
            super::streaming_configurator::StreamingConfiguratorOutcome::Handled
            | super::streaming_configurator::StreamingConfiguratorOutcome::Ignored => true,
            super::streaming_configurator::StreamingConfiguratorOutcome::Apply(policy) => {
                self.streaming_configurator = None;
                Self::request_streaming_presentation_override(
                    chat,
                    policy,
                    &self.declarative_streaming_policy,
                );
                true
            }
            super::streaming_configurator::StreamingConfiguratorOutcome::Reset => {
                self.streaming_configurator = None;
                Self::request_clear_streaming_presentation_override(
                    chat,
                    &self.declarative_streaming_policy,
                );
                true
            }
            super::streaming_configurator::StreamingConfiguratorOutcome::Cancel => {
                self.streaming_configurator = None;
                chat.app
                    .set_status("streaming presentation changes canceled".to_owned());
                true
            }
        }
    }

    pub fn request_streaming_presentation_override(
        chat: &mut ActiveChat,
        policy: bcode_config::StreamingPresentationOverride,
        declarative_streaming_policy: &bcode_config::PresentationStreamingConfig,
    ) {
        let _ = chat.app.apply_streaming_presentation_policy(
            policy.apply(declarative_streaming_policy).policy(),
        );
        chat.replace_effect(TuiEffect::PersistStreamingPresentation { policy });
    }

    pub fn request_clear_streaming_presentation_override(
        chat: &mut ActiveChat,
        declarative_streaming_policy: &bcode_config::PresentationStreamingConfig,
    ) {
        let _ = chat
            .app
            .apply_streaming_presentation_policy(declarative_streaming_policy.policy());
        chat.replace_effect(TuiEffect::ClearStreamingPresentation);
    }

    /// The frame painted last is on the screen since `now`.
    pub fn mark_presentation_committed(&mut self, now: Instant) {
        self.request_draft_handoff.mark_painted();
        let foreground = self.foreground();
        let covered = foreground.is_some();
        if let Some(surface) = &mut self.interactive_surface {
            surface.presented(covered, now);
        }
        if let Some(dialog) = &mut self.permission_dialog {
            let covered = self.workspace_review.is_some()
                || foreground != Some(super::foreground::Foreground::Permission);
            dialog.presented(covered, now);
        }
    }

    /// The user pressed something at `now`, whatever it was meant for.
    pub fn note_answer_input(&mut self, now: Instant) {
        if let Some(dialog) = &mut self.permission_dialog {
            dialog.note_input(now);
        }
        if let Some(surface) = &mut self.interactive_surface {
            surface.note_input(now);
        }
    }

    /// Let answers to the visible surface in once it was on the screen long enough. Returns
    /// whether that changed where the keys go.
    pub fn elapse_interactive_surface_guard(&mut self, now: Instant) -> bool {
        self.interactive_surface
            .as_mut()
            .is_some_and(|surface| surface.elapse(now))
    }

    /// When [`Self::elapse_interactive_surface_guard`] is due next.
    pub fn interactive_surface_answerable_at(&self) -> Option<Instant> {
        self.interactive_surface.as_ref()?.answerable_at()
    }

    pub fn apply_session_stream_update(
        &mut self,
        chat: &mut ActiveChat,
        update: history_flow::SessionStreamUpdate,
    ) -> bool {
        if self.request_draft_handoff.blocks_session_stream() {
            self.request_draft_handoff.deferred.push_back(update);
            return false;
        }
        let paint_id = request_handoff_paint_id(&update).map(ToOwned::to_owned);
        let changed = absorb_session_stream_update(chat, self, update);
        self.request_draft_handoff
            .observe_applied(paint_id, changed);
        changed
    }

    pub fn apply_deferred_session_stream_updates(&mut self, chat: &mut ActiveChat) -> bool {
        if self.request_draft_handoff.blocks_session_stream() {
            return false;
        }
        let mut changed = false;
        while let Some(update) = self.request_draft_handoff.deferred.pop_front() {
            let paint_id = request_handoff_paint_id(&update).map(ToOwned::to_owned);
            let update_changed = absorb_session_stream_update(chat, self, update);
            self.request_draft_handoff
                .observe_applied(paint_id, update_changed);
            changed |= update_changed;
            if self.request_draft_handoff.blocks_session_stream() {
                break;
            }
        }
        changed
    }

    pub fn apply_artifact_completion(
        &mut self,
        chat: &ActiveChat,
        completion: ActiveArtifactFetchCompletion,
    ) -> bool {
        handle_artifact_completion(chat, self, completion)
    }

    pub fn take_artifact_completion_receiver(
        &mut self,
    ) -> tokio::sync::mpsc::Receiver<ActiveArtifactFetchCompletion> {
        self.artifact_stream.as_mut().map_or_else(
            || tokio::sync::mpsc::channel(1).1,
            ArtifactStreamCoordinator::take_completion_receiver,
        )
    }

    pub fn take_pending_effects(
        &self,
        chat: &mut ActiveChat,
        handle: &bmux_tui_runtime::RuntimeHandle<super::root_program::BcodeRuntimeMessage>,
    ) -> (
        Vec<bmux_tui_runtime::Command<super::root_program::BcodeRuntimeMessage>>,
        std::collections::BTreeMap<
            bcode_session_models::SessionId,
            std::collections::VecDeque<super::effects::ScheduledEffect>,
        >,
    ) {
        schedule_monitor_refresh(chat);
        // The catalog stream belongs to the modal, not to the chat session. Closing
        // via any route cancels the keyed effect and drops its client subscription.
        if !self.has_session_picker() {
            chat.pending_effects.cancel(TuiEffect::LoadSessionPicker(
                super::session_list_loader::SessionListRequest {
                    generation: self.session_picker_generation,
                    directory: std::path::PathBuf::new(),
                    pages: 0,
                },
            ));
        }
        if let Some(rules) = chat.app.take_pending_default_rules() {
            chat.queue_latest_effect(TuiEffect::PersistPresentationRules { rules });
        }
        let (effects, notes) = chat.pending_effects.drain_runtime();
        let commands = effects
            .into_iter()
            .map(|entry| {
                entry.effect.command_with_responsibility(
                    entry.schedule,
                    entry.responsibility,
                    self.foreground_client.as_ref(),
                    self.passive_client.as_ref(),
                    self.managed_effect_access(),
                    handle.clone(),
                )
            })
            .collect();
        (commands, notes)
    }

    pub fn ordered_effect_command(
        &self,
        entry: super::effects::ScheduledEffect,
        handle: &bmux_tui_runtime::RuntimeHandle<super::root_program::BcodeRuntimeMessage>,
    ) -> bmux_tui_runtime::Command<super::root_program::BcodeRuntimeMessage> {
        entry.effect.command_with_responsibility(
            entry.schedule,
            entry.responsibility,
            self.foreground_client.as_ref(),
            self.passive_client.as_ref(),
            self.managed_effect_access(),
            handle.clone(),
        )
    }

    pub fn observe_daemon(&mut self, chat: &mut ActiveChat, observation: &DaemonObservation) {
        if let Some(state) = self.daemon_connection.observe(observation) {
            chat.app.set_daemon_connection(state);
        }
    }

    pub fn record_runtime_stats(&mut self, stats: &bmux_tui_runtime::RuntimeStats) {
        if let Some(telemetry) = &mut self.telemetry {
            self.runtime_stats.record(telemetry, stats);
        }
    }

    pub(crate) fn child_picker_watch_generation(&self) -> Option<u64> {
        self.session_picker
            .as_ref()
            .map(|_| self.session_picker_generation)
    }

    #[cfg(test)]
    pub(crate) fn install_child_watch_picker_for_test(
        &mut self,
        picker: super::session_picker::SessionPickerApp,
    ) {
        self.session_picker = Some(picker);
    }

    #[must_use]
    pub(crate) fn child_picker_watch_windows(
        &self,
    ) -> Vec<bcode_session_models::SessionChildQuery> {
        self.session_picker.as_ref().map_or_else(
            Vec::new,
            super::session_picker::SessionPickerApp::child_watch_windows,
        )
    }

    pub(crate) fn child_watch_failed(&mut self, error: &str) {
        if let Some(picker) = self.session_picker.as_mut() {
            picker.set_status(format!("Children unavailable/degraded: {error}"));
        }
    }

    pub(crate) fn apply_child_watch_to_picker(
        &mut self,
        scope: &bcode_session_models::SessionActivityWatchScope,
        snapshot: &bcode_session_models::SessionActivityWatchSnapshot,
    ) {
        if let Some(picker) = self.session_picker.as_mut() {
            let loaded = picker.child_watch_windows();
            for (query, result) in scope.children.iter().zip(&snapshot.children) {
                if !loaded.contains(query) {
                    continue;
                }
                match result {
                    Ok(page) => picker.apply_watched_children(query, page.clone()),
                    Err(error) => picker
                        .set_status(format!("Children unavailable/degraded: {}", error.message)),
                }
            }
        }
    }

    pub fn foreground_client(&self) -> Option<BcodeClient> {
        self.foreground_client.clone()
    }

    fn managed_effect_access(&self) -> super::effects::ManagedEffectAccess {
        super::effects::ManagedEffectAccess {
            commands: self.managed_commands.clone(),
            generation: self.managed_generation,
            host: self.managed_host.clone(),
        }
    }

    /// Ownership generation of the attached managed conversation.
    #[must_use]
    pub const fn managed_generation(&self) -> Option<u64> {
        self.managed_generation
    }

    /// What resumes the agent of this managed conversation, unless nothing here can.
    pub(crate) fn agent_resume(&self) -> Option<AgentResume> {
        #[cfg(test)]
        if let Some(outcome) = self.resume_outcome_for_test.clone() {
            return Some(Box::pin(std::future::ready(outcome)));
        }
        let commands = self.managed_commands.clone()?;
        let generation = self.managed_generation?;
        Some(Box::pin(super::managed_flow::resume_agent(
            commands, generation,
        )))
    }

    #[cfg(test)]
    pub(crate) const fn set_managed_generation_for_test(&mut self, generation: u64) {
        self.managed_generation = Some(generation);
    }

    /// Commands of the attached external agent.
    pub(crate) const fn managed_commands(
        &self,
    ) -> Option<&bcode_client::ManagedSessionCommandHandle> {
        self.managed_commands.as_ref()
    }

    /// Request from an ordinary root to hand off a session to the managed reattach route.
    #[must_use]
    pub const fn managed_open_requested(&self) -> bool {
        self.managed_open.is_some()
    }

    /// Take the managed hand-off request after the root runtime stopped.
    pub const fn take_managed_open(&mut self) -> Option<ManagedOpenRequest> {
        self.managed_open.take()
    }

    pub fn flush_telemetry_if_due(&mut self, now: Instant) {
        if let Some(telemetry) = &mut self.telemetry {
            telemetry.flush_if_due(now);
        }
    }

    pub fn next_telemetry_flush_at(&self) -> Option<Instant> {
        self.telemetry
            .as_ref()
            .and_then(super::telemetry::TuiTelemetry::next_flush_at)
    }

    pub fn next_artifact_retry_at(&self) -> Option<Instant> {
        self.artifact_stream
            .as_ref()
            .and_then(ArtifactStreamCoordinator::next_retry_at)
    }

    pub fn start_due_artifact_fetches(&mut self, now: Instant) {
        if let Some(stream) = &mut self.artifact_stream {
            stream.start_due_fetches(now);
        }
    }

    /// Apply renderer-neutral completion configuration on startup or reload.
    pub fn set_slash_palette_settings(&mut self, settings: bcode_config::CompletionConfig) {
        self.slash_completion.settings = settings;
        if let Some(palette) = self.slash_palette.as_mut() {
            let query = palette.query().to_owned();
            palette.refilter(&query, settings);
        }
    }

    /// Invalidate discovery after configuration, plugin, skill or catalog changes.
    pub fn invalidate_slash_palette_discovery(&mut self) {
        self.slash_completion.invalidate();
    }

    #[cfg(test)]
    pub(crate) const fn slash_palette_for_test(&self) -> Option<&slash_palette::SlashPalette> {
        self.slash_palette.as_ref()
    }

    pub fn refresh_slash_palette(&mut self, chat: &mut ActiveChat) -> bool {
        update_slash_palette_async(chat, self)
    }

    /// Open the combined palette × profile picker focused on `axis`
    /// (`/theme` and `/profile` open it on their own axis).
    pub fn open_appearance_picker(
        &mut self,
        chat: &mut ActiveChat,
        axis: super::appearance_picker::AppearanceAxis,
    ) {
        let catalog = super::theme::catalog_view(&mut chat.app);
        let original = chat.app.tui_config().theme.profile.clone();
        self.appearance_picker = Some(super::appearance_picker::AppearancePickerState::new(
            catalog.entries,
            catalog.diagnostics,
            super::theme::profile_catalog(&mut chat.app),
            original,
            axis,
        ));
        if let Some(picker) = self.appearance_picker.as_mut() {
            show_palette_contrast(picker, &chat.app);
            picker.refresh_preview(&mut chat.app);
        }
        chat.app.set_status("appearance picker opened".to_owned());
    }

    /// Close the appearance picker, restoring the palette, profile and contrast it was
    /// opened with.
    pub fn cancel_appearance_picker(&mut self, chat: &mut ActiveChat) {
        if let Some(picker) = self.appearance_picker.take() {
            for (palette, original) in picker.contrast().originals() {
                chat.app.set_theme_contrast_override(palette, *original);
            }
            chat.app.restore_profile(picker.original_profile());
            chat.app.cancel_theme_preview();
        }
    }

    pub fn handle_appearance_picker_key(
        &mut self,
        chat: &mut ActiveChat,
        stroke: KeyStroke,
        keymap: &super::keymap::BmuxKeyMap,
    ) -> bool {
        let Some(picker) = self.appearance_picker.as_mut() else {
            return false;
        };
        let outcome = picker.handle_key_with_keymap(stroke, keymap);
        self.apply_appearance_picker_outcome(chat, outcome);
        true
    }

    pub fn handle_appearance_picker_mouse(
        &mut self,
        chat: &mut ActiveChat,
        mouse: bmux_tui::event::MouseEvent,
        frame_area: Rect,
    ) -> bool {
        use super::appearance_picker::AppearancePickerOutcome;
        use super::appearance_picker_render::AppearanceHit;
        let Some(picker) = self.appearance_picker.as_mut() else {
            return false;
        };
        let theme = super::render::TuiTheme::for_app(&chat.app);
        if let Some((row, raise)) =
            super::appearance_picker_render::appearance_picker_contrast_wheel(
                picker, mouse, frame_area, &theme,
            )
        {
            let outcome = picker.step_contrast(row, raise);
            self.apply_appearance_picker_outcome(chat, outcome);
            return true;
        }
        if let Some((axis, forward)) = super::appearance_picker_render::appearance_picker_wheel(
            picker, mouse, frame_area, &theme,
        ) {
            let outcome = picker.scroll(axis, forward);
            self.apply_appearance_picker_outcome(chat, outcome);
            return true;
        }
        let outcome = match super::appearance_picker_render::appearance_picker_hit(
            picker, mouse, frame_area, &theme,
        ) {
            Some(AppearanceHit::Row(axis, row)) => picker.select_row(axis, row),
            Some(AppearanceHit::Axis(axis)) => {
                if picker.set_axis_focus(axis) {
                    AppearancePickerOutcome::AxisChanged(axis)
                } else {
                    AppearancePickerOutcome::Ignored
                }
            }
            Some(AppearanceHit::Contrast(row)) => picker.focus_contrast(row),
            None => AppearancePickerOutcome::Ignored,
        };
        self.apply_appearance_picker_outcome(chat, outcome);
        true
    }

    /// Preview the picker's selected palette under the live profile overlay,
    /// resolving it at most once per profile.
    fn preview_appearance_palette(&mut self, chat: &mut ActiveChat) {
        let Some(picker) = self.appearance_picker.as_mut() else {
            return;
        };
        let Some(id) = picker.selected_palette().map(str::to_owned) else {
            return;
        };
        if !picker.palette_changed() {
            // The configured theme already resolves with the live profile.
            chat.app.cancel_theme_preview();
            return;
        }
        let cached = picker.palettes().resolved_preview(&id);
        let resolved = cached.or_else(|| {
            let definition = chat.app.resolve_theme_selection_cached(&id)?;
            let resolved = super::theme::resolved_definition_theme(
                Some(&definition),
                super::theme::resolved_accent(Some(&definition)),
            );
            picker
                .palettes_mut()
                .insert_resolved_preview(id.clone(), &resolved);
            Some(resolved)
        });
        if let Some(resolved) = resolved {
            chat.app.preview_resolved_theme(&id, &resolved);
        }
    }

    /// Present the contrast the picker edited for `palette` live, remembering the values it
    /// had before so cancelling restores them.
    fn preview_appearance_contrast(&mut self, chat: &mut ActiveChat, palette: &str) {
        let Some(picker) = self.appearance_picker.as_mut() else {
            return;
        };
        picker
            .contrast_mut()
            .remember_original(palette, chat.app.theme_contrast_override(palette));
        let values = picker.contrast().edited_values(palette);
        let shown = picker.contrast().shown();
        // Contrast changes the resolved colors, so cached previews no longer apply.
        picker.palettes_mut().clear_resolved_previews();
        chat.app.set_theme_contrast_override(palette, values);
        self.preview_appearance_palette(chat);
        chat.app.set_status(format!(
            "previewing {palette} at contrast {}×, minimum contrast {}",
            shown.factor, shown.minimum
        ));
    }

    fn apply_appearance_picker_outcome(
        &mut self,
        chat: &mut ActiveChat,
        outcome: super::appearance_picker::AppearancePickerOutcome,
    ) {
        use super::appearance_picker::AppearancePickerOutcome;
        let label = |id: Option<&str>| id.unwrap_or("theme default").to_owned();
        match outcome {
            AppearancePickerOutcome::PreviewPalette(id) => {
                if let Some(picker) = self.appearance_picker.as_mut() {
                    show_palette_contrast(picker, &chat.app);
                }
                self.preview_appearance_palette(chat);
                chat.app.set_status(format!("previewing palette {id}"));
            }
            AppearancePickerOutcome::ContrastFocused(row) => {
                chat.app.set_status(format!(
                    "adjusting {}: left/right change it, 0 resets it",
                    row.label().to_lowercase()
                ));
            }
            AppearancePickerOutcome::ContrastChanged(palette) => {
                self.preview_appearance_contrast(chat, &palette);
            }
            AppearancePickerOutcome::PreviewProfile(id) => {
                if chat.app.apply_profile(id.as_deref()) {
                    // Profiles change the resolved chrome, so cached palette
                    // previews no longer apply; re-preview the selection.
                    if let Some(picker) = self.appearance_picker.as_mut() {
                        picker.palettes_mut().clear_resolved_previews();
                    }
                    self.preview_appearance_palette(chat);
                    chat.app
                        .set_status(format!("previewing profile {}", label(id.as_deref())));
                }
            }
            AppearancePickerOutcome::AxisChanged(axis) => {
                chat.app
                    .set_status(format!("choosing {}", axis.label().to_lowercase()));
            }
            AppearancePickerOutcome::Apply { palette, profile } => {
                let Some(picker) = self.appearance_picker.take() else {
                    return;
                };
                let palette_changed = picker.palette_changed();
                let profile_changed = picker.profile_changed();
                // The theme default row is saved as a choice of its own, so a configured
                // profile does not come back.
                let saved_profile = Some(profile.clone().unwrap_or_else(|| NO_PROFILE.to_owned()));
                let contrast = picker.contrast().edits().clone();
                let contrast_changed = !contrast.is_empty();
                if contrast_changed {
                    chat.replace_effect(TuiEffect::PersistThemeContrast { values: contrast });
                }
                if profile_changed && !chat.app.apply_profile(profile.as_deref()) {
                    chat.app.restore_profile(picker.original_profile());
                    chat.app.cancel_theme_preview();
                    chat.app.set_status(format!(
                        "profile {} is unavailable",
                        label(profile.as_deref())
                    ));
                    return;
                }
                match (palette_changed, profile_changed) {
                    (true, _) => {
                        // Persist the theme first; the profile follows once
                        // the theme write finished (see the persisted result).
                        self.pending_profile_persist = profile_changed.then_some(
                            super::appearance_picker::PendingProfilePersist {
                                profile: saved_profile,
                            },
                        );
                        chat.replace_effect(TuiEffect::PersistThemeSelection {
                            name: palette.clone(),
                        });
                        chat.app.set_status(format!(
                            "saving palette {palette} and profile {} to user state…",
                            label(profile.as_deref())
                        ));
                    }
                    (false, true) => {
                        chat.app.cancel_theme_preview();
                        chat.replace_effect(TuiEffect::PersistProfileSelection {
                            name: saved_profile,
                        });
                        chat.app.set_status(format!(
                            "saving profile {} to user state…",
                            label(profile.as_deref())
                        ));
                    }
                    (false, false) => {
                        chat.app.cancel_theme_preview();
                        chat.app.set_status(if contrast_changed {
                            "saving contrast to user state…".to_owned()
                        } else {
                            "appearance unchanged".to_owned()
                        });
                    }
                }
            }
            AppearancePickerOutcome::Cancel => {
                self.cancel_appearance_picker(chat);
                chat.app
                    .set_status("appearance preview cancelled".to_owned());
            }
            AppearancePickerOutcome::Ignored => {}
        }
        if let Some(picker) = self.appearance_picker.as_mut() {
            picker.refresh_preview(&mut chat.app);
        }
    }

    pub const fn has_command_palette(&self) -> bool {
        self.palette.is_some()
    }

    #[cfg(test)]
    pub(crate) fn close_command_palette_for_test(&mut self) {
        self.palette = None;
    }

    pub fn open_command_palette(&mut self, chat: &mut ActiveChat) {
        self.palette = Some(BmuxCommandPalette::new());
        chat.replace_effect(TuiEffect::LoadCommandPalette);
        chat.app
            .set_status("command palette: type to filter, enter to run, esc close".to_owned());
    }

    pub fn handle_command_palette_key(
        &mut self,
        stroke: KeyStroke,
        keymap: &super::keymap::BmuxKeyMap,
    ) -> Option<CommandDispatchRequest> {
        let palette = self.palette.as_mut()?;
        match palette.handle_key_with_keymap(stroke, 12, keymap) {
            super::command_palette::CommandPaletteKeyOutcome::Ignored
            | super::command_palette::CommandPaletteKeyOutcome::QueryEdited
            | super::command_palette::CommandPaletteKeyOutcome::SelectionMoved => None,
            super::command_palette::CommandPaletteKeyOutcome::Canceled => {
                self.palette = None;
                None
            }
            super::command_palette::CommandPaletteKeyOutcome::Activated(index) => {
                let request = palette
                    .contribution_at(index)
                    .map(CommandDispatchRequest::from_contribution);
                self.palette = None;
                request
            }
        }
    }

    pub fn handle_command_palette_mouse(
        &mut self,
        mouse: bmux_tui::event::MouseEvent,
        frame_area: Rect,
    ) -> Option<CommandDispatchRequest> {
        let index = super::picker_mouse::command_palette_row_in_area(
            mouse,
            super::command_palette_render::palette_list_area(frame_area),
        )?;
        let palette = self.palette.as_mut()?;
        let request = palette
            .contribution_at(index)
            .map(CommandDispatchRequest::from_contribution);
        self.palette = None;
        request
    }

    pub const fn has_slash_palette(&self) -> bool {
        self.slash_palette.is_some()
    }

    pub fn handle_slash_palette_key(
        &mut self,
        chat: &mut ActiveChat,
        stroke: KeyStroke,
        keymap: &super::keymap::BmuxKeyMap,
    ) -> SlashPaletteRootOutcome {
        if keymap.action("slash_palette", stroke) == Some("tui.control.cancel") {
            self.slash_completion.dismiss(chat.app.composer().text());
            if self.slash_palette.take().is_some() {
                chat.app.set_status("slash completions hidden".to_owned());
                return SlashPaletteRootOutcome::Handled;
            }
        }
        let Some(palette) = self.slash_palette.as_mut() else {
            return SlashPaletteRootOutcome::Unhandled;
        };
        match keymap.action("slash_palette", stroke) {
            Some("tui.control.up") => {
                palette.move_previous();
                SlashPaletteRootOutcome::Handled
            }
            Some("tui.control.down") => {
                palette.move_next();
                SlashPaletteRootOutcome::Handled
            }
            Some("tui.control.focus_next") => {
                let command = palette.selected_command().map(str::to_owned);
                self.slash_completion.dismiss(chat.app.composer().text());
                self.slash_palette = None;
                if let Some(command) = command {
                    chat.app.reset_input_history_navigation();
                    chat.app.replace_composer_with(&command);
                }
                SlashPaletteRootOutcome::Handled
            }
            Some("tui.control.submit") => {
                if palette.selected_matches(chat.app.composer().text()) {
                    self.slash_completion.dismiss(chat.app.composer().text());
                    self.slash_palette = None;
                    chat.app.stage_submission();
                    SlashPaletteRootOutcome::Submit
                } else {
                    let command = palette.selected_command().map(str::to_owned);
                    self.slash_completion.dismiss(chat.app.composer().text());
                    self.slash_palette = None;
                    if let Some(command) = command {
                        chat.app.reset_input_history_navigation();
                        chat.app.replace_composer_with(&command);
                    }
                    SlashPaletteRootOutcome::Handled
                }
            }
            Some("tui.control.cancel") => {
                self.slash_completion.dismiss(chat.app.composer().text());
                self.slash_palette = None;
                chat.app.set_status("slash completions hidden".to_owned());
                SlashPaletteRootOutcome::Handled
            }
            _ => SlashPaletteRootOutcome::Unhandled,
        }
    }

    pub fn handle_slash_palette_mouse(
        &mut self,
        chat: &mut ActiveChat,
        mouse: bmux_tui::event::MouseEvent,
        frame_area: Rect,
    ) -> bool {
        let Some(palette) = self.slash_palette.as_mut() else {
            return false;
        };
        let Some(row) = super::slash_palette_render::slash_palette_row_from_mouse(
            frame_area,
            chat.app.composer_content_area(),
            mouse.position.x,
            mouse.position.y,
            palette.item_count(),
            chat.app.presented_theme().unit_chrome.menus,
        ) else {
            self.slash_completion.dismiss(chat.app.composer().text());
            self.slash_palette = None;
            return true;
        };
        let Some(list_area) = slash_palette_render::slash_palette_list_area(
            frame_area,
            chat.app.composer_content_area(),
            palette.item_count(),
            chat.app.presented_theme().unit_chrome.menus,
        ) else {
            return false;
        };
        if let Some(command) = palette
            .select_visible_row(row, usize::from(list_area.height))
            .map(str::to_owned)
        {
            chat.app.reset_input_history_navigation();
            chat.app.replace_composer_with(&command);
        }
        self.slash_completion.dismiss(chat.app.composer().text());
        self.slash_palette = None;
        true
    }

    pub const fn has_worktree_create_dialog(&self) -> bool {
        self.worktree_create_dialog.is_some()
    }

    pub const fn has_root_plugin_surface(&self) -> bool {
        self.plugin_surface.is_some()
    }

    #[cfg(test)]
    pub fn queue_root_plugin_surface(
        &mut self,
        plugin_id: impl Into<String>,
        surface: bcode_plugin_sdk::tui::BoxedPluginTuiSurface,
    ) {
        self.queue_root_plugin_surface_over_session(plugin_id, surface, None);
    }

    /// Queue a root surface opened while the chat showed `origin_session`, which the chat
    /// returns to when the surface closes.
    pub fn queue_root_plugin_surface_over_session(
        &mut self,
        plugin_id: impl Into<String>,
        surface: bcode_plugin_sdk::tui::BoxedPluginTuiSurface,
        origin_session: Option<bcode_session_models::SessionId>,
    ) {
        if let Some(active) = self.plugin_surface.take() {
            self.parent_plugin_surfaces.push(active);
        }
        let invalidation = bmux_tui_runtime::InvalidationSignal::new();
        let active_tasks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        invalidation.request();
        self.plugin_surface = Some(RootPluginSurface {
            plugin_id: plugin_id.into(),
            surface: Some(surface),
            drain: None,
            drain_task: None,
            navigation_callback: None,
            effect_integrity: PluginEffectIntegrity::Verifiable,
            close_after_drain: false,
            close_outcome: None,
            effects_pending: true,
            session_navigation_attached: false,
            deferred_input: std::collections::VecDeque::new(),
            invalidation,
            active_tasks,
            pending_session_navigation: None,
            origin_session,
        });
    }

    pub fn suspend_root_plugin_surface_for_session(
        &mut self,
        session_id: bcode_session_models::SessionId,
    ) -> bool {
        let Some(surface) = self.plugin_surface.as_mut() else {
            return false;
        };
        surface.pending_session_navigation = Some(session_id);
        surface.session_navigation_attached = false;
        // Input belongs to the surface visit that accepted it, never a later visit.
        surface.deferred_input.clear();
        true
    }

    pub fn mark_root_plugin_session_attached(
        &mut self,
        session_id: bcode_session_models::SessionId,
    ) -> bool {
        let Some(surface) = self.plugin_surface.as_mut() else {
            return false;
        };
        if surface.pending_session_navigation != Some(session_id) {
            return false;
        }
        surface.session_navigation_attached = true;
        true
    }

    pub fn root_plugin_session_is_attached(&self) -> bool {
        self.plugin_surface
            .as_ref()
            .is_some_and(|surface| surface.session_navigation_attached)
    }

    pub fn complete_root_plugin_session_navigation(
        &mut self,
        session_id: bcode_session_models::SessionId,
        result: Result<(), String>,
    ) -> bool {
        let Some(surface) = self.plugin_surface.as_mut() else {
            return false;
        };
        if surface.pending_session_navigation != Some(session_id) {
            return false;
        }
        surface.pending_session_navigation = None;
        surface.session_navigation_attached = false;
        if let Some(active) = surface.surface.as_mut() {
            active.session_navigation_finished(session_id, result);
        } else {
            surface.navigation_callback = Some((session_id, result));
        }
        surface.invalidation.request();
        true
    }

    pub fn root_plugin_surface_is_suspended(&self) -> bool {
        self.plugin_surface
            .as_ref()
            .is_some_and(|surface| surface.pending_session_navigation.is_some())
    }

    pub const fn root_plugin_surface_pending_session_navigation(
        &self,
    ) -> Option<bcode_session_models::SessionId> {
        match self.plugin_surface.as_ref() {
            Some(surface) => surface.pending_session_navigation,
            None => None,
        }
    }

    #[cfg(test)]
    pub fn active_root_plugin_surface_id(&self) -> Option<&str> {
        self.plugin_surface
            .as_ref()
            .and_then(|surface| surface.surface.as_ref().map(|surface| surface.id()))
    }

    /// Materialize only the active, unsuspended standalone owner's opt-in field.
    pub fn root_focused_text_field(
        &self,
    ) -> Option<bcode_plugin_sdk::tui::FocusedTextFieldSnapshot> {
        if self.root_plugin_surface_is_suspended() {
            return None;
        }
        self.plugin_surface
            .as_ref()?
            .surface
            .as_ref()?
            .focused_text_field()
            .filter(|field| {
                field.eligible && !field.content_rect.is_empty() && !field.anchor.is_empty()
            })
    }

    /// Move only the exact surface response capability; absent ordinary surfaces remain ordinary.
    pub fn take_root_completion(
        &mut self,
    ) -> Result<
        Option<super::plugin_tui::dynamic::FrontendEffectResponsibility>,
        bcode_plugin_sdk::tui::portable::settlement::CompletionResponsibilityError,
    > {
        let Some(active) = self
            .plugin_surface
            .as_mut()
            .and_then(|surface| surface.surface.as_mut())
        else {
            return Ok(None);
        };
        active.take_completion_responsibility().map(|token| {
            token.map(super::plugin_tui::dynamic::FrontendEffectResponsibility::from_opaque)
        })
    }

    /// Move only the actual focused edit's completion, never an ordinary queued action.
    pub fn take_root_edit_completion(
        &mut self,
    ) -> Result<
        Option<super::plugin_tui::dynamic::FrontendEffectResponsibility>,
        bcode_plugin_sdk::tui::portable::settlement::CompletionResponsibilityError,
    > {
        let Some(active) = self
            .plugin_surface
            .as_mut()
            .and_then(|surface| surface.surface.as_mut())
        else {
            return Ok(None);
        };
        active
            .take_focused_edit_completion_responsibility()
            .map(|token| {
                token.map(super::plugin_tui::dynamic::FrontendEffectResponsibility::from_opaque)
            })
    }

    /// Transfer interactive ownership through its actual boxed surface, never reconstruct IDs.
    pub fn take_interactive_completion(
        &mut self,
    ) -> Result<
        Option<super::plugin_tui::dynamic::FrontendEffectResponsibility>,
        bcode_plugin_sdk::tui::portable::settlement::CompletionResponsibilityError,
    > {
        let Some(surface) = self.interactive_surface.as_mut() else {
            return Ok(None);
        };
        surface
            .take_focused_edit_completion_responsibility()
            .map(|token| {
                token.map(super::plugin_tui::dynamic::FrontendEffectResponsibility::from_opaque)
            })
    }

    /// Apply a fenced edit through the standalone plugin's semantic owner.
    pub fn apply_root_focused_text_field_edit(
        &mut self,
        edit: &bcode_plugin_sdk::tui::FocusedTextFieldEdit,
        client: &BcodeClient,
        launch: super::plugin_surface_host::FreshSessionSettings,
    ) -> Option<bcode_plugin_sdk::tui::PluginTuiFocusedTextFieldEditResult> {
        if self.root_plugin_surface_is_suspended() {
            return None;
        }
        let surface = self.plugin_surface.as_mut()?;
        let active = surface.surface.as_mut()?;
        let host = super::plugin_surface_host::root_host(
            surface.invalidation.clone(),
            client.clone(),
            launch,
            std::sync::Arc::clone(&surface.active_tasks),
        );
        let result = active.apply_focused_text_field_edit_result(edit, &host);
        surface.effects_pending = true;
        surface.invalidation.request();
        Some(result)
    }

    /// Take an asynchronous root-editor result from the same live semantic owner.
    pub fn take_root_focused_text_field_edit_result(
        &mut self,
    ) -> Option<bcode_plugin_sdk::tui::PluginTuiFocusedTextFieldEditResult> {
        let surface = self.plugin_surface.as_mut()?;
        let result = surface
            .surface
            .as_mut()?
            .take_focused_text_field_edit_result()?;
        // Preserve terminal effects in the ordinary root effect reconciliation queue.
        surface.effects_pending = true;
        surface.invalidation.request();
        Some(result)
    }

    /// Take an asynchronous interactive-editor result from the current owner.
    pub fn take_interactive_focused_text_field_edit_result(
        &mut self,
    ) -> Option<(
        bcode_plugin_sdk::tui::FocusedTextFieldEditResult,
        super::interactive_surface::InteractiveSurfaceEventOutcome,
    )> {
        self.interactive_surface
            .as_mut()?
            .take_focused_text_field_edit_result()
    }

    pub fn handle_root_plugin_surface_event(
        &mut self,
        event: &Event,
        client: &BcodeClient,
        launch: super::plugin_surface_host::FreshSessionSettings,
    ) -> Option<bcode_plugin_sdk::tui::PluginTuiEventResult> {
        let surface = self.plugin_surface.as_mut()?;
        if surface.pending_session_navigation.is_some() {
            return Some(bcode_plugin_sdk::tui::PluginTuiEventResult {
                outcome: bmux_tui::event::EventOutcome::Handled,
                action: bcode_plugin_sdk::tui::PluginTuiAction::None,
            });
        }
        let host = super::plugin_surface_host::root_host(
            surface.invalidation.clone(),
            client.clone(),
            launch,
            std::sync::Arc::clone(&surface.active_tasks),
        );
        if surface.surface.is_none()
            || !surface.deferred_input.is_empty()
            || surface.close_after_drain
        {
            if surface.surface.is_none()
                && let Event::Key(key) = event
                && (key.key == bmux_keyboard::KeyCode::Escape
                    || (key.key == bmux_keyboard::KeyCode::Char('c') && key.modifiers.ctrl))
            {
                // While an operation holds the surface, Esc / Ctrl-C ask to close it once the
                // operation settles; queued input belongs to the closing surface and is dropped.
                surface.close_after_drain = true;
                surface.deferred_input.clear();
                surface.invalidation.request();
            } else if !surface.close_after_drain {
                // Mouse press/drag/release and resize are ordered input too.
                // Keep later input behind the queued tail even once ownership returns.
                surface.defer_input(event.clone());
                if surface.surface.is_some() {
                    surface.invalidation.request();
                }
            }
            // Completion of the in-flight drain (or queued-tail replay) wakes
            // the runtime. Admission itself does not change the visible scene.
            return Some(bcode_plugin_sdk::tui::PluginTuiEventResult::consumed());
        }
        let active = surface
            .surface
            .as_mut()
            .expect("exclusive surface available");
        let result =
            super::plugin_surface_host::compose_surface_input(active.as_mut(), event, &host);
        if result.outcome != bmux_tui::event::EventOutcome::Ignored
            || !matches!(result.action, bcode_plugin_sdk::tui::PluginTuiAction::None)
        {
            // Accepted input may have queued effects, independently of redraw.
            // Ignored input must not manufacture a drain and its completion frame.
            surface.effects_pending = true;
            surface.invalidation.request();
        }
        Some(result)
    }

    pub fn root_plugin_surface_invalidation(&self) -> Option<bmux_tui_runtime::InvalidationSignal> {
        self.plugin_surface
            .as_ref()
            .map(|surface| surface.invalidation.clone())
    }

    /// Let the root surface look for an answer of its frontend, if it has one beside this program.
    pub fn wake_root_plugin_surface(&self) {
        if let Some(surface) = &self.plugin_surface {
            surface.invalidation.request();
        }
    }

    pub fn poll_root_plugin_surface(
        &mut self,
        client: &BcodeClient,
        launch: super::plugin_surface_host::FreshSessionSettings,
    ) -> Option<bcode_plugin_sdk::tui::PluginTuiAction> {
        let surface = self.plugin_surface.as_mut()?;
        if surface.effect_integrity == PluginEffectIntegrity::UnknownEffects {
            return Some(bcode_plugin_sdk::tui::PluginTuiAction::None);
        }
        if let Err(action) = surface.observe_finished_drain_task() {
            return Some(action);
        }
        if surface.drain_task.is_some() && surface.drain.is_none() {
            surface.invalidation.request();
        }
        if surface.close_after_drain && surface.drain.is_none() && surface.drain_task.is_none() {
            return Some(bcode_plugin_sdk::tui::PluginTuiAction::Close {
                outcome: surface.close_outcome.take(),
            });
        }
        let host = super::plugin_surface_host::root_host(
            surface.invalidation.clone(),
            client.clone(),
            launch,
            std::sync::Arc::clone(&surface.active_tasks),
        );
        let invalidated = surface.invalidation.take();
        let action = if let Some(receiver) = surface.drain.as_mut() {
            match receiver.try_recv() {
                Ok((active, action)) => surface.accept_drain_completion(active, action, &host),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                    bcode_plugin_sdk::tui::PluginTuiAction::None
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                    surface.drain = None;
                    surface.effect_integrity = PluginEffectIntegrity::UnknownEffects;
                    bcode_plugin_sdk::tui::PluginTuiAction::None
                }
            }
        } else if surface.pending_session_navigation.is_some() {
            bcode_plugin_sdk::tui::PluginTuiAction::None
        } else if surface.surface.is_some() {
            let action = if surface.deferred_input.is_empty() {
                surface
                    .surface
                    .as_mut()
                    .expect("exclusive surface available")
                    .poll(&host)
            } else {
                surface.replay_deferred_input(&host)
            };
            surface.effects_pending |=
                matches!(action, bcode_plugin_sdk::tui::PluginTuiAction::Redraw);
            let settle = surface.effects_pending
                && surface.drain_task.is_none()
                && matches!(
                    action,
                    bcode_plugin_sdk::tui::PluginTuiAction::None
                        | bcode_plugin_sdk::tui::PluginTuiAction::Redraw
                );
            if settle {
                surface.effects_pending = false;
                // Lend the surface to a drain only when it has queued effect work: a surface
                // without any keeps handling input and painting in place.
                if surface
                    .surface
                    .as_ref()
                    .is_some_and(|active| active.has_pending_effects())
                {
                    let mut active = surface.surface.take().expect("exclusive surface available");
                    let (sender, receiver) = tokio::sync::oneshot::channel();
                    let invalidation = surface.invalidation.clone();
                    surface.drain_task = Some(tokio::spawn(async move {
                        let action = active.drain_effects(&host).await;
                        let _ = sender.send((active, action));
                        invalidation.request();
                    }));
                    surface.drain = Some(receiver);
                }
            }
            action
        } else {
            bcode_plugin_sdk::tui::PluginTuiAction::None
        };
        if invalidated && matches!(action, bcode_plugin_sdk::tui::PluginTuiAction::None) {
            Some(bcode_plugin_sdk::tui::PluginTuiAction::Redraw)
        } else {
            Some(action)
        }
    }

    /// Verify that no retained surface has an unresolved operation failure.
    ///
    /// # Errors
    /// Returns a normalized error for failed tasks or missing completion results.
    pub fn verify_plugin_operations(&self) -> Result<(), TuiError> {
        if self
            .plugin_surface
            .iter()
            .chain(self.parent_plugin_surfaces.iter())
            .any(|surface| surface.effect_integrity == PluginEffectIntegrity::UnknownEffects)
        {
            return Err(std::io::Error::other("plugin operation ended without a verified result; effects may have occurred; inspect state before retrying").into());
        }
        Ok(())
    }

    /// Observe all already-dispatched plugin operations before runtime resources are released.
    /// This never replays input or starts a new effect, including after fatal terminal I/O.
    ///
    /// # Errors
    /// Returns an error if a dispatched task fails or ends without a verified completion.
    pub async fn settle_root_plugin_effects(
        &mut self,
    ) -> Result<Vec<PluginSurfaceOutcome>, TuiError> {
        let mut actions = Vec::new();
        let mut failed = false;
        for surface in self
            .plugin_surface
            .iter_mut()
            .chain(self.parent_plugin_surfaces.iter_mut())
        {
            failed |= surface.effect_integrity == PluginEffectIntegrity::UnknownEffects;
            surface.deferred_input.clear();
            if let Some(task) = surface.drain_task.as_mut() {
                failed |= task.await.is_err();
            }
            surface.drain_task = None;
            if let Some(receiver) = surface.drain.as_mut() {
                match receiver.await {
                    Ok((mut active, action)) => {
                        if let Some((session_id, result)) = surface.navigation_callback.take() {
                            active.session_navigation_finished(session_id, result);
                        }
                        surface.surface = Some(active);
                        actions.push((surface.plugin_id.clone(), action));
                    }
                    Err(_) => failed = true,
                }
                surface.drain = None;
            }
        }
        if failed {
            return Err(std::io::Error::other(
                "plugin operation ended without a verified result; effects may have occurred",
            )
            .into());
        }
        Ok(actions)
    }

    pub fn close_root_plugin_surface_with_outcome(
        &mut self,
        outcome: Option<serde_json::Value>,
    ) -> Option<(String, Option<serde_json::Value>)> {
        if let Some(surface) = self.plugin_surface.as_mut()
            && (surface.effect_integrity == PluginEffectIntegrity::UnknownEffects
                || surface.drain.is_some()
                || surface.drain_task.is_some())
        {
            surface.close_after_drain = true;
            surface.close_outcome = outcome;
            surface.invalidation.request();
            return None;
        }
        let surface = self.plugin_surface.take()?;
        self.closed_surface_origin = surface.origin_session;
        self.restore_suspended_root_plugin_surface();
        Some((surface.plugin_id, outcome))
    }

    pub fn close_root_plugin_surface(&mut self) {
        if let Some(surface) = self.plugin_surface.as_mut()
            && (surface.effect_integrity == PluginEffectIntegrity::UnknownEffects
                || surface.drain.is_some()
                || surface.drain_task.is_some())
        {
            surface.close_after_drain = true;
            surface.invalidation.request();
            return;
        }
        if let Some(surface) = self.plugin_surface.take() {
            self.closed_surface_origin = surface.origin_session;
        }
        self.restore_suspended_root_plugin_surface();
    }

    /// The session the chat showed when the root surface that closed last opened, taken once.
    pub const fn take_closed_surface_origin(&mut self) -> Option<bcode_session_models::SessionId> {
        self.closed_surface_origin.take()
    }

    fn restore_suspended_root_plugin_surface(&mut self) {
        self.plugin_surface = self.parent_plugin_surfaces.pop();
        if let Some(surface) = self.plugin_surface.as_ref() {
            surface.invalidation.request();
        }
    }

    pub const fn has_model_picker(&self) -> bool {
        self.model_switcher.is_some()
    }

    pub const fn has_auth_pool_picker(&self) -> bool {
        self.auth_pool_picker.is_some()
    }

    pub fn handle_auth_pool_picker_event(
        &mut self,
        event: &Event,
        keymap: &BmuxKeyMap,
    ) -> AuthPoolPickerRootOutcome {
        let Some(picker) = self.auth_pool_picker.as_mut() else {
            return AuthPoolPickerRootOutcome::Continue;
        };
        let action = match picker.handle_event(event, keymap) {
            super::auth_pool_picker::PickerOutcome::Continue => AuthPoolPickerRootOutcome::Continue,
            super::auth_pool_picker::PickerOutcome::Cancel => AuthPoolPickerRootOutcome::Cancel,
            super::auth_pool_picker::PickerOutcome::Apply(action) => {
                picker.submitting = true;
                AuthPoolPickerRootOutcome::Apply(action)
            }
        };
        if matches!(action, AuthPoolPickerRootOutcome::Cancel) {
            self.auth_pool_picker = None;
        }
        action
    }

    pub const fn has_skill_picker(&self) -> bool {
        self.skill_picker.is_some()
    }

    pub fn handle_skill_picker_event(
        &mut self,
        keymap: &super::keymap::BmuxKeyMap,
        event: &Event,
    ) -> Option<super::skill_picker::SkillPickerAction> {
        let picker = self.skill_picker.as_mut()?;
        let action = match event {
            Event::Paste(text) => {
                match picker.mode() {
                    super::skill_picker::SkillPickerMode::Filter => {
                        let _ = super::text_input_flow::handle_paste(picker.filter_mut(), text);
                        picker.refresh_filter();
                    }
                    super::skill_picker::SkillPickerMode::Argument => {
                        let _ = super::text_input_flow::handle_paste(picker.argument_mut(), text);
                    }
                }
                super::skill_picker::SkillPickerAction::Continue
            }
            Event::Key(stroke) => {
                super::skill_flow::handle_skill_picker_key(picker, keymap, *stroke)
            }
            Event::Mouse(mouse) => {
                if let Some(row) = super::picker_mouse::picker_row_from_mouse(*mouse)
                    && picker.select_visible(row)
                {
                    picker.start_argument();
                }
                super::skill_picker::SkillPickerAction::Continue
            }
            Event::Focus(_) | Event::Resize(_) | Event::Tick | Event::User(_) => {
                super::skill_picker::SkillPickerAction::Continue
            }
        };
        if !matches!(action, super::skill_picker::SkillPickerAction::Continue) {
            self.skill_picker = None;
        }
        Some(action)
    }

    #[cfg(test)]
    pub fn open_skill_picker_for_test(&mut self) {
        self.skill_picker = Some(super::skill_picker::SkillPickerApp::new(Vec::new()));
    }

    pub const fn has_working_directory_dialog(&self) -> bool {
        self.working_directory_dialog.is_some()
    }

    pub fn open_working_directory_dialog(&mut self, chat: &mut ActiveChat) {
        let Some(working_directory) = chat.app.working_directory() else {
            chat.app
                .set_status("no active session working directory".to_owned());
            return;
        };
        self.working_directory_dialog =
            Some(super::working_directory_dialog::WorkingDirectoryDialog::new(working_directory));
        chat.app.set_status("change working directory".to_owned());
    }

    pub fn handle_working_directory_dialog_event(
        &mut self,
        keymap: &super::keymap::BmuxKeyMap,
        event: &Event,
    ) -> WorkingDirectoryDialogRootOutcome {
        let Some(dialog) = self.working_directory_dialog.as_mut() else {
            return WorkingDirectoryDialogRootOutcome::Unhandled;
        };
        match dialog.handle_event(event, keymap) {
            super::working_directory_dialog::WorkingDirectoryDialogOutcome::Handled => {
                WorkingDirectoryDialogRootOutcome::Handled
            }
            super::working_directory_dialog::WorkingDirectoryDialogOutcome::Canceled => {
                self.working_directory_dialog = None;
                WorkingDirectoryDialogRootOutcome::Canceled
            }
            super::working_directory_dialog::WorkingDirectoryDialogOutcome::Apply(path) => {
                WorkingDirectoryDialogRootOutcome::Apply(path)
            }
        }
    }

    pub fn apply_working_directory_dialog_result(
        &mut self,
        result: &Result<bcode_session_models::SessionSummary, ClientError>,
    ) {
        match result {
            Ok(_) => self.working_directory_dialog = None,
            Err(error) => {
                if let Some(dialog) = &mut self.working_directory_dialog {
                    dialog.set_submission_error(format!("Unable to change directory: {error}"));
                }
            }
        }
    }

    pub fn open_worktree_create_dialog(&mut self, chat: &mut ActiveChat) {
        let current_session_id = chat.app.session_id();
        let default_name = current_session_id.map_or_else(
            || "new-session".to_owned(),
            |session_id| {
                chat.app
                    .session_title()
                    .map_or_else(|| format!("session-{session_id}"), ToString::to_string)
            },
        );
        self.worktree_create_dialog = Some(super::wt_create_dialog::WorktreeCreateDialog::new(
            &default_name,
            current_session_id.is_some(),
        ));
        chat.app.set_status("create worktree".to_owned());
    }

    pub fn handle_worktree_create_dialog_event(
        &mut self,
        keymap: &super::keymap::BmuxKeyMap,
        event: &Event,
    ) -> WorktreeCreateDialogRootOutcome {
        let Some(dialog) = self.worktree_create_dialog.as_mut() else {
            return WorktreeCreateDialogRootOutcome::Unhandled;
        };
        match dialog.handle_event(event, keymap) {
            super::wt_create_dialog::WorktreeCreateDialogOutcome::Handled => {
                WorktreeCreateDialogRootOutcome::Handled
            }
            super::wt_create_dialog::WorktreeCreateDialogOutcome::Canceled => {
                self.worktree_create_dialog = None;
                WorktreeCreateDialogRootOutcome::Canceled
            }
            super::wt_create_dialog::WorktreeCreateDialogOutcome::Create(submission) => {
                self.worktree_create_dialog = None;
                WorktreeCreateDialogRootOutcome::Create {
                    name: submission.name,
                    target: submission.target,
                    base: submission.base,
                }
            }
        }
    }

    /// Open the background jobs view of the viewed session.
    pub fn open_jobs_dialog(&mut self, chat: &mut ActiveChat, now: Instant) {
        let Some(session_id) = chat.viewing_session_id() else {
            chat.app.set_status("No active session".to_owned());
            return;
        };
        self.jobs_dialog = Some(super::jobs_dialog::JobsDialogState::new(session_id, now));
        chat.app.set_status("background jobs".to_owned());
    }

    /// When the jobs view reads next; `None` without one, or while a read is under way.
    pub fn next_jobs_poll_at(&self) -> Option<Instant> {
        self.jobs_dialog
            .as_ref()
            .and_then(super::jobs_dialog::JobsDialogState::next_poll_at)
    }

    /// Start a due read of the jobs view, or close it when another session is viewed.
    pub fn poll_jobs(
        &mut self,
        chat: &mut ActiveChat,
        now: Instant,
    ) -> super::invalidation::UiInvalidation {
        use super::invalidation::UiInvalidation;
        let Some(dialog) = self.jobs_dialog.as_mut() else {
            return UiInvalidation::None;
        };
        if chat.viewing_session_id() != Some(dialog.session_id()) {
            self.jobs_dialog = None;
            return UiInvalidation::Structural;
        }
        if dialog.next_poll_at().is_some_and(|due| due <= now) {
            let request = dialog.begin_request();
            chat.replace_effect(TuiEffect::LoadBackgroundJobs { request });
        }
        UiInvalidation::None
    }

    /// Handle one key of the jobs view. Returns whether the view changed.
    pub fn handle_jobs_dialog_key(
        &mut self,
        chat: &mut ActiveChat,
        stroke: KeyStroke,
        keymap: &super::keymap::BmuxKeyMap,
        now: Instant,
    ) -> bool {
        let Some(dialog) = self.jobs_dialog.as_mut() else {
            return false;
        };
        let outcome = dialog.handle_key(stroke, keymap, now);
        self.apply_jobs_outcome(chat, outcome)
    }

    /// Handle one mouse event of the jobs view, with the region it hit in the committed frame.
    /// Returns whether the view changed.
    pub fn handle_jobs_dialog_mouse(
        &mut self,
        chat: &mut ActiveChat,
        hit_id: Option<&str>,
        mouse: bmux_tui::event::MouseEvent,
        now: Instant,
    ) -> bool {
        let Some(dialog) = self.jobs_dialog.as_mut() else {
            return false;
        };
        if dialog.handle_log_mouse(&Event::Mouse(mouse), now) {
            return true;
        }
        let (bmux_tui::event::MouseEventKind::Down(bmux_tui::event::MouseButton::Left), Some(hit)) =
            (mouse.kind, hit_id)
        else {
            return false;
        };
        let outcome = dialog.handle_click(hit, now);
        self.apply_jobs_outcome(chat, outcome)
    }

    fn apply_jobs_outcome(
        &mut self,
        chat: &mut ActiveChat,
        outcome: super::jobs_dialog::JobsOutcome,
    ) -> bool {
        use super::jobs_dialog::JobsOutcome;
        let Some(session_id) = self
            .jobs_dialog
            .as_ref()
            .map(super::jobs_dialog::JobsDialogState::session_id)
        else {
            return false;
        };
        match outcome {
            JobsOutcome::Handled => {}
            JobsOutcome::Close => {
                self.jobs_dialog = None;
                chat.app.set_status("background jobs closed".to_owned());
            }
            JobsOutcome::Stop(job) => {
                chat.start_effect(TuiEffect::StopBackgroundJob { session_id, job });
            }
            JobsOutcome::Leave(job) => {
                chat.start_effect(TuiEffect::LeaveBackgroundJobRunning { session_id, job });
            }
            JobsOutcome::Ignored => return false,
        }
        true
    }

    /// The jobs view when it shows `session_id`.
    fn jobs_dialog_of(
        &mut self,
        session_id: bcode_session_models::SessionId,
    ) -> Option<&mut super::jobs_dialog::JobsDialogState> {
        self.jobs_dialog
            .as_mut()
            .filter(|dialog| dialog.session_id() == session_id)
    }

    pub fn handle_timeline_dialog_key(
        &mut self,
        chat: &mut ActiveChat,
        stroke: KeyStroke,
        keymap: &super::keymap::BmuxKeyMap,
    ) -> TimelineDialogRootOutcome {
        let Some(dialog) = self.timeline_dialog.as_mut() else {
            return TimelineDialogRootOutcome::Unhandled;
        };
        match dialog.handle_key_with_keymap(stroke, keymap) {
            super::timeline_dialog::TimelineDialogOutcome::Milestones => {
                if let Some(session_id) = chat.viewing_session_id() {
                    if let Some(request) = self.milestone_requests.begin(session_id, None, dialog) {
                        chat.replace_effect(TuiEffect::LoadMilestones { request });
                    }
                    chat.app
                        .set_status("loading canonical milestones…".to_owned());
                }
                TimelineDialogRootOutcome::Handled
            }
            super::timeline_dialog::TimelineDialogOutcome::NextMilestonePage => {
                if !self.milestone_requests.is_pending()
                    && let (Some(session_id), Some(after_sequence)) =
                        (chat.viewing_session_id(), dialog.next_after_sequence())
                {
                    if let Some(request) =
                        self.milestone_requests
                            .begin(session_id, Some(after_sequence), dialog)
                    {
                        chat.replace_effect(TuiEffect::LoadMilestones { request });
                    }
                    chat.app
                        .set_status("loading next milestone page…".to_owned());
                }
                TimelineDialogRootOutcome::Handled
            }
            super::timeline_dialog::TimelineDialogOutcome::Prompts => {
                self.milestone_requests.cancel();
                chat.app.retry_older_input_history();
                *dialog = super::timeline_dialog::TimelineDialogState::prompts(
                    chat.app.timeline_entries(),
                    chat.app.has_older_input_history(),
                );
                TimelineDialogRootOutcome::Handled
            }
            super::timeline_dialog::TimelineDialogOutcome::Handled => {
                chat.app.retry_older_input_history();
                chat.app.set_status("timeline".to_owned());
                TimelineDialogRootOutcome::Handled
            }
            super::timeline_dialog::TimelineDialogOutcome::Activate => {
                let selected = dialog.selected_entry().cloned();
                self.timeline_dialog = None;
                selected.map_or(
                    TimelineDialogRootOutcome::Handled,
                    TimelineDialogRootOutcome::Jump,
                )
            }
            super::timeline_dialog::TimelineDialogOutcome::Cancel => {
                self.milestone_requests.cancel();
                self.timeline_dialog = None;
                chat.app.set_status("timeline closed".to_owned());
                TimelineDialogRootOutcome::Handled
            }
            super::timeline_dialog::TimelineDialogOutcome::Ignored => {
                TimelineDialogRootOutcome::Unhandled
            }
        }
    }

    pub fn handle_thinking_dialog_key(
        &mut self,
        chat: &mut ActiveChat,
        stroke: KeyStroke,
        keymap: &super::keymap::BmuxKeyMap,
    ) -> ThinkingDialogRootOutcome {
        let Some(dialog) = self.thinking_dialog.as_mut() else {
            return ThinkingDialogRootOutcome::Unhandled;
        };
        match dialog.handle_key_with_keymap(stroke, keymap) {
            super::thinking_dialog::ThinkingDialogOutcome::Handled => {
                chat.app
                    .set_status("reasoning output setting changed".to_owned());
                ThinkingDialogRootOutcome::Handled
            }
            super::thinking_dialog::ThinkingDialogOutcome::Apply => {
                let dialog = self.thinking_dialog.take().expect("dialog checked above");
                ThinkingDialogRootOutcome::Apply {
                    effort: dialog.effort().map(ToOwned::to_owned),
                    summary: dialog.summary().map(ToOwned::to_owned),
                    visible: dialog.visible(),
                    mode: dialog.mode(),
                }
            }
            super::thinking_dialog::ThinkingDialogOutcome::Cancel => {
                self.thinking_dialog = None;
                chat.app
                    .set_status("reasoning output settings canceled".to_owned());
                ThinkingDialogRootOutcome::Handled
            }
            super::thinking_dialog::ThinkingDialogOutcome::Ignored => {
                ThinkingDialogRootOutcome::Unhandled
            }
        }
    }

    pub fn session_changed(&mut self, session_id: Option<bcode_session_models::SessionId>) {
        // What was typed before still goes to its session, on the connection that is closed then.
        self.viewport_input_task = None;
        self.typed_input = None;
        self.typed_input_task = None;
        self.invocation_input_connection = InvocationInputConnection::default();
        self.viewport_input_retry_at = Instant::now();
        self.request_draft_handoff.clear();
        if let Some(stream) = &mut self.artifact_stream {
            stream.retain_session(session_id);
        }
    }

    /// Send input typed into a running invocation of `session_id`. Inputs go out in the order
    /// they were typed.
    pub(super) fn send_typed_input(
        &mut self,
        session_id: bcode_session_models::SessionId,
        input: bcode_tool::ToolInvocationInput,
    ) {
        if self
            .typed_input
            .as_ref()
            .is_none_or(tokio::sync::mpsc::UnboundedSender::is_closed)
        {
            let Some(client) = self.foreground_client.clone() else {
                return;
            };
            let (sender, mut queued) = tokio::sync::mpsc::unbounded_channel::<(
                bcode_session_models::SessionId,
                bcode_tool::ToolInvocationInput,
            )>();
            let connection = self.invocation_input_connection.clone();
            self.typed_input_task = Some(tokio::spawn(async move {
                while let Some((session_id, input)) = queued.recv().await {
                    if let Err(error) = connection.send(&client, session_id, input).await {
                        tracing::debug!(%error, "typed input dropped");
                    }
                }
            }));
            self.typed_input = Some(sender);
        }
        if let Some(sender) = &self.typed_input {
            let _ = sender.send((session_id, input));
        }
    }

    fn prepare_viewport_inputs(&mut self, chat: &ActiveChat, frame_area: Rect) {
        if Instant::now() < self.viewport_input_retry_at
            || self
                .viewport_input_task
                .as_ref()
                .is_some_and(|task| !task.is_finished())
        {
            return;
        }
        let Some(session_id) = chat.attached_session_id() else {
            return;
        };
        let Some(presentation) = chat.app.plugin_presentation() else {
            return;
        };
        let area = super::render::transcript_area_for_frame(&chat.app, frame_area);
        let Some(stream) = &self.artifact_stream else {
            return;
        };
        let inputs = stream.viewport_inputs(
            session_id,
            presentation,
            bmux_tui::geometry::Size::new(area.width, area.height.saturating_sub(3).max(1)),
            |id| chat.app.tool_invocation_is_terminal(id),
        );
        self.viewport_input_retry_at = Instant::now() + std::time::Duration::from_millis(250);
        if inputs.is_empty() {
            return;
        }
        let Some(client) = self.foreground_client.clone() else {
            return;
        };
        // Viewport inputs go to running tools. A daemon that stopped for idleness has none, and
        // these are no reason to start it again.
        if client.daemon_presence() != bcode_client::DaemonPresence::Live {
            return;
        }
        self.send_viewport_inputs(client, session_id, inputs);
    }

    fn send_viewport_inputs(
        &mut self,
        client: bcode_client::BcodeClient,
        session_id: bcode_session_models::SessionId,
        inputs: Vec<bcode_tool::ToolInvocationInput>,
    ) {
        let connection = self.invocation_input_connection.clone();
        self.viewport_input_task = Some(tokio::spawn(async move {
            for input in inputs {
                if let Err(error) = connection.send(&client, session_id, input).await {
                    tracing::debug!(%error, "viewport input deferred");
                    break;
                }
            }
        }));
    }

    #[cfg(test)]
    pub const fn timeline_dialog_for_test(
        &self,
    ) -> Option<&super::timeline_dialog::TimelineDialogState> {
        self.timeline_dialog.as_ref()
    }

    /// Load older prompts when the composer's history or the timeline gets close to them.
    pub fn load_older_input_history(&self, chat: &mut ActiveChat) {
        let wanted = self
            .timeline_dialog
            .as_ref()
            .is_some_and(super::timeline_dialog::TimelineDialogState::wants_older_prompts);
        // While another session opens, the app still shows this one.
        if let Some(session_id) = chat.app.session_id()
            && let Some(before) = chat.app.request_older_input_history(wanted)
        {
            chat.replace_effect(TuiEffect::LoadInputHistory { session_id, before });
        }
    }

    pub fn prepare_runtime_work(&mut self, chat: &ActiveChat, frame_area: Rect) {
        self.prepare_viewport_inputs(chat, frame_area);
        if let Some(stream) = &mut self.artifact_stream {
            stream.start_due_fetches(Instant::now());
        }
        record_artifact_stream_stats(self);
    }

    pub fn next_interactive_surface_retry_at(&self, now: Instant) -> Option<Instant> {
        self.interactive_surface_queue.next_retry_at(now)
    }

    pub fn next_surface_open_request(
        &self,
    ) -> Option<super::interactive_surface::InteractiveSurfaceRequest> {
        self.next_openable_surface(Instant::now()).cloned()
    }

    /// One surface shows at a time. A session-owned one the user has not turned to makes room
    /// for a newer request, which may be one the session does wait for.
    fn next_openable_surface(
        &self,
        now: Instant,
    ) -> Option<&super::interactive_surface::InteractiveSurfaceRequest> {
        match &self.interactive_surface {
            Some(surface) if surface.holds_keys() => None,
            Some(_) => self.interactive_surface_queue.next_ready(now, true),
            None => self.interactive_surface_queue.next_ready(now, false),
        }
    }

    pub fn complete_interactive_surface_open(
        &mut self,
        result: Result<Box<InteractiveSurfaceState>, super::interactive_surface::SurfaceOpenError>,
    ) -> InteractiveSurfaceOpenCompletion {
        let now = Instant::now();
        let focus = std::mem::take(&mut self.focus_next_surface);
        match result {
            Ok(mut surface) => {
                let is_expected = self
                    .next_openable_surface(now)
                    .is_some_and(|request| request.interaction_id() == surface.interaction_id());
                if !is_expected {
                    return InteractiveSurfaceOpenCompletion::Stale;
                }
                self.interactive_surface_queue
                    .remove(surface.interaction_id());
                surface.set_focused(focus);
                self.reveal_surface = focus;
                if let Some(replaced) = self.interactive_surface.replace(*surface) {
                    self.interactive_surface_queue.park(replaced);
                }
                InteractiveSurfaceOpenCompletion::Opened
            }
            Err(error) => {
                tracing::warn!(
                    interaction_id = error.interaction_id,
                    reason = error.reason,
                    permanent = error.permanent,
                    "failed to open interactive TUI surface"
                );
                let permanent = error.permanent;
                InteractiveSurfaceOpenCompletion::Failed(
                    self.interactive_surface_queue
                        .failed(&error, now)
                        .map(|reason| {
                            if permanent {
                                format!("Cannot show this request here: {reason}")
                            } else {
                                format!("Cannot show this request yet, retrying: {reason}")
                            }
                        }),
                )
            }
        }
    }

    /// Whether the visible surface is one its session does not wait for.
    pub fn session_owned_surface(&self) -> bool {
        self.interactive_surface
            .as_ref()
            .is_some_and(InteractiveSurfaceState::is_session_owned)
    }

    /// Whether a question of the agent is to be shown and is not open yet.
    pub fn managed_question_opens(&self) -> bool {
        self.managed_interactions.presented().is_some_and(|key| {
            self.interactive_surface_queue
                .will_open(&super::managed_controls::surface_interaction_id(key))
        })
    }

    /// Whether ordinary keys are for the visible surface, once it was read.
    pub fn interactive_surface_holds_keys(&self) -> bool {
        self.interactive_surface
            .as_ref()
            .is_some_and(InteractiveSurfaceState::holds_keys)
    }

    /// Whether a click on the visible surface may act on it.
    pub fn interactive_surface_takes_clicks(&self) -> bool {
        self.interactive_surface
            .as_ref()
            .is_some_and(InteractiveSurfaceState::takes_clicks)
    }

    /// Whether the visible surface gets ordinary keys rather than the composer.
    pub fn interactive_surface_takes_keys(&self) -> bool {
        self.interactive_surface
            .as_ref()
            .is_some_and(InteractiveSurfaceState::takes_keys)
    }

    /// Turn to the visible session-owned surface, or back to the composer.
    pub const fn focus_session_owned_surface(&mut self, focused: bool) {
        if let Some(surface) = &mut self.interactive_surface {
            surface.set_focused(focused);
        }
    }

    /// Turn from the visible session-owned surface to the next open request: one that was not
    /// shown yet, or else the one set aside longest. Returns whether there is one.
    pub fn focus_next_session_owned_surface(&mut self) -> bool {
        let unseen = self
            .interactive_surface_queue
            .next_ready(Instant::now(), true)
            .is_some();
        let found = unseen || self.interactive_surface_queue.unpark_next();
        if found {
            self.focus_next_surface = true;
            self.focus_session_owned_surface(false);
        }
        found
    }

    pub(super) const fn active_interactive_surface_geometry(
        &self,
    ) -> Option<InteractiveSurfaceGeometry> {
        self.interactive_surface_geometry
    }

    /// Project only a currently visible owner field through the retained interaction geometry.
    pub fn interactive_focused_text_field(
        &self,
    ) -> Option<bcode_plugin_sdk::tui::FocusedTextFieldSnapshot> {
        let geometry = self.interactive_surface_geometry?;
        if geometry.destination.is_empty() {
            return None;
        }
        let mut field = self.interactive_surface.as_ref()?.focused_text_field()?;
        // Owners report retained visible geometry in host coordinates, including sliced
        // presentation. Clip to the actual destination; reprojecting would translate twice.
        let content = field.content_rect.intersection(geometry.destination);
        let anchor = field.anchor.intersection(content);
        if content.is_empty() || anchor.is_empty() || !field.eligible {
            return None;
        }
        field.content_rect = content;
        field.anchor = anchor;
        Some(field)
    }

    pub fn apply_interactive_focused_text_field_edit(
        &mut self,
        edit: &bcode_plugin_sdk::tui::FocusedTextFieldEdit,
    ) -> (
        bcode_plugin_sdk::tui::FocusedTextFieldEditResult,
        InteractiveSurfaceEventOutcome,
    ) {
        if self
            .interactive_focused_text_field()
            .is_none_or(|current| edit.validate(&current).is_err())
        {
            return (
                bcode_plugin_sdk::tui::FocusedTextFieldEditResult::Rejected(
                    bcode_plugin_sdk::composer::ComposerValidationError::Stale,
                ),
                InteractiveSurfaceEventOutcome::Consumed,
            );
        }
        self.interactive_surface.as_mut().map_or(
            (
                bcode_plugin_sdk::tui::FocusedTextFieldEditResult::Rejected(
                    bcode_plugin_sdk::composer::ComposerValidationError::Stale,
                ),
                InteractiveSurfaceEventOutcome::Consumed,
            ),
            |surface| surface.apply_focused_text_field_edit(edit),
        )
    }

    pub(super) fn routes_non_mouse_event_to_interactive_surface(
        &self,
        config: bcode_config::TuiInteractionConfig,
    ) -> bool {
        self.interactive_surface
            .as_ref()
            .is_none_or(InteractiveSurfaceState::takes_keys)
            && !self.interactive_surface_geometry.is_some_and(|geometry| {
                geometry.placement == InteractiveSurfacePlacement::Transcript
                    && geometry.destination.is_empty()
                    && config.offscreen_focus == bcode_config::TuiInteractionOffscreenFocus::Suspend
            })
    }

    /// Keep the committed terminal scene while an async operation owns the surface.
    pub(crate) fn root_plugin_paint_pending(&self) -> bool {
        self.foreground() == Some(super::foreground::Foreground::Plugin)
            && self
                .plugin_surface
                .as_ref()
                .is_some_and(|surface| surface.surface.is_none())
    }

    /// Resolve one foreground in input priority order. Painting and routing share this policy.
    pub(crate) fn foreground(&self) -> Option<super::foreground::Foreground> {
        use super::foreground::Foreground;
        [
            (
                self.plugin_surface.is_some() && !self.root_plugin_surface_is_suspended(),
                Foreground::Plugin,
            ),
            (self.session_picker.is_some(), Foreground::Sessions),
            (self.auth_pool_picker.is_some(), Foreground::AuthPool),
            (self.model_switcher.is_some(), Foreground::Model),
            (self.skill_picker.is_some(), Foreground::Skill),
            (self.child_follow_up.is_some(), Foreground::ChildFollowUp),
            (
                self.working_directory_dialog.is_some(),
                Foreground::WorkingDirectory,
            ),
            (self.worktree_create_dialog.is_some(), Foreground::Worktree),
            (
                self.workspace_review.is_some() || self.permission_dialog.is_some(),
                Foreground::Permission,
            ),
            (self.streaming_configurator.is_some(), Foreground::Streaming),
            (self.timeline_dialog.is_some(), Foreground::Timeline),
            (self.jobs_dialog.is_some(), Foreground::Jobs),
            (self.thinking_dialog.is_some(), Foreground::Thinking),
            (self.appearance_picker.is_some(), Foreground::Appearance),
            (self.palette.is_some(), Foreground::Commands),
            (self.slash_palette.is_some(), Foreground::Slash),
        ]
        .into_iter()
        .find_map(|(active, foreground)| active.then_some(foreground))
    }

    /// The key scope of the host's modal foreground; `None` without one, or if its keys belong
    /// to a plugin surface or a review.
    pub(crate) fn modal_scope(&self) -> Option<&'static str> {
        use super::foreground::Foreground;
        use super::session_picker::SessionPickerMode;
        Some(match self.foreground()? {
            Foreground::Plugin | Foreground::Slash => return None,
            Foreground::Sessions => match self.session_picker.as_ref()?.mode() {
                SessionPickerMode::Filter => "session_picker",
                SessionPickerMode::Rename => "session_rename",
                SessionPickerMode::DeleteConfirm => "session_delete",
                SessionPickerMode::TranscriptSearch => "session_search",
            },
            Foreground::AuthPool => "auth_pool_picker",
            Foreground::Model => super::model_switcher::KEYMAP_SCOPE,
            Foreground::Skill => "skill_picker",
            Foreground::ChildFollowUp => "child_follow_up",
            Foreground::WorkingDirectory => "working_directory",
            Foreground::Worktree => "worktree_create",
            Foreground::Permission if self.workspace_review.is_some() => return None,
            Foreground::Permission => "permission",
            Foreground::Streaming => "streaming_configurator",
            Foreground::Timeline => "timeline",
            Foreground::Jobs => super::jobs_dialog::KEYMAP_SCOPE,
            Foreground::Thinking => "thinking_dialog",
            Foreground::Appearance => super::appearance_picker::APPEARANCE_PICKER_SCOPE,
            Foreground::Commands => "command_palette",
        })
    }

    pub(crate) fn modal_foreground(&self) -> bool {
        self.foreground()
            .is_some_and(super::foreground::Foreground::is_modal)
    }

    /// Whether the foreground paints the whole canvas, hiding the chat transcript and chrome.
    pub(crate) fn foreground_owns_canvas(&self) -> bool {
        use super::foreground::Foreground;
        matches!(
            self.foreground(),
            Some(
                Foreground::Plugin
                    | Foreground::Sessions
                    | Foreground::AuthPool
                    | Foreground::Skill
            )
        )
    }

    pub const fn has_session_picker(&self) -> bool {
        self.session_picker.is_some()
    }

    /// The start that ended and over to which the conversation did not go yet.
    pub(crate) fn settled_start(&self) -> Option<u64> {
        (self.started_agent.as_ref().map(|(start, _)| *start))
            .or_else(|| self.failed_resume.as_ref().map(|(start, _)| *start))
    }

    /// The open session list.
    #[cfg(test)]
    pub const fn session_picker(&self) -> Option<&super::session_picker::SessionPickerApp> {
        self.session_picker.as_ref()
    }

    /// Ask for a model once it is known that `agent`, who the loaded history shows, is gone: another
    /// agent never takes over by itself. Returns whether something changed.
    pub fn ask_for_model_after(&mut self, chat: &mut ActiveChat, agent: Option<&str>) -> bool {
        let Some(agent) = agent else {
            return false;
        };
        if self.without_external_agent.is_none()
            || self.without_external_agent != chat.viewing_session_id()
            || chat.app.external_agent_only()
        {
            return false;
        }
        self.without_external_agent = None;
        // The choice may be known here before it arrives with the history.
        if self.model_chosen_for == chat.viewing_session_id() {
            return false;
        }
        chat.app.lose_agent(agent);
        // It was meant for that agent.
        self.typed_ahead.do_not_send();
        true
    }

    /// Wait behind the conversation for its agent, which this or another window has started or
    /// resumed. `agent` is its name, when the loaded history tells it.
    pub fn await_starting_agent(&mut self, chat: &mut ActiveChat, agent: Option<&str>) -> bool {
        let Some(session_id) = self.starting_external_agent.take() else {
            return false;
        };
        let Some(client) = self.foreground_client.clone() else {
            return false;
        };
        if chat.viewing_session_id() != Some(session_id) || chat.app.external_agent_only() {
            return false;
        }
        let chosen = crate::agent_start::ChosenAgent {
            label: agent.unwrap_or("The agent").to_owned(),
            model: String::new(),
        };
        chat.app.begin_agent_start(chosen.clone());
        self.agent_start = Some(crate::AgentStart::begin(
            chosen.label,
            chosen.model,
            async move {
                match client.settled_managed_session_binding(session_id).await {
                    Ok(Some(_)) => Ok(crate::StartedAgent {
                        session_id,
                        target: None,
                    }),
                    Ok(None) => Err("it could not go on".to_owned()),
                    Err(error) => Err(error.to_string()),
                }
            },
        ));
        true
    }

    pub fn set_session_picker_launch_directory(&mut self, directory: std::path::PathBuf) {
        self.session_picker_launch_directory = directory;
    }

    pub fn open_session_picker(&mut self, chat: &mut ActiveChat) {
        self.open_session_picker_with_mode(chat, false);
    }

    /// Open the session list, and tell above it why when the user asked for something else.
    pub fn open_session_picker_because(&mut self, chat: &mut ActiveChat, reason: Option<String>) {
        self.open_session_picker(chat);
        if let Some(picker) = self.session_picker.as_mut() {
            picker.set_reason(reason);
        }
    }

    pub fn open_session_search(&mut self, chat: &mut ActiveChat) {
        self.open_session_picker_with_mode(chat, true);
    }

    fn open_session_picker_with_mode(&mut self, chat: &mut ActiveChat, search: bool) {
        // Nobody chooses from a list that they have not seen.
        self.typed_ahead.clear();
        let mut picker = super::session_picker::SessionPickerApp::remembered(
            bcode_session_view::project::Project::of(&self.session_picker_launch_directory),
        );
        if search {
            picker.start_transcript_search();
        } else {
            picker.set_loading_status("Loading sessions…".to_owned());
        }
        self.session_picker = Some(picker);
        self.restart_session_picker_subscription(chat);
        chat.app.set_status(if search {
            "session search".to_owned()
        } else {
            "session picker".to_owned()
        });
    }

    fn restart_session_picker_subscription(&mut self, chat: &mut ActiveChat) {
        chat.app.invalidate_child_requests();
        self.session_picker_generation = self
            .session_picker_generation
            .checked_add(1)
            .expect("picker generation exhausted");
        let Some(picker) = self.session_picker.as_ref() else {
            return;
        };
        chat.replace_effect(TuiEffect::LoadSessionPicker(
            super::session_list_loader::SessionListRequest {
                generation: self.session_picker_generation,
                directory: self.session_picker_launch_directory.clone(),
                pages: picker.pages(),
            },
        ));
    }

    /// Add what was found out since the list was shown.
    fn add_to_session_picker(
        &mut self,
        generation: u64,
        addition: super::session_list_loader::SessionListAddition,
    ) {
        if generation == self.session_picker_generation
            && let Some(picker) = self.session_picker.as_mut()
        {
            picker.add(addition);
        }
    }

    pub fn apply_session_picker_result(
        &mut self,
        generation: u64,
        result: Result<bcode_session_models::SessionCatalogPage, bcode_client::ClientError>,
    ) {
        if generation != self.session_picker_generation {
            return;
        }
        let Some(picker) = self.session_picker.as_mut() else {
            return;
        };
        match result {
            Ok(session_list) => {
                let previous_mode = picker.mode();
                picker.set_has_older(session_list.next_cursor.is_some());
                picker.replace_sessions(session_list.sessions);
                let canceled = matches!(
                    previous_mode,
                    super::session_picker::SessionPickerMode::Rename
                        | super::session_picker::SessionPickerMode::DeleteConfirm
                ) && picker.mode()
                    == super::session_picker::SessionPickerMode::Filter;
                let cancellation = canceled.then(|| picker.status().to_owned());
                picker.set_catalog_status(&session_list.catalog_status);
                if let Some(cancellation) = cancellation {
                    picker.set_status(format!("{cancellation}; {}", picker.status()));
                }
            }
            Err(error) => {
                picker.set_status(format!("The sessions could not be read: {error}"));
            }
        }
    }

    pub fn apply_session_import_result(
        &mut self,
        result: Result<
            (
                bcode_session_models::SessionSummary,
                Vec<bcode_ipc::SessionImportWarning>,
            ),
            bcode_client::ClientError,
        >,
    ) -> Option<bcode_session_models::SessionId> {
        let picker = self.session_picker.as_mut()?;
        match result {
            Ok((session, warnings)) => {
                let session_id = session.id;
                self.import_notice = import_notice(&warnings).map(|text| (session_id, text));
                self.session_picker = None;
                Some(session_id)
            }
            Err(error) => {
                picker.end_copy();
                picker.set_status(format!(
                    "The copy could not be made, and nothing was changed: {error}"
                ));
                None
            }
        }
    }

    pub fn apply_session_mutation_result(
        &mut self,
        action: &str,
        result: Result<bcode_session_models::SessionSummary, bcode_client::ClientError>,
    ) {
        let Some(picker) = self.session_picker.as_mut() else {
            return;
        };
        match result {
            Ok(_) => picker.finish_mutation(format!("Session {action}; refreshing…")),
            Err(error) => picker.finish_mutation(format!("Session {action} failed: {error}")),
        }
    }

    pub fn apply_session_search_result(
        &mut self,
        result: Result<
            (
                bcode_session_search::FederatedSessionSearchResponse,
                Vec<bcode_session_search::HydratedSessionSearchHit>,
            ),
            bcode_client::ClientError,
        >,
        keymap: &super::keymap::BmuxKeyMap,
    ) {
        let Some(picker) = self.session_picker.as_mut() else {
            return;
        };
        let go_on = keymap.hint("session_search", "tui.search.nextMatch");
        match result {
            Ok((response, hydrated)) => picker.record_search_step(response, hydrated, &go_on),
            Err(error) => {
                picker.stop_search_step(&format!("Transcript search failed: {error}."), &go_on);
            }
        }
    }

    /// Handle a catalog control from the same measured hit map used for painting.
    pub fn handle_session_catalog_control(&mut self, chat: &mut ActiveChat, id: &str) -> bool {
        let Some(picker) = self.session_picker.as_mut() else {
            return false;
        };
        if picker.mode() != super::session_picker::SessionPickerMode::Filter {
            return false;
        }
        let reload = match id {
            "session.scope.local" => {
                picker.set_all_directories(false);
                false
            }
            "session.scope.all" => {
                picker.set_all_directories(true);
                false
            }
            "session.scope.next" => picker.show_older(),
            "session.scope.restart" => true,
            _ => return false,
        };
        if reload {
            self.restart_session_picker_subscription(chat);
        }
        true
    }

    #[allow(clippy::too_many_lines)]
    pub fn handle_session_picker_event(
        &mut self,
        chat: &mut ActiveChat,
        keymap: &super::keymap::BmuxKeyMap,
        event: &Event,
    ) -> SessionPickerRootOutcome {
        if let Event::Key(stroke) = event {
            let control = match keymap.action("session_picker", *stroke) {
                Some("tui.session.scopeToggle") => self.session_picker.as_ref().map(|picker| {
                    if picker.all_directories() {
                        "session.scope.local"
                    } else {
                        "session.scope.all"
                    }
                }),
                Some("tui.session.catalogNextPage") => Some("session.scope.next"),
                Some("tui.session.catalogRestart") => Some("session.scope.restart"),
                _ => None,
            };
            if let Some(control) = control
                && self.handle_session_catalog_control(chat, control)
            {
                return SessionPickerRootOutcome::Handled;
            }
        }
        let Some(picker) = self.session_picker.as_mut() else {
            return SessionPickerRootOutcome::Unhandled;
        };
        if let Event::Key(stroke) = event
            && picker.mode() == super::session_picker::SessionPickerMode::Filter
            && keymap.action("session_picker", *stroke) == Some("tui.session.copy")
        {
            if let Some(session_id) = picker.start_copy() {
                chat.replace_effect(TuiEffect::CopySession { session_id });
            }
            return SessionPickerRootOutcome::Handled;
        }
        match event {
            Event::Paste(text) => {
                let _ = super::text_input_flow::handle_paste(picker.active_input_mut(), text);
                if picker.mode() == super::session_picker::SessionPickerMode::Filter {
                    picker.refresh_filter();
                }
            }
            Event::Key(stroke) => match picker.mode() {
                super::session_picker::SessionPickerMode::Filter => {
                    let search =
                        keymap.action("session_picker", *stroke) == Some("tui.session.search");
                    if keymap.action("session_picker", *stroke)
                        == Some("tui.session.childrenNextPage")
                    {
                        if let Some((parent_id, after)) = picker.next_child_page() {
                            picker.retain_child_watch_window(parent_id, Some(after));
                            chat.replace_effect(TuiEffect::LoadSessionChildren {
                                parent_id,
                                after: Some(after),
                                generation: 0,
                            });
                        }
                        return SessionPickerRootOutcome::Handled;
                    }
                    if keymap.action("session_picker", *stroke) == Some("tui.control.right") {
                        if let Some(parent_id) = picker.toggle_selected_branch() {
                            picker.retain_child_watch_window(parent_id, None);
                            chat.replace_effect(TuiEffect::LoadSessionChildren {
                                parent_id,
                                after: None,
                                generation: 0,
                            });
                        }
                        return SessionPickerRootOutcome::Handled;
                    }
                    if keymap.action("session_picker", *stroke) == Some("tui.control.left") {
                        picker.select_parent();
                        return SessionPickerRootOutcome::Handled;
                    }
                    if search {
                        let query = picker.filter().buffer().text().trim().to_owned();
                        if query.is_empty() {
                            picker.set_status(
                                "Type a transcript query, then invoke Search".to_owned(),
                            );
                        } else {
                            picker.start_transcript_search();
                            let Ok((request, policy)) = picker.begin_search(&query) else {
                                picker.set_status(
                                    "Invalid search controls; invoke Search syntax for details"
                                        .to_owned(),
                                );
                                return SessionPickerRootOutcome::Handled;
                            };
                            chat.replace_effect(TuiEffect::SearchSessions {
                                request: Box::new(request),
                                policy,
                            });
                        }
                    } else if let Some(action) =
                        keymap.action_for_key(super::keymap::BmuxScope::SessionPicker, *stroke)
                    {
                        match action {
                            super::keymap::BmuxAction::SelectCancel => {
                                self.session_picker = None;
                                return SessionPickerRootOutcome::Canceled;
                            }
                            super::keymap::BmuxAction::SessionNew => {
                                self.session_picker = None;
                                return SessionPickerRootOutcome::Create;
                            }
                            super::keymap::BmuxAction::SessionRename => {
                                picker.start_rename();
                            }
                            super::keymap::BmuxAction::SessionDelete => {
                                picker.start_delete_confirmation();
                            }
                            super::keymap::BmuxAction::SelectConfirm => {
                                if let Some((place, arguments)) = picker.selected_elsewhere() {
                                    let open = super::execution_flow::OpenElsewhere {
                                        place: place.to_owned(),
                                        arguments: arguments.to_vec(),
                                    };
                                    self.session_picker = None;
                                    request_elsewhere(chat, self, open);
                                    return SessionPickerRootOutcome::Handled;
                                }
                                if let Some(import) = picker
                                    .selected_import()
                                    .filter(|import| import.imported_at_ms == 0)
                                    .cloned()
                                {
                                    picker.set_status("Opening a copy…".to_owned());
                                    chat.replace_effect(TuiEffect::ImportSession {
                                        source_id: import.source_id,
                                        external_session_id: import.external_session_id,
                                    });
                                } else if let Some(session_id) = picker.selected_session_id() {
                                    self.session_picker = None;
                                    return SessionPickerRootOutcome::Select(session_id);
                                }
                            }
                            super::keymap::BmuxAction::SelectUp => picker.select_previous(),
                            super::keymap::BmuxAction::SelectDown => picker.select_next(),
                            _ => {}
                        }
                    } else if super::text_input_flow::handle_key_in_scope(
                        picker.filter_mut(),
                        keymap,
                        "session_picker",
                        *stroke,
                    ) != bmux_tui_components::text_input::TextInputOutcome::Ignored
                    {
                        picker.refresh_filter();
                    }
                }
                super::session_picker::SessionPickerMode::Rename => {
                    if keymap.action("session_rename", *stroke) == Some("tui.control.cancel") {
                        picker.cancel_rename();
                    } else if keymap.action("session_rename", *stroke) == Some("tui.control.submit")
                    {
                        if let Some(session_id) = picker.selected_session_id() {
                            let name = picker.rename().buffer().text().trim();
                            let name = (!name.is_empty()).then(|| name.to_owned());
                            picker.finish_mutation("Renaming session…".to_owned());
                            chat.replace_effect(TuiEffect::RenameSession { session_id, name });
                        }
                    } else {
                        let _ = super::text_input_flow::handle_key_in_scope(
                            picker.rename_mut(),
                            keymap,
                            "session_rename",
                            *stroke,
                        );
                    }
                }
                super::session_picker::SessionPickerMode::DeleteConfirm => {
                    match keymap.action("session_delete", *stroke) {
                        Some("tui.control.cancel") => {
                            picker.cancel_delete();
                        }
                        Some("tui.control.submit") => {
                            if let Some(session_id) = picker.selected_session_id() {
                                picker.finish_mutation("Deleting session…".to_owned());
                                chat.replace_effect(TuiEffect::DeleteSession { session_id });
                            }
                        }
                        _ => {}
                    }
                }
                super::session_picker::SessionPickerMode::TranscriptSearch => match keymap
                    .action("session_search", *stroke)
                {
                    Some("tui.control.cancel") => {
                        if let Some((request, policy)) = picker.running_search_step() {
                            chat.cancel_effect(TuiEffect::SearchSessions {
                                request: Box::new(request),
                                policy,
                            });
                            picker.stop_search_step(
                                "Search stopped.",
                                &keymap.hint("session_search", "tui.search.nextMatch"),
                            );
                        } else {
                            picker.close_search_results();
                        }
                    }
                    Some("tui.control.submit") => {
                        let query = picker.filter().buffer().text().trim().to_owned();
                        if picker.shows_results_for(&query)
                            && let Some(hit) = picker.selected_search_result().cloned()
                        {
                            self.session_picker = None;
                            return SessionPickerRootOutcome::SearchHit(hit);
                        }
                        if query.is_empty() {
                            picker.set_status(
                                "Type a transcript query, then confirm Search".to_owned(),
                            );
                        } else {
                            let Ok((request, policy)) = picker.begin_search(&query) else {
                                picker.set_status(
                                    "Invalid search controls; invoke Search syntax for details"
                                        .to_owned(),
                                );
                                return SessionPickerRootOutcome::Handled;
                            };
                            chat.replace_effect(TuiEffect::SearchSessions {
                                request: Box::new(request),
                                policy,
                            });
                        }
                    }
                    Some("tui.search.mode") => {
                        picker.cycle_search_match_mode();
                    }
                    Some("tui.search.deep") => {
                        picker.toggle_search_depth();
                    }
                    Some("tui.search.content") => {
                        picker.cycle_search_sort();
                    }
                    Some("tui.search.nextMatch") => {
                        if let Some((request, policy)) = picker.continue_search() {
                            chat.replace_effect(TuiEffect::SearchSessions {
                                request: Box::new(request),
                                policy,
                            });
                        } else if picker.running_search_step().is_none() {
                            picker.set_status("There is no search to go on with".to_owned());
                        }
                    }
                    Some("tui.search.index") => {
                        picker.set_status("Inventorying canonical compatibility…".to_owned());
                        chat.replace_effect(TuiEffect::StartBulkMigration {
                            request: bcode_ipc::SessionBulkMigrationStartRequest {
                                mode: bcode_ipc::SessionBulkMigrationMode::Inventory,
                                session_ids: std::collections::BTreeSet::new(),
                                after_timestamp_ms: None,
                                before_timestamp_ms: None,
                                confirmation: None,
                            },
                        });
                    }
                    Some("tui.search.migrate") => {
                        if picker.confirm_canonical_migration() {
                            picker.set_status("Starting confirmed canonical migration…".to_owned());
                            chat.replace_effect(TuiEffect::StartBulkMigration {
                                request: bcode_ipc::SessionBulkMigrationStartRequest {
                                    mode: bcode_ipc::SessionBulkMigrationMode::Migrate,
                                    session_ids: std::collections::BTreeSet::new(),
                                    after_timestamp_ms: None,
                                    before_timestamp_ms: None,
                                    confirmation: Some(
                                        bcode_ipc::SESSION_BULK_MIGRATION_CONFIRMATION.to_owned(),
                                    ),
                                },
                            });
                        } else {
                            picker.set_status(
                                "Canonical migration is separate from indexing and creates verified backups. Invoke Migrate again to confirm"
                                    .to_owned(),
                            );
                        }
                    }
                    Some("tui.search.backfill") => {
                        picker.set_status("Starting separate derived search backfill…".to_owned());
                        chat.replace_effect(TuiEffect::StartSearchIndexing {
                            request: bcode_session_search::CompleteSessionSearchBackfillRequest {
                                provider_id: None,
                                session_ids: std::collections::BTreeSet::new(),
                                after_timestamp_ms: None,
                                before_timestamp_ms: None,
                                slice_deadline_ms: 30_000,
                            },
                        });
                    }
                    Some("tui.search.cancelMaintenance") => {
                        if let Some(operation_id) = picker.take_bulk_migration_operation_id() {
                            picker.set_status(
                                "Cancelling canonical migration between sessions…".to_owned(),
                            );
                            chat.replace_effect(TuiEffect::CancelBulkMigration { operation_id });
                        } else if let Some(operation_id) =
                            picker.take_search_backfill_operation_id()
                        {
                            picker.set_status("Cancelling derived search backfill…".to_owned());
                            chat.replace_effect(TuiEffect::CancelSearchIndexing { operation_id });
                        } else {
                            picker
                                .set_status("No active maintenance operation to cancel".to_owned());
                        }
                    }
                    Some("tui.search.help") => {
                        picker.set_status(super::session_search::SEARCH_CONTROL_HELP.to_owned());
                    }
                    Some("tui.control.up") => picker.select_previous(),
                    Some("tui.control.down") => picker.select_next(),
                    _ => {
                        let _ = super::text_input_flow::handle_key_in_scope(
                            picker.filter_mut(),
                            keymap,
                            "session_search",
                            *stroke,
                        );
                    }
                },
            },
            Event::Mouse(mouse) => picker.select_mouse(*mouse),
            Event::Focus(_) | Event::Resize(_) | Event::Tick | Event::User(_) => {}
        }
        SessionPickerRootOutcome::Handled
    }

    pub const fn has_interactive_surface(&self) -> bool {
        self.interactive_surface.is_some()
    }

    pub fn active_root_screen(&self) -> super::root_program::BcodeRuntimeScreen {
        use super::foreground::Foreground;
        use super::root_program::BcodeRuntimeScreen;
        match self.foreground() {
            Some(Foreground::Plugin) => BcodeRuntimeScreen::PluginSurface,
            Some(Foreground::Sessions) => BcodeRuntimeScreen::SessionPicker,
            Some(Foreground::AuthPool) => BcodeRuntimeScreen::AuthPool,
            Some(Foreground::Model) => BcodeRuntimeScreen::ModelPicker,
            Some(Foreground::Skill) => BcodeRuntimeScreen::SkillPicker,
            Some(Foreground::ChildFollowUp) => BcodeRuntimeScreen::ChildFollowUp,
            Some(Foreground::WorkingDirectory) => BcodeRuntimeScreen::WorkingDirectory,
            Some(Foreground::Worktree) => BcodeRuntimeScreen::WorktreeCreate,
            Some(Foreground::Permission) => BcodeRuntimeScreen::Permission,
            Some(Foreground::Streaming) => BcodeRuntimeScreen::Streaming,
            Some(Foreground::Timeline) => BcodeRuntimeScreen::Timeline,
            Some(Foreground::Jobs) => BcodeRuntimeScreen::Jobs,
            Some(Foreground::Thinking) => BcodeRuntimeScreen::Thinking,
            Some(Foreground::Appearance) => BcodeRuntimeScreen::Theme,
            Some(Foreground::Commands) => BcodeRuntimeScreen::CommandPalette,
            Some(Foreground::Slash) => BcodeRuntimeScreen::SlashPalette,
            None if self.interactive_surface_takes_keys() => BcodeRuntimeScreen::InteractiveSurface,
            None => BcodeRuntimeScreen::Chat,
        }
    }

    pub fn dismiss_interactive_surface(
        &self,
    ) -> Option<(String, bcode_session_models::ToolExchangeResolution)> {
        let surface = self.interactive_surface.as_ref()?;
        Some((
            surface.interaction_id().to_owned(),
            InteractiveSurfaceState::dismissed_resolution(),
        ))
    }

    /// Take what the frontend of the open question answered, when it runs beside this program.
    pub fn poll_interactive_surface(&mut self) -> Option<InteractiveSurfaceEventOutcome> {
        self.interactive_surface.as_mut()?.poll()
    }

    /// Take the oldest event that the open question was given and turned out to ignore.
    pub fn take_ignored_interactive_event(&mut self) -> Option<Event> {
        self.interactive_surface.as_mut()?.take_ignored_event()
    }

    pub fn handle_interactive_surface_event(
        &mut self,
        event: &Event,
    ) -> InteractiveSurfaceEventOutcome {
        let translated;
        let event = if matches!(event, Event::Mouse(_)) {
            let Some(geometry) = self.interactive_surface_geometry else {
                return InteractiveSurfaceEventOutcome::Ignored;
            };
            if geometry.destination.is_empty()
                || !matches!(event, Event::Mouse(mouse) if geometry.destination.contains(mouse.position))
            {
                return InteractiveSurfaceEventOutcome::Ignored;
            }
            if !self.interactive_surface_takes_clicks() {
                return InteractiveSurfaceEventOutcome::Consumed;
            }
            translated = InteractiveSurfaceState::translate_clipped_event(
                event.clone(),
                Rect::new(0, 0, geometry.destination.width, geometry.logical_height),
                geometry.visible_logical_offset,
                geometry.destination,
            );
            &translated
        } else {
            event
        };
        self.interactive_surface
            .as_mut()
            .map_or(InteractiveSurfaceEventOutcome::Ignored, |surface| {
                surface.handle_event_outcome(event)
            })
    }

    #[cfg(test)]
    pub fn active_interactive_surface_native_id_for_test(&self) -> Option<&str> {
        self.interactive_surface
            .as_ref()
            .map(InteractiveSurfaceState::surface_id_for_test)
    }

    #[cfg(test)]
    pub fn active_interactive_surface_work_shape_for_test(
        &self,
    ) -> bcode_plugin_sdk::tui::PluginTuiWorkShape {
        self.interactive_surface.as_ref().map_or_else(
            bcode_plugin_sdk::tui::PluginTuiWorkShape::default,
            InteractiveSurfaceState::work_shape_for_test,
        )
    }

    pub fn active_interactive_surface_id(&self) -> Option<&str> {
        self.interactive_surface
            .as_ref()
            .map(InteractiveSurfaceState::interaction_id)
    }

    #[cfg(test)]
    pub fn install_interactive_surface_for_test(&mut self, mut surface: InteractiveSurfaceState) {
        surface.read_for_test();
        self.interactive_surface = Some(surface);
    }

    /// Show `surface` as one that just opened, which nobody has read.
    #[cfg(test)]
    pub fn open_interactive_surface_for_test(&mut self, surface: InteractiveSurfaceState) {
        self.interactive_surface = Some(surface);
    }

    /// Whether the terminal can present images (BMUX host image capabilities).
    #[must_use]
    pub fn markdown_images_supported(&self) -> bool {
        self.markdown_image_capabilities.any_supported()
    }

    /// Handles to the host-side Markdown image loader and page worker, shared with the V2
    /// transcript's visual workers (both are cheap reference-counted handles; transcript
    /// presentation state is not shared).
    #[must_use]
    pub fn markdown_visual_workers(&self) -> super::transcript_v2_host::visuals::VisualWorkers {
        super::transcript_v2_host::visuals::VisualWorkers {
            images: self.markdown_image_loader.clone(),
            pages: super::transcript_v2_host::pages::builtin_worker(),
        }
    }

    /// Configure an explicit test host and inspect cloned compositor repair state.
    #[cfg(test)]
    pub(super) const fn image_presentation_for_test(
        &mut self,
        capabilities: bmux_image::HostImageCapabilities,
    ) -> &mut bmux_image::tui::TuiImageCompositor {
        self.markdown_image_capabilities = capabilities;
        &mut self.markdown_image_compositor
    }

    #[cfg(test)]
    pub const fn set_interactive_surface_geometry_for_test(
        &mut self,
        geometry: Option<InteractiveSurfaceGeometry>,
    ) {
        self.interactive_surface_geometry = geometry;
    }

    #[cfg(test)]
    pub fn latched_surface_outcome_for_test(
        &mut self,
    ) -> Option<bcode_session_models::ToolExchangeResolution> {
        match self
            .interactive_surface
            .as_mut()?
            .handle_event_outcome(&Event::Tick)
        {
            InteractiveSurfaceEventOutcome::Resolved(resolution) => Some(resolution),
            InteractiveSurfaceEventOutcome::Ignored
            | InteractiveSurfaceEventOutcome::Consumed
            | InteractiveSurfaceEventOutcome::Redraw
            | InteractiveSurfaceEventOutcome::Unavailable
            | InteractiveSurfaceEventOutcome::Relayout => None,
        }
    }

    pub fn complete_interactive_surface_resolution(&mut self, resolved: bool) {
        if resolved {
            self.interactive_surface = None;
        } else if let Some(surface) = self.interactive_surface.as_mut() {
            surface.clear_pending_resolution();
        }
    }

    pub fn abort_all_effects(&self) {
        self.xray_inspectors.shutdown();
    }

    pub fn queue_effect_cancellation(chat: &mut ActiveChat, effect: TuiEffect) {
        chat.pending_effects.cancel(effect);
    }
}

#[derive(Debug)]
struct DaemonConnectionMonitor {
    saw_success: bool,
    startup_phase: Option<bcode_metrics::startup::Phase>,
}

impl Default for DaemonConnectionMonitor {
    fn default() -> Self {
        Self {
            saw_success: false,
            startup_phase: Some(bcode_metrics::startup::phase("tui.initial_connection")),
        }
    }
}

impl DaemonConnectionMonitor {
    fn observe(
        &mut self,
        observation: &DaemonObservation,
    ) -> Option<super::app::DaemonConnectionState> {
        match observation {
            DaemonObservation::None | DaemonObservation::Failed(_) => None,
            DaemonObservation::Success => {
                if let Some(phase) = self.startup_phase.take() {
                    phase.finish();
                    bcode_metrics::startup::ready();
                }
                self.saw_success = true;
                Some(super::app::DaemonConnectionState::Connected)
            }
            DaemonObservation::Unavailable(_) => Some(if self.saw_success {
                super::app::DaemonConnectionState::IdleOffline
            } else {
                super::app::DaemonConnectionState::Unavailable
            }),
        }
    }
}

#[cfg(test)]
mod daemon_connection_monitor_tests {
    use super::{DaemonConnectionMonitor, DaemonObservation};
    use crate::app::DaemonConnectionState;

    #[test]
    fn application_failure_does_not_change_connectivity_state() {
        let mut monitor = DaemonConnectionMonitor::default();
        assert_eq!(
            monitor.observe(&DaemonObservation::Failed("rejected".to_owned())),
            None
        );
        assert_eq!(
            monitor.observe(&DaemonObservation::Success),
            Some(DaemonConnectionState::Connected)
        );
        assert_eq!(
            monitor.observe(&DaemonObservation::Failed("rejected".to_owned())),
            None
        );
    }

    #[test]
    fn unavailability_tracks_initial_and_post_success_offline_states() {
        let mut monitor = DaemonConnectionMonitor::default();
        assert_eq!(
            monitor.observe(&DaemonObservation::Unavailable("offline".to_owned())),
            Some(DaemonConnectionState::Unavailable)
        );
        assert_eq!(
            monitor.observe(&DaemonObservation::Success),
            Some(DaemonConnectionState::Connected)
        );
        assert_eq!(
            monitor.observe(&DaemonObservation::Unavailable("offline".to_owned())),
            Some(DaemonConnectionState::IdleOffline)
        );
    }
}

/// A message about the configuration that is shown once, not again by each reload.
#[derive(Default)]
struct ConfigurationNotice {
    /// The last shown message.
    announced: Option<String>,
    /// That message went into the view of a session that is still opening, which is discarded if
    /// the open fails or another one replaces it.
    unsettled: bool,
}

impl ConfigurationNotice {
    fn announce(&mut self, message: Option<String>, chat: &mut ActiveChat) {
        if message != self.announced {
            if let Some(message) = &message {
                chat.app.push_ephemeral_system_plain(message.clone());
            }
            self.unsettled = message.is_some() && chat.opening_session_id().is_some();
            self.announced = message;
        }
    }

    fn settle(&mut self, chat: &mut ActiveChat) -> bool {
        if !self.unsettled || chat.opening_session_id().is_some() {
            return false;
        }
        self.unsettled = false;
        let Some(message) = &self.announced else {
            return false;
        };
        if chat
            .app
            .ephemeral_notices()
            .any(|notice| notice.text() == message)
        {
            return false;
        }
        chat.app.push_ephemeral_system_plain(message.clone());
        true
    }
}

pub struct TuiRuntimeSettings {
    keymap: BmuxKeyMap,
    binding_issues: ConfigurationNotice,
    left_out_frontends: ConfigurationNotice,
    mouse_scroll_rows: usize,
    selection_autoscroll: bool,
    selection: bcode_config::TuiSelectionConfig,
    completion_settings: bcode_config::CompletionConfig,
    permissions: bcode_config::PermissionsConfig,
    frame_interval: Option<Duration>,
    runtime_config: bmux_tui_runtime::RuntimeConfig,
    metrics_enabled: bool,
    static_plugins: Vec<bcode_plugin::StaticBundledPlugin>,
    launch_working_directory: std::path::PathBuf,
    launch_options: super::TuiLaunchOptions,
}

impl TuiRuntimeSettings {
    pub fn bootstrap(
        launch_working_directory: std::path::PathBuf,
        static_plugins: &[bcode_plugin::StaticBundledPlugin],
    ) -> Self {
        let tui_config = TuiConfig::default();
        Self {
            keymap: BmuxKeyMap::from_config(&tui_config),
            binding_issues: ConfigurationNotice::default(),
            left_out_frontends: ConfigurationNotice::default(),
            mouse_scroll_rows: tui_config.mouse.effective_scroll_rows(),
            selection_autoscroll: tui_config.mouse.selection_autoscroll,
            selection: tui_config.selection,
            completion_settings: bcode_config::CompletionConfig::default(),
            permissions: bcode_config::PermissionsConfig::default(),
            frame_interval: tui_config.render.frame_interval(),
            runtime_config: super::runtime_adapter::config(&tui_config, false),
            metrics_enabled: false,
            static_plugins: static_plugins.to_vec(),
            launch_working_directory,
            launch_options: super::TuiLaunchOptions::default(),
        }
    }

    #[must_use]
    pub const fn with_launch_options(mut self, launch_options: super::TuiLaunchOptions) -> Self {
        self.launch_options = launch_options;
        self
    }

    /// Return how sessions step into and out of permission bypass.
    #[must_use]
    pub const fn permissions(&self) -> bcode_config::PermissionsConfig {
        self.permissions
    }

    /// Replace how sessions step into and out of permission bypass.
    pub const fn set_permissions(&mut self, permissions: bcode_config::PermissionsConfig) {
        self.permissions = permissions;
    }

    /// Return renderer-neutral command completion preferences.
    #[must_use]
    pub const fn completion_settings(&self) -> bcode_config::CompletionConfig {
        self.completion_settings
    }

    /// Update command completion preferences without rereading configuration.
    pub const fn set_completion_settings(&mut self, settings: bcode_config::CompletionConfig) {
        self.completion_settings = settings;
    }

    pub fn integrate_keymap_contributors(
        &mut self,
        actions: Result<
            Vec<bcode_plugin_sdk::tui::keymap::KeymapAction>,
            bcode_plugin_sdk::tui::keymap::KeymapError,
        >,
    ) {
        self.keymap.integrate_contributors(actions);
    }

    /// Show one message that names the configured key bindings without effect and one that names
    /// the plugin frontends left out of `chat`'s presentation, if there are any and the last
    /// message was not the same. Call it once contributors are integrated.
    pub fn announce_configuration_notices(&mut self, chat: &mut ActiveChat) {
        self.binding_issues
            .announce(self.keymap.binding_issues_message(), chat);
        let left_out = chat
            .app
            .plugin_presentation()
            .map_or_default(crate::plugin_tui::PluginTuiPresentation::left_out_frontends)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        self.left_out_frontends
            .announce((!left_out.is_empty()).then_some(left_out), chat);
    }

    /// Once no session is opening any more, show the messages again whose view was discarded.
    /// Returns whether it did.
    pub fn settle_configuration_notices(&mut self, chat: &mut ActiveChat) -> bool {
        let bindings = self.binding_issues.settle(chat);
        self.left_out_frontends.settle(chat) || bindings
    }

    pub fn apply_tui_config(&mut self, tui_config: &TuiConfig) {
        self.keymap = BmuxKeyMap::from_config(tui_config);
        self.mouse_scroll_rows = tui_config.mouse.effective_scroll_rows();
        self.selection_autoscroll = tui_config.mouse.selection_autoscroll;
        self.selection = tui_config.selection;
        self.frame_interval = tui_config.render.frame_interval();
        self.runtime_config = super::runtime_adapter::config(tui_config, self.metrics_enabled);
    }

    /// Build the domain-neutral BMUX runtime configuration for current TUI settings.
    #[must_use]
    pub const fn bmux_runtime_config(&self) -> bmux_tui_runtime::RuntimeConfig {
        self.runtime_config
    }

    pub const fn set_metrics_enabled(&mut self, enabled: bool) {
        self.metrics_enabled = enabled;
        self.runtime_config.collect_detailed_telemetry = enabled;
    }

    pub const fn metrics_enabled(&self) -> bool {
        self.metrics_enabled
    }

    pub const fn keymap(&self) -> &BmuxKeyMap {
        &self.keymap
    }

    /// Current transcript copy and clearing policy.
    #[must_use]
    pub const fn selection(&self) -> &bcode_config::TuiSelectionConfig {
        &self.selection
    }

    pub const fn selection_autoscroll(&self) -> bool {
        self.selection_autoscroll
    }

    pub const fn mouse_scroll_rows(&self) -> usize {
        self.mouse_scroll_rows
    }

    pub fn static_plugins(&self) -> &[bcode_plugin::StaticBundledPlugin] {
        &self.static_plugins
    }

    pub fn launch_working_directory(&self) -> &std::path::Path {
        &self.launch_working_directory
    }

    pub const fn launch_options(&self) -> super::TuiLaunchOptions {
        self.launch_options
    }
}

fn bulk_migration_status_message(
    status: &bcode_ipc::SessionBulkMigrationOperationStatus,
) -> String {
    let state = match status.state {
        bcode_ipc::SessionBulkMigrationState::Running => "running",
        bcode_ipc::SessionBulkMigrationState::CancellationRequested => "cancelling",
        bcode_ipc::SessionBulkMigrationState::Completed => "completed",
        bcode_ipc::SessionBulkMigrationState::NeedsAttention => "needs attention",
        bcode_ipc::SessionBulkMigrationState::Cancelled => "cancelled",
    };
    format!(
        "Canonical migration {state}: visited {}, migrated {}, blocked {}, failed {}",
        status.visited, status.migrated, status.blocked, status.failed
    )
}

fn search_backfill_status_message(
    status: &bcode_session_search::SessionSearchBackfillOperationStatus,
) -> String {
    let state = match status.state {
        bcode_session_search::SessionSearchBackfillOperationState::Running => "running",
        bcode_session_search::SessionSearchBackfillOperationState::CancellationRequested => {
            "cancelling"
        }
        bcode_session_search::SessionSearchBackfillOperationState::Completed => "completed",
        bcode_session_search::SessionSearchBackfillOperationState::NeedsAttention => {
            "needs attention"
        }
        bcode_session_search::SessionSearchBackfillOperationState::Cancelled => "cancelled",
        bcode_session_search::SessionSearchBackfillOperationState::Failed => "failed",
    };
    let Some(progress) = status.complete_progress.as_ref() else {
        return format!(
            "Derived search backfill {state}: revision {}",
            status.revision
        );
    };
    let unvisited = progress
        .selected_sessions
        .saturating_sub(progress.visited_sessions);
    format!(
        "Derived search backfill {state}: visited {}, complete {}, blocked/incomplete {}, failed {}, unvisited {}",
        progress.visited_sessions,
        progress.completed_sessions,
        progress.incomplete_sessions,
        progress.failed_sessions,
        unvisited
    )
}

/// How a plugin command's response is shown.
#[derive(Debug, PartialEq)]
struct PluginCommandPresentation {
    /// The status line text.
    status: Option<String>,
    /// A failure's full diagnostic, kept as a transcript notice: the status line shows only
    /// what fits its width.
    failure_notice: Option<String>,
    /// Native effects to apply, in order.
    effects: Vec<bcode_command::CommandEffect>,
}

// Failed command responses may carry diagnostics but cannot request native effects.
fn plugin_command_presentation(
    response: bcode_command::InvokeCommandResponse,
) -> PluginCommandPresentation {
    if response.success {
        PluginCommandPresentation {
            status: response.message,
            failure_notice: None,
            effects: response.effects,
        }
    } else {
        let message = response
            .message
            .filter(|message| !message.trim().is_empty())
            .unwrap_or_else(|| "Plugin command failed".to_owned());
        PluginCommandPresentation {
            status: Some(message.clone()),
            failure_notice: Some(message),
            effects: Vec::new(),
        }
    }
}

/// What an import has to tell about lossy content and earlier imports, one line each.
fn import_notice(warnings: &[bcode_ipc::SessionImportWarning]) -> Option<String> {
    use std::fmt::Write as _;
    if warnings.is_empty() {
        return None;
    }
    let mut notice = "About this import:".to_owned();
    for warning in warnings {
        let _ = write!(notice, "\n- {}", warning.message);
        if let Some(count) = warning.count {
            let _ = write!(notice, " ({count})");
        }
    }
    Some(notice)
}

/// One-time hint for other agents' credentials Bcode found but has not connected.
fn external_connection_notice(applications: &[String]) -> Option<String> {
    let (last, rest) = applications.split_last()?;
    let named = if rest.is_empty() {
        last.clone()
    } else {
        format!("{} and {last}", rest.join(", "))
    };
    Some(format!(
        "Found {named} credentials on this computer. Bcode can use them in place, without copying them: open /model and choose Connect."
    ))
}

fn schedule_monitor_refresh(chat: &mut ActiveChat) {
    if chat.attached_session_id().is_some() {
        for effect in chat.app.take_monitor_refresh() {
            chat.replace_effect(effect);
        }
        if let Some(effect) = chat.app.take_session_depth_request(Instant::now()) {
            chat.replace_effect(effect);
        }
    }
}

/// Reserve on the original completion before queue admission. Failure leaves the parent
/// recovery-required; no tokenless dispatch or second correlation ledger is permitted.
pub fn transfer_frontend_follow_up(
    chat: &mut ActiveChat,
    parent: &mut super::plugin_tui::dynamic::FrontendEffectResponsibility,
    mut effect: TuiEffect,
) -> bool {
    let Ok(token) = parent.follow_up() else {
        parent.recovery_required();
        return false;
    };
    chat.app.stamp_child_effect(&mut effect);
    let transfer = super::plugin_tui::dynamic::FrontendEffectTransfer::new(effect, token);
    if let Err(returned) = chat
        .pending_effects
        .try_push_frontend(super::effects::EffectSchedule::Replace, transfer)
    {
        let mut rejected = *returned;
        match &rejected.effect {
            TuiEffect::LoadChildActivity { session_id, .. } => {
                chat.app.finish_child_request(true, *session_id);
            }
            TuiEffect::LoadSessionChildren { parent_id, .. } => {
                chat.app.finish_child_request(false, *parent_id);
            }
            _ => {}
        }
        if rejected.responsibility.not_dispatched().is_err() {
            rejected.responsibility.recovery_required();
        }
        drop(rejected);
        parent.recovery_required();
        return false;
    }
    true
}

/// Apply through the existing owner, transferring correlated follow-up responsibility first.
#[allow(clippy::too_many_lines)]
pub fn apply_effect_result_with_frontend(
    settings: &mut TuiRuntimeSettings,
    chat: &mut ActiveChat,
    draft_autosave: &mut DraftAutosave,
    loop_state: &mut ChatLoopState,
    result: TuiEffectResult,
    mut frontend: Option<&mut super::plugin_tui::dynamic::FrontendEffectResponsibility>,
) {
    match result {
        // Owned by the transcript host, which applies it before shell effect handling.
        TuiEffectResult::TranscriptV2HistoryLoaded { .. } => {}
        TuiEffectResult::XrayOpened {
            session_id,
            message,
        } => {
            if chat.attached_session_id() == Some(session_id) {
                chat.app.set_status(message);
            }
        }
        TuiEffectResult::WorkspacePeeked { request, result } => {
            let root = chat.attached_session_id();
            chat.app.finish_workspace_preview(root, &request, result);
        }
        TuiEffectResult::SessionDepthLoaded { session_id, result } => match result {
            Ok(depth) => chat.app.apply_session_depth(session_id, depth),
            Err(error) => {
                tracing::debug!(%session_id, %error, "could not read the child-session depth");
                chat.app.session_depth_failed(session_id, Instant::now());
            }
        },
        TuiEffectResult::SessionChildrenLoaded {
            parent_id,
            generation,
            result,
        } => {
            if !chat.app.accepts_child_result(false, parent_id, generation) {
                return;
            }
            chat.app.finish_child_request(false, parent_id);
            match &result {
                Ok(page) => chat.app.apply_monitor_children(parent_id, page),
                Err(error) if loop_state.session_picker.is_none() => {
                    chat.app
                        .monitor_observation_failed(parent_id, &error.to_string());
                }
                Err(_) => {}
            }
            if let Some(picker) = loop_state.session_picker.as_mut() {
                match result {
                    Ok(page) => picker.apply_children(parent_id, page),
                    Err(error) => {
                        picker.set_status(format!("Children unavailable/degraded: {error}"));
                    }
                }
            }
        }
        TuiEffectResult::ChildActivityLoaded {
            session_id,
            generation,
            result,
        } => {
            if !chat.app.accepts_child_result(true, session_id, generation) {
                return;
            }
            let after = chat.app.finish_child_request(true, session_id);
            if chat.attached_session_id() == Some(session_id)
                || chat.app.monitor_discovery_frontier().contains(&session_id)
            {
                match result {
                    Ok(page) => chat.app.apply_activity_window(session_id, after, page),
                    Err(error) => chat
                        .app
                        .monitor_observation_failed(session_id, &error.to_string()),
                }
            }
        }
        TuiEffectResult::SessionOpenProgress { snapshot } => {
            apply_session_open_progress(chat, &snapshot);
        }
        TuiEffectResult::SessionOpened { session_id, result } => {
            if chat.opening_session_id() != Some(session_id) {
                if let Some(parent) = frontend.as_deref_mut() {
                    parent.recovery_required();
                }
                if let Ok((_, task)) = *result {
                    task.abort();
                }
                return;
            }
            let successful = result
                .as_ref()
                .as_ref()
                .is_ok_and(|(attached, _)| attached.session.id == session_id);
            if successful && let Some(stream) = &mut loop_state.artifact_stream {
                stream.retain_session(Some(session_id));
            }
            if successful && let Ok((attached, _)) = result.as_ref() {
                let presentation = chat.app.plugin_presentation();
                for event in &attached.history {
                    if let Some(stream) = &mut loop_state.artifact_stream {
                        stream.observe_finalized_artifact(
                            event.session_id,
                            event.sequence,
                            &event.kind,
                            |producer_plugin_id,
                             schema,
                             schema_version,
                             reference_key,
                             content_type| {
                                presentation.is_some_and(|presentation| {
                                    presentation.accepts_artifact_reference(
                                        producer_plugin_id,
                                        schema,
                                        schema_version,
                                        reference_key,
                                        content_type,
                                    )
                                })
                            },
                        );
                    }
                }
            }
            if frontend.is_some() {
                session_flow::complete_switch_session_state(chat, session_id, *result);
                if successful && let Some(parent) = frontend.as_deref_mut() {
                    let follow_ups = [
                        TuiEffect::LoadSessionStatus { session_id },
                        TuiEffect::ListPermissions,
                        TuiEffect::LoadChildActivity {
                            session_id,
                            after: None,
                            generation: 0,
                        },
                        TuiEffect::LoadSessionChildren {
                            parent_id: session_id,
                            after: None,
                            generation: 0,
                        },
                    ];
                    for effect in follow_ups {
                        if !transfer_frontend_follow_up(chat, parent, effect) {
                            break;
                        }
                    }
                }
            } else {
                session_flow::complete_switch_session(chat, session_id, *result);
            }
            draft_autosave.reset_for_session_change();
            if let Some((imported, notice)) = loop_state.import_notice.take()
                && successful
                && imported == session_id
            {
                chat.app.push_ephemeral_system_plain(notice);
            }
            if !successful {
                // It was meant for the conversation that did not open, not for the one shown now.
                loop_state.typed_ahead.do_not_send();
                return;
            }
            if frontend.is_none() {
                chat.replace_effect(TuiEffect::LoadChildActivity {
                    session_id,
                    after: None,
                    generation: 0,
                });
                chat.replace_effect(TuiEffect::LoadSessionChildren {
                    parent_id: session_id,
                    after: None,
                    generation: 0,
                });
            }
            loop_state.interactive_surface = None;
            loop_state.interactive_surface_queue.clear();
        }
        TuiEffectResult::ConfigLoaded {
            config,
            theme_selection,
            profile_selection,
            streaming_presentation,
            contrast_overrides,
        } => {
            apply_config_result(
                settings,
                chat,
                loop_state,
                *config,
                SavedChoices {
                    theme: theme_selection,
                    profile: profile_selection,
                    contrast: contrast_overrides,
                },
                streaming_presentation,
            );
        }
        TuiEffectResult::ThemeContrastPersisted { themes, result } => match result {
            Ok(path) => chat.app.set_status(format!(
                "contrast for {} saved to user state at {}",
                themes.join(", "),
                bcode_plugin_sdk::path::display_from_current_dir(&path)
            )),
            Err(error) => chat
                .app
                .set_status(format!("contrast could not be saved: {error}")),
        },
        TuiEffectResult::ProfileSelectionPersisted { name, result } => match result {
            Ok(path) => {
                let path = bcode_plugin_sdk::path::display_from_current_dir(&path);
                if let Some(name) = name {
                    let name = if name == NO_PROFILE {
                        "theme default"
                    } else {
                        &name
                    };
                    chat.app
                        .set_status(format!("profile {name} saved to user state at {path}"));
                } else {
                    // Gone at once, also when the configuration cannot be loaded; a configured
                    // profile returns with the reload.
                    let _ = chat.app.apply_profile(None);
                    chat.app.set_status(format!(
                        "saved profile cleared from {path}; reloading configuration…"
                    ));
                    chat.replace_effect(TuiEffect::LoadConfig);
                }
            }
            Err(error) => chat
                .app
                .set_status(format!("profile could not be saved: {error}")),
        },
        TuiEffectResult::ThemeSelectionPersisted { name, result } => {
            match result {
                Ok(path) => {
                    if let Some(name) = name {
                        if chat.app.apply_theme(&name) {
                            chat.app.set_status(format!(
                                "theme {name} saved to user state at {}",
                                bcode_plugin_sdk::path::display_from_current_dir(&path)
                            ));
                        } else {
                            chat.app.cancel_theme_preview();
                            chat.app.set_status(format!(
                                "theme {name} saved, but is not available in this repository"
                            ));
                        }
                    } else {
                        chat.app.set_status(format!(
                            "theme override cleared from {}; reloading configuration…",
                            bcode_plugin_sdk::path::display_from_current_dir(&path)
                        ));
                        chat.replace_effect(TuiEffect::LoadConfig);
                    }
                }
                Err(error) => {
                    chat.app.cancel_theme_preview();
                    let action = name.as_deref().unwrap_or("configured default");
                    chat.app
                        .set_status(format!("could not save theme {action}: {error}"));
                }
            }
            // A combined appearance apply saves the profile only after the
            // theme write finished, so both land in user state.
            if let Some(pending) = loop_state.pending_profile_persist.take() {
                chat.replace_effect(TuiEffect::PersistProfileSelection {
                    name: pending.profile,
                });
            }
        }
        TuiEffectResult::PresentationRulesPersisted { rules, result } => {
            chat.app.finish_default_rules(&rules, result);
        }
        TuiEffectResult::StreamingPresentationPersisted { policy, result } => match result {
            Ok(path) => {
                loop_state.streaming_presentation_override = policy;
                let effective = bcode_config::effective_streaming_presentation(
                    &loop_state.declarative_streaming_policy,
                    policy.as_ref(),
                );
                let _ = chat
                    .app
                    .apply_streaming_presentation_policy(effective.policy());
                let action = if policy.is_some() {
                    "streaming presentation saved"
                } else {
                    "streaming presentation override cleared"
                };
                chat.app.set_status(format!(
                    "{action} in {}",
                    bcode_plugin_sdk::path::display_from_current_dir(&path)
                ));
            }
            Err(error) => chat
                .app
                .set_status(format!("could not update streaming presentation: {error}")),
        },
        TuiEffectResult::AuthSecurityReconciled { status } => {
            apply_auth_security_result(chat, status);
        }
        TuiEffectResult::DraftStatusLoaded {
            daemon_connected: _,
            model,
            composer_draft,
            error,
        } => {
            let read = chat.app.reads_stored_draft();
            apply_draft_status_result(chat, model, composer_draft, error);
            if read {
                draft_autosave.mark_dirty_now();
            }
        }
        TuiEffectResult::SessionStatusLoaded {
            daemon_connected: _,
            session_id,
            hydration,
        } => {
            apply_session_status_result(chat, loop_state, session_id, *hydration);
        }
        TuiEffectResult::QueueRecovery {
            session_id,
            generation,
            result,
        } => {
            if chat.viewing_session_id() == Some(session_id)
                && chat.app.queue_recovery.generation == generation
            {
                match *result {
                    Ok((outcome, status)) => {
                        chat.app
                            .apply_queue_recovery_result(generation, outcome, status);
                    }
                    Err(error) => {
                        report_nonfatal_client_error(chat, "Queue recovery unavailable", &error);
                    }
                }
            }
        }
        TuiEffectResult::SessionModelStatusLoaded { session_id, result } => {
            if chat.viewing_session_id() == Some(session_id) {
                match result {
                    Ok(status)
                        if status
                            .requested_model_id
                            .as_deref()
                            .or(status.model_id.as_deref())
                            == chat.app.selected_model_id() =>
                    {
                        chat.app.apply_model_status(status);
                    }
                    Ok(_stale) => {}
                    Err(error) => report_nonfatal_client_error(
                        chat,
                        "model metadata refresh unavailable",
                        &error,
                    ),
                }
            }
        }
        TuiEffectResult::InboxSummaryLoaded { result } => {
            let _changed = chat.app.absorb_inbox_summary(result);
        }
        TuiEffectResult::PluginStatusLoaded {
            session_id,
            plugin_status,
            error,
        } => {
            if chat.viewing_session_id() == Some(session_id) {
                chat.app.set_plugin_status(plugin_status);
                if let Some(error) = error {
                    chat.app
                        .set_status(format!("Plugin status unavailable: {error}"));
                }
            }
        }
        TuiEffectResult::AgentCatalogLoaded { agents } => {
            apply_agent_catalog_result(chat, agents);
        }
        TuiEffectResult::PermissionList { result } => {
            apply_permission_list_result(chat, loop_state, result);
        }
        TuiEffectResult::SaveDraft { text, result } => {
            apply_save_draft_result(chat, draft_autosave, text, result);
        }
        TuiEffectResult::SlashPaletteLoaded {
            query,
            palette,
            generation,
        } => {
            apply_slash_palette_result(chat, loop_state, &query, palette, generation);
        }
        TuiEffectResult::CommandPaletteLoaded { result } => {
            if loop_state.palette.is_some() {
                match result {
                    Ok(contributions) => {
                        loop_state.palette = Some(BmuxCommandPalette::with_command_contributions(
                            contributions,
                        ));
                    }
                    Err(error) => chat.app.set_status(format!(
                        "plugin commands unavailable; using host commands: {error}"
                    )),
                }
            }
        }
        TuiEffectResult::SessionPickerLoaded { result, generation } => {
            loop_state.apply_session_picker_result(generation, result);
        }
        TuiEffectResult::SessionPickerAdded {
            generation,
            addition,
        } => {
            loop_state.add_to_session_picker(generation, addition);
        }
        TuiEffectResult::SessionImported { result } => {
            if let Some(session_id) = loop_state.apply_session_import_result(result) {
                super::session_flow::start_switch_session(
                    chat,
                    session_id,
                    super::history_flow::initial_transcript_window_request(
                        bmux_tui::geometry::Rect::new(0, 0, 80, 24),
                    ),
                );
            }
        }
        TuiEffectResult::SessionRenamed { result } => {
            loop_state.apply_session_mutation_result("renamed", result);
            loop_state.restart_session_picker_subscription(chat);
        }
        TuiEffectResult::SessionDeleted { result } => {
            loop_state.apply_session_mutation_result("deleted", result);
            loop_state.restart_session_picker_subscription(chat);
        }
        TuiEffectResult::SessionsSearched { result } => {
            loop_state.apply_session_search_result(result, &settings.keymap);
        }
        TuiEffectResult::BulkMigrationUpdated { result } => {
            if let Some(picker) = loop_state.session_picker.as_mut() {
                match result {
                    Ok(status) => {
                        picker.set_bulk_migration_operation_id(status.operation_id.clone());
                        picker.set_status(bulk_migration_status_message(&status));
                        if matches!(
                            status.state,
                            bcode_ipc::SessionBulkMigrationState::Running
                                | bcode_ipc::SessionBulkMigrationState::CancellationRequested
                        ) {
                            chat.replace_effect(TuiEffect::WaitBulkMigration {
                                operation_id: status.operation_id,
                                after_revision: status.revision,
                            });
                        }
                    }
                    Err(error) => picker.set_status(format!("Canonical migration failed: {error}")),
                }
            }
        }
        TuiEffectResult::BulkMigrationWaited { result } => {
            if let Some(picker) = loop_state.session_picker.as_mut() {
                match result {
                    Ok(status) => {
                        picker.set_bulk_migration_operation_id(status.operation_id.clone());
                        picker.set_status(bulk_migration_status_message(&status));
                        if matches!(
                            status.state,
                            bcode_ipc::SessionBulkMigrationState::Running
                                | bcode_ipc::SessionBulkMigrationState::CancellationRequested
                        ) {
                            chat.replace_effect(TuiEffect::WaitBulkMigration {
                                operation_id: status.operation_id,
                                after_revision: status.revision,
                            });
                        }
                    }
                    Err(error) => {
                        picker.set_status(format!("Canonical migration wait failed: {error}"));
                    }
                }
            }
        }
        TuiEffectResult::SearchIndexingStarted { result } => {
            if let Some(picker) = loop_state.session_picker.as_mut() {
                match result {
                    Ok(started) => {
                        picker.set_search_backfill_operation_id(started.operation_id.clone());
                        picker.set_status(format!(
                            "Derived search backfill started: {}. Invoke Cancel maintenance to cancel",
                            started.operation_id
                        ));
                        chat.replace_effect(TuiEffect::WaitSearchIndexing {
                            operation_id: started.operation_id,
                            after_revision: 0,
                        });
                    }
                    Err(error) => picker.set_status(format!("Search backfill failed: {error}")),
                }
            }
        }
        TuiEffectResult::SearchIndexingUpdated { result }
        | TuiEffectResult::SearchIndexingWaited { result } => {
            if let Some(picker) = loop_state.session_picker.as_mut() {
                match result {
                    Ok(status) => {
                        picker.set_search_backfill_operation_id(status.operation_id.clone());
                        picker.set_status(search_backfill_status_message(&status));
                        if matches!(
                            status.state,
                            bcode_session_search::SessionSearchBackfillOperationState::Running
                                | bcode_session_search::SessionSearchBackfillOperationState::CancellationRequested
                        ) {
                            chat.replace_effect(TuiEffect::WaitSearchIndexing {
                                operation_id: status.operation_id,
                                after_revision: status.revision,
                            });
                        }
                    }
                    Err(error) => {
                        picker.set_status(format!("Search backfill action failed: {error}"));
                    }
                }
            }
        }
        TuiEffectResult::SlashCommandExecuted { message, result } => {
            loop_state.command_running = false;
            match result {
                Ok(outcome) => {
                    apply_root_slash_command_outcome(settings, chat, loop_state, &message, outcome);
                }
                Err(error) => {
                    chat.app.restore_pending_submission(&message);
                    report_nonfatal_client_error(chat, "Slash command failed", &error);
                }
            }
        }
        TuiEffectResult::PluginSurfaceOpened { plugin_id, result } => match result {
            Ok(surface) => {
                loop_state.queue_root_plugin_surface_over_session(
                    plugin_id,
                    surface,
                    chat.viewing_session_id(),
                );
                chat.app.set_status("plugin surface opened".to_owned());
            }
            Err(error) => report_nonfatal_tui_error(chat, "Plugin surface unavailable", &error),
        },
        TuiEffectResult::ExternalConnectionsAnnounced { result } => {
            // Optional hint: discovery failures are not worth interrupting the user for.
            if let Ok(applications) = result
                && let Some(message) = external_connection_notice(&applications)
            {
                chat.app.push_ephemeral_system_plain(message);
            }
        }
        TuiEffectResult::AuthPoolPickerLoaded { session_id, result } => match result {
            _ if chat.attached_session_id() != Some(session_id) => {}
            Ok(snapshot) => {
                loop_state.auth_pool_picker =
                    Some(super::auth_pool_picker::AuthPoolPickerApp::new(snapshot));
                chat.app
                    .set_status("Choose an account; model stays unchanged".to_owned());
            }
            Err(error) => report_nonfatal_client_error(chat, "Accounts unavailable", &error),
        },
        TuiEffectResult::AuthPoolPreferenceSet { session_id, result } => match result {
            _ if chat.attached_session_id() != Some(session_id) => {}
            Ok(snapshot) => {
                let picker = super::auth_pool_picker::AuthPoolPickerApp::new(snapshot);
                chat.app.set_status(format!(
                    "This session: {} · New sessions: {} · model unchanged",
                    picker.route_label(&picker.snapshot.session_route),
                    picker.route_label(&picker.snapshot.new_session_route)
                ));
                loop_state.auth_pool_picker = Some(picker);
            }
            Err(error) => {
                if let Some(picker) = loop_state.auth_pool_picker.as_mut() {
                    picker.submitting = false;
                }
                report_nonfatal_client_error(chat, "Account update failed", &error);
            }
        },
        TuiEffectResult::SkillPickerLoaded { result } => match result {
            Ok(skills) if skills.skills.is_empty() => {
                chat.app.set_status("no skills available".to_owned());
                chat.append_durable_presentation_note(
                    "bcode.host",
                    "No skills are available.".to_owned(),
                    bcode_command::CommandTextFormat::PlainText,
                );
            }
            Ok(skills) => {
                loop_state.skill_picker =
                    Some(super::skill_picker::SkillPickerApp::new(skills.skills));
                chat.app.set_status("select a skill".to_owned());
            }
            Err(error) => report_nonfatal_client_error(chat, "Skills unavailable", &error),
        },
        TuiEffectResult::SkillDescribed { skill_id, result } => match result {
            Ok(manifest) => {
                chat.append_durable_presentation_note(
                    "bcode.host",
                    super::skill_flow::format_skill_manifest_markdown(&manifest),
                    bcode_command::CommandTextFormat::Markdown,
                );
                chat.app.set_status(format!("shown skill {skill_id}"));
            }
            Err(error) => report_nonfatal_client_error(chat, "Skill details unavailable", &error),
        },
        TuiEffectResult::BackgroundJobsLoaded { request, result } => {
            if let Some(dialog) = &mut loop_state.jobs_dialog {
                let _current = dialog.accept(&request, result, Instant::now());
            }
        }
        TuiEffectResult::BackgroundJobStopped {
            session_id,
            job,
            result,
        } => {
            // The status says it too, since the view may have been closed meanwhile.
            chat.app
                .set_status(loop_state.jobs_dialog_of(session_id).map_or_else(
                    || super::jobs_dialog::stop_text(&job, &result),
                    |dialog| dialog.accept_stop(&job, &result, Instant::now()),
                ));
        }
        TuiEffectResult::BackgroundJobLeftRunning {
            session_id,
            job,
            result,
        } => {
            chat.app
                .set_status(loop_state.jobs_dialog_of(session_id).map_or_else(
                    || super::jobs_dialog::leave_text(&job, &result),
                    |dialog| dialog.accept_leave(&job, &result, Instant::now()),
                ));
        }
        TuiEffectResult::MilestonesLoaded { request, result } => {
            if loop_state.milestone_requests.accept(
                request,
                chat.viewing_session_id(),
                loop_state.timeline_dialog.as_mut(),
            ) {
                match result {
                    Ok(page) => {
                        let truncated = page.next_after_sequence.is_some();
                        if let Some(dialog) = loop_state.timeline_dialog.as_mut() {
                            dialog.replace_milestone_page(&page);
                        }
                        chat.app.set_status(
                            if truncated {
                                "milestones: more pages available"
                            } else {
                                "milestones: final page"
                            }
                            .to_owned(),
                        );
                    }
                    Err(error) => report_nonfatal_tui_error(
                        chat,
                        "milestones unavailable",
                        &TuiError::from(error),
                    ),
                }
            }
        }
        TuiEffectResult::InputHistoryLoaded {
            session_id,
            before,
            result,
        } => {
            if chat.app.session_id() == Some(session_id)
                && chat.app.awaits_older_input_history(before)
            {
                let dialog = loop_state
                    .timeline_dialog
                    .as_mut()
                    .filter(|dialog| dialog.has_older_prompts());
                match result {
                    Ok(page) => {
                        chat.app.add_older_input_history(page);
                        if let Some(dialog) = dialog {
                            let first = dialog.first_sequence().unwrap_or(u64::MAX);
                            dialog.add_older_prompts(
                                chat.app.timeline_entries_before(first),
                                chat.app.has_older_input_history(),
                            );
                        }
                    }
                    Err(error) => {
                        // A page that was only loaded ahead is asked for again when it is needed.
                        if chat.app.fail_older_input_history() || dialog.is_some() {
                            report_nonfatal_client_error(
                                chat,
                                "Older input history unavailable",
                                &error,
                            );
                        }
                    }
                }
            }
        }
        TuiEffectResult::ThinkingDialogLoaded { focus, result } => match result {
            Ok(mut status) => {
                if let Some(pending_effort) = chat.app.pending_reasoning_effort() {
                    status.reasoning_effort = Some(pending_effort.to_owned());
                }
                chat.app.apply_model_status(status.clone());
                loop_state.thinking_dialog =
                    Some(super::thinking_dialog::ThinkingDialogState::new_focused(
                        chat.app.reasoning_visible(),
                        chat.app.reasoning_display_mode(),
                        &status,
                        focus,
                    ));
                chat.app
                    .set_status("reasoning output settings: enter apply, esc cancel".to_owned());
            }
            Err(error) => {
                report_nonfatal_client_error(chat, "Reasoning output settings unavailable", &error);
            }
        },
        TuiEffectResult::PluginCommandInvoked { plugin_id, result } => match result {
            Ok(response) => {
                let PluginCommandPresentation {
                    status,
                    failure_notice,
                    effects,
                } = plugin_command_presentation(response);
                if let Some(notice) = failure_notice {
                    chat.app.push_ephemeral_system_plain(notice);
                }
                if let Some(status) = status {
                    chat.app.set_status(status);
                }
                for effect in effects {
                    match effect {
                        bcode_command::CommandEffect::OpenXray { session_id } => {
                            let session_id = bcode_command::session_id(session_id);
                            if chat.attached_session_id() == Some(session_id) {
                                let request = loop_state.xray_inspectors.request(session_id);
                                chat.queue_latest_effect(TuiEffect::OpenXray { request });
                                chat.app.set_status("opening X-ray…".to_owned());
                            } else {
                                chat.app.set_status(
                                    "X-ray target is not the current session".to_owned(),
                                );
                            }
                        }
                        bcode_command::CommandEffect::Status { message } => {
                            chat.app.set_status(message);
                        }
                        bcode_command::CommandEffect::CopyText { text } => {
                            let status = match super::markdown_activation::copy_text(&text) {
                                Ok(()) => "copied to clipboard".to_owned(),
                                Err(error) => format!("copy failed: {error}"),
                            };
                            chat.app.set_status(status);
                        }
                        bcode_command::CommandEffect::AppendText { text, format } => {
                            if let Some(parent) = frontend.as_deref_mut() {
                                if !chat.append_frontend_presentation_note(
                                    plugin_id.clone(),
                                    text,
                                    format,
                                    parent,
                                ) {
                                    chat.app.set_status(
                                        "frontend note admission failed; recovery required"
                                            .to_owned(),
                                    );
                                }
                            } else {
                                chat.append_durable_presentation_note(
                                    plugin_id.clone(),
                                    text,
                                    format,
                                );
                            }
                        }
                        bcode_command::CommandEffect::ToggleSurface { surface_id } => chat
                            .app
                            .set_status(format!("surface toggle requested: {surface_id}")),
                        bcode_command::CommandEffect::OpenSession { session_id, focus } => {
                            let session_id = bcode_command::session_id(session_id);
                            if let Some(parent) = frontend.as_deref_mut() {
                                if super::session_flow::managed_navigation_intercepted(
                                    chat,
                                    Some(session_id),
                                ) {
                                    // Managed navigation applied the request synchronously;
                                    // no follow-up is reserved on the original completion.
                                    continue;
                                }
                                let request =
                                    super::session_flow::initial_transcript_window_request(
                                        bmux_tui::geometry::Rect::new(0, 0, 80, 24),
                                    );
                                if transfer_frontend_follow_up(
                                    chat,
                                    parent,
                                    TuiEffect::OpenSession {
                                        session_id,
                                        initial_window_request: request,
                                        event_sender: chat.event_sender.clone(),
                                        allow_daemon_start: true,
                                    },
                                ) {
                                    super::session_flow::prepare_switch_session(
                                        chat, session_id, None,
                                    );
                                    if focus == bcode_command::SessionOpenFocus::Composer {
                                        chat.app.set_status(
                                            "session opening with composer focus".to_owned(),
                                        );
                                    }
                                } else {
                                    chat.app.set_status(
                                        "frontend navigation admission failed; recovery required"
                                            .to_owned(),
                                    );
                                }
                                continue;
                            }
                            super::session_flow::start_switch_session(
                                chat,
                                session_id,
                                super::session_flow::initial_transcript_window_request(
                                    bmux_tui::geometry::Rect::new(0, 0, 80, 24),
                                ),
                            );
                            if focus == bcode_command::SessionOpenFocus::Composer {
                                chat.app
                                    .set_status("session opened; composer ready".to_owned());
                            }
                        }
                        bcode_command::CommandEffect::OpenPluginSurface {
                            surface_kind,
                            instance_id,
                            options,
                        } => {
                            {
                                let effect = TuiEffect::OpenPluginSurface {
                                    presentation: chat.app.shared_plugin_presentation(),
                                    plugin_id: plugin_id.clone(),
                                    surface_kind,
                                    instance_id,
                                    options,
                                    working_directory: chat.app.working_directory().map_or_else(
                                        || settings.launch_working_directory().to_path_buf(),
                                        std::path::Path::to_path_buf,
                                    ),
                                    session_id: chat.attached_session_id(),
                                };
                                if let Some(parent) = frontend.as_deref_mut() {
                                    transfer_frontend_follow_up(chat, parent, effect);
                                } else {
                                    chat.replace_effect(effect);
                                }
                            }
                            chat.app.set_status("opening plugin surface…".to_owned());
                        }
                    }
                }
            }
            Err(error) => report_nonfatal_tui_error(chat, "Plugin command outcome", &error),
        },
        TuiEffectResult::SubmitMessage {
            submission_id,
            message,
            result,
        } => {
            if let Err(error) = &*result
                && keep_refused_message(chat, loop_state, &submission_id, &message, error)
            {
                return;
            }
            apply_submit_message_result(chat, &submission_id, &message, *result);
        }
        TuiEffectResult::SkillAction {
            action,
            skill_id,
            result,
        } => {
            apply_skill_action_result(chat, action, &skill_id, *result);
        }
        TuiEffectResult::SetSessionModel {
            effort,
            session_id,
            provider_plugin_id,
            model_id,
            result,
        } => {
            if result.is_ok() {
                if chat.viewing_session_id() == Some(session_id) && chat.app.agent_is_gone() {
                    chat.app.clear_agent_start();
                    loop_state.model_chosen_for = Some(session_id);
                }
                super::model_switcher_host::model_set(chat, session_id, effort);
            }
            apply_set_session_model_result(
                chat,
                session_id,
                provider_plugin_id.as_ref(),
                &model_id,
                result,
            );
        }
        TuiEffectResult::PermissionMode {
            session_id,
            set,
            result,
        } => super::permission_bypass::apply_result(
            &mut loop_state.bypass,
            chat,
            settings,
            session_id,
            set,
            result,
        ),
        TuiEffectResult::SetSessionReasoning {
            session_id,
            effort,
            effort_generation,
            status,
            result,
        } => {
            apply_set_session_reasoning_result(
                chat,
                session_id,
                effort,
                effort_generation,
                status,
                result,
            );
        }
        TuiEffectResult::AppendPresentationNote { result, .. } => {
            if let Err(error) = result {
                daemon_issue::report_client_issue(
                    &mut chat.app,
                    "presentation note persistence failed",
                    &error,
                );
            }
        }
        TuiEffectResult::CompactContext { session_id, result } => {
            apply_compact_context_result(chat, session_id, result);
        }
        TuiEffectResult::AttachWorktree { path, result } => {
            loop_state.apply_working_directory_dialog_result(&result);
            apply_attach_worktree_result(chat, &path, result);
        }
        TuiEffectResult::CreateWorktree { origin, result } => {
            apply_create_worktree_result(chat, origin, result);
        }
        TuiEffectResult::CancelRuntimeWork { work_id, result } => {
            apply_cancel_runtime_work_result(chat, &work_id, result);
        }
        TuiEffectResult::CancelTurn { session_id, result } => {
            if chat.app.managed_execution_session() == Some(session_id) {
                match result {
                    Ok(false) => {
                        (chat.app).set_status(crate::effects::WAITS_NO_LONGER.into());
                    }
                    Ok(true) => chat.app.set_status(
                        "Stop requested; this does not confirm the agent stopped".into(),
                    ),
                    Err(error) => {
                        report_nonfatal_client_error(chat, "Native interruption failed", &error);
                    }
                }
            } else {
                apply_cancel_turn_result(chat, loop_state, session_id, result);
            }
        }
        TuiEffectResult::PermissionResolved {
            permission_id,
            approved,
            remember,
            apply_to_batch,
            result,
        } => {
            apply_permission_resolution_result(
                chat,
                loop_state,
                &permission_id,
                approved,
                remember,
                apply_to_batch,
                result,
            );
        }
        TuiEffectResult::ManagedInteractionResponded {
            generation,
            request_id,
            response_id,
            result,
        } => super::managed_flow::apply_response_result(
            chat,
            loop_state,
            &(generation, request_id),
            &response_id,
            &result,
        ),
        TuiEffectResult::ManagedSessionConfigured {
            mutation_id,
            setting,
            result,
        } => super::managed_flow::apply_configure_result(
            chat,
            loop_state,
            &mutation_id,
            &setting,
            &result,
        ),
        TuiEffectResult::ManagedQueueLoaded {
            withdrawal,
            result,
            limit_wait,
        } => {
            if let LimitWaitRead::Known(read) = limit_wait {
                let (limit_wait, sign_in) = *read;
                chat.app.set_limit_wait(limit_wait);
                chat.app.set_sign_in(sign_in);
            }
            super::managed_flow::apply_queue_result(chat, withdrawal, result);
        }
        TuiEffectResult::ManagedSessionDetected {
            session_id,
            binding,
        } => {
            loop_state.managed_open = Some(ManagedOpenRequest {
                session_id,
                instance_id: binding.instance.instance_id.clone(),
                generation: binding.target.generation(),
                // Nothing written meanwhile: the session keeps its own draft.
                draft: Some(chat.app.composer().text().to_owned())
                    .filter(|draft| !draft.is_empty()),
            });
            chat.app
                .set_status("Opening the managed conversation…".to_owned());
        }
    }
}

pub fn apply_config_result(
    settings: &mut TuiRuntimeSettings,
    chat: &mut ActiveChat,
    loop_state: &mut ChatLoopState,
    config: Result<bcode_config::BcodeConfig, String>,
    saved: SavedChoices,
    streaming_presentation: Result<Option<bcode_config::StreamingPresentationOverride>, String>,
) {
    match config {
        Ok(config) => {
            let previous_interactions = chat.app.tui_config().interactions;
            settings.apply_tui_config(&config.tui);
            if let Some(error) = settings.keymap().error() {
                chat.app
                    .set_status(format!("keymap configuration invalid: {error}"));
            }
            settings.set_completion_settings(config.presentation.completion);
            settings.set_permissions(config.permissions);
            loop_state.set_slash_palette_settings(settings.completion_settings());
            loop_state.invalidate_slash_palette_discovery();
            loop_state.refresh_slash_palette(chat);
            settings.set_metrics_enabled(config.metrics.enabled);
            if let Some(telemetry) = &mut loop_state.telemetry {
                telemetry.set_enabled(config.metrics.enabled);
            }
            let default_plugin_ids =
                bcode_plugin::static_bundled_default_plugin_ids(settings.static_plugins())
                    .unwrap_or_default();
            let selection = bcode_config::plugin_selection_with_default_plugin_ids(
                &config,
                &default_plugin_ids,
            );
            match super::plugin_tui::load_default_presentation_with_static_bundled(
                &selection,
                config.tui.visual_adapters.clone(),
                settings.static_plugins(),
            ) {
                Ok(presentation) => {
                    settings
                        .keymap
                        .integrate_contributors(presentation.keymap_actions());
                    if let Some(error) = settings.keymap.error() {
                        chat.app
                            .set_status(format!("plugin keymap unavailable: {error}"));
                    }
                    chat.app.set_plugin_presentation(Arc::new(presentation));
                    if let Some(stream) = &mut loop_state.artifact_stream {
                        stream.restart();
                    }
                }
                Err(error) => {
                    settings.keymap.integrate_contributors(Err(
                        bcode_plugin_sdk::tui::keymap::KeymapError(error.to_string()),
                    ));
                    chat.app
                        .set_status(format!("plugin presentation unavailable: {error}"));
                }
            }
            chat.app
                .set_effective_keymap(settings.keymap.shared_registry());
            settings.announce_configuration_notices(chat);
            if let Err(error) = chat.app.apply_plugin_presentation_config(&config) {
                chat.app.set_status(format!(
                    "plugin presentation configuration unavailable: {error}"
                ));
            }
            chat.app.apply_tui_config(config.tui.clone());
            chat.app
                .apply_configured_structure_rules(config.presentation.rules.clone());
            chat.app.apply_page_config(config.page.clone());
            chat.app.apply_notifications_config(config.notifications);
            if previous_interactions.placement != config.tui.interactions.placement {
                loop_state.pinned_interaction_viewport = None;
                loop_state.interactive_surface_geometry = None;
            }
            apply_saved_appearance(chat, saved.theme, saved.profile, saved.contrast);
            if let Some(surface) = loop_state.interactive_surface.as_mut() {
                surface.update_keymap(&settings.keymap);
            }
            loop_state.declarative_streaming_policy = config.presentation.streaming;
            apply_streaming_config(chat, loop_state, streaming_presentation);
            if !chat.app.external_agent_only() {
                chat.replace_effect(TuiEffect::ReconcileAuthSecurity {
                    config: Box::new(config),
                });
            }
            if chat.viewing_session_id().is_none() {
                chat.replace_effect(TuiEffect::LoadDraftStatus {
                    model: !chat.app.external_agent_only(),
                    launch_working_directory: settings.launch_working_directory().to_path_buf(),
                });
            }
        }
        Err(error) => chat.app.set_status(format!("Config unavailable: {error}")),
    }
}

/// Show the contrast the picker's selected palette presents (the configured theme when the
/// catalog lists none).
fn show_palette_contrast(
    picker: &mut super::appearance_picker::AppearancePickerState,
    app: &super::app::BmuxApp,
) {
    let palette = picker
        .selected_palette()
        .map_or_else(|| app.tui_config().theme.name.clone(), str::to_owned);
    picker
        .contrast_mut()
        .show(app.theme_contrast_settings(&palette));
}

/// Interactive choices loaded from user state with a configuration reload.
pub struct SavedChoices {
    /// Saved theme.
    pub theme: Result<Option<String>, String>,
    /// Saved profile.
    pub profile: Result<Option<String>, String>,
    /// Saved per-theme contrast values.
    pub contrast: Result<
        std::collections::BTreeMap<String, bcode_tui_theme::adjustment::ContrastOverride>,
        String,
    >,
}

/// Apply the theme, profile and per-theme contrast saved in user state over the configured
/// ones, theme first (a profile layers over the theme). An unavailable saved choice keeps the
/// configured one and says so.
pub fn apply_saved_appearance(
    chat: &mut ActiveChat,
    theme_selection: Result<Option<String>, String>,
    profile_selection: Result<Option<String>, String>,
    contrast: Result<
        std::collections::BTreeMap<String, bcode_tui_theme::adjustment::ContrastOverride>,
        String,
    >,
) {
    match contrast {
        Ok(contrast) => chat.app.apply_saved_contrast(&contrast),
        Err(error) => chat
            .app
            .set_status(format!("TUI contrast state unavailable: {error}")),
    }
    let saved = bcode_tui_theme::appearance::SavedAppearance {
        theme: theme_selection.as_ref().ok().cloned().flatten(),
        profile: profile_selection.as_ref().ok().cloned().flatten(),
    };
    for notice in chat.app.apply_saved_appearance(&saved) {
        chat.app.set_status(notice.to_string());
    }
    if let Err(error) = theme_selection {
        chat.app
            .set_status(format!("TUI state unavailable: {error}"));
    }
    if let Err(error) = profile_selection {
        chat.app
            .set_status(format!("TUI profile state unavailable: {error}"));
    }
}

fn apply_streaming_config(
    chat: &mut ActiveChat,
    loop_state: &mut ChatLoopState,
    streaming_presentation: Result<Option<bcode_config::StreamingPresentationOverride>, String>,
) {
    match streaming_presentation {
        Ok(streaming_override) => {
            let effective = bcode_config::effective_streaming_presentation(
                &loop_state.declarative_streaming_policy,
                streaming_override.as_ref(),
            );
            loop_state.streaming_presentation_override = streaming_override;
            let _ = chat
                .app
                .apply_streaming_presentation_policy(effective.policy());
        }
        Err(error) => {
            loop_state.streaming_presentation_override = None;
            let _ = chat.app.apply_streaming_presentation_policy(
                loop_state.declarative_streaming_policy.policy(),
            );
            chat.app
                .set_status(format!("TUI streaming state unavailable: {error}"));
        }
    }
}

fn apply_auth_security_result(chat: &mut ActiveChat, status: Option<String>) {
    if let Some(status) = status {
        chat.app.set_status(status);
    }
}

/// The stored `draft` was read: `app` shows it, unless something was written there meanwhile.
fn restore_stored_draft(app: &mut super::app::BmuxApp, draft: Option<String>) {
    let accepted = app.accepts_stored_draft();
    if let Some(draft) = draft
        && accepted
        && app.composer().is_empty()
    {
        app.replace_composer_with(&draft);
        app.set_status("Draft restored".to_owned());
    }
}

fn apply_draft_status_result(
    chat: &mut ActiveChat,
    model: Option<bcode_model::SessionModelStatus>,
    composer_draft: Option<String>,
    error: Option<String>,
) {
    // If another conversation is just being opened, the one without a session comes back when that
    // fails, and then it needs its draft.
    if chat.viewing_session_id().is_some() {
        if let Some((session_flow::ChatSessionAttachment::Draft, parked)) = chat.app.parked_view() {
            restore_stored_draft(parked, composer_draft);
        }
        return;
    }
    restore_stored_draft(&mut chat.app, composer_draft);
    if let Some(error) = error {
        chat.app
            .set_status(format!("Draft status unavailable: {error}"));
    }
    if let Some(model) = model {
        chat.app.apply_model_status(model);
    }
}

fn apply_session_status_result(
    chat: &mut ActiveChat,
    loop_state: &mut ChatLoopState,
    session_id: bcode_session_models::SessionId,
    hydration: super::effects::SessionStatusHydration,
) {
    let super::effects::SessionStatusHydration {
        model,
        active_skills,
        runtime_work,
        interactions,
        plugin_status,
        external_agent,
        error,
    } = hydration;
    if chat.viewing_session_id() != Some(session_id) {
        return;
    }
    if let Some(standing) = external_agent {
        use super::effects::ExternalAgentStanding as Standing;
        loop_state.without_external_agent = (standing == Standing::None).then_some(session_id);
        loop_state.starting_external_agent = (standing == Standing::Starting).then_some(session_id);
    }
    chat.app.set_plugin_status(plugin_status);
    let model_text = model.as_ref().map_or_else(
        || "model unknown".to_owned(),
        |status| {
            let provider = status.provider_plugin_id.as_deref().unwrap_or("auto");
            let model = status.model_id.as_deref().unwrap_or("default");
            format!("{provider}/{model}")
        },
    );
    if let Some(model) = model {
        chat.app.apply_model_status(model);
    }
    if let Some(skills) = active_skills {
        chat.app.set_active_skills(&skills);
    }
    if let Some(work) = runtime_work {
        chat.app.apply_runtime_work_snapshots(&work);
    }
    if let Some(interactions) = interactions {
        reconcile_interactive_surfaces(loop_state, chat.app.plugin_presentation(), &interactions);
        chat.app.set_pending_interactions(interactions);
    }
    let skill_count = chat.app.active_skill_count();
    if let Some(error) = error {
        chat.app
            .set_status(format!("Session status unavailable: {error}"));
        return;
    }
    // A managed conversation's model belongs to its native executor (shown in the header);
    // Bcode's provider model and skills do not apply to it.
    if chat.app.managed_execution_session().is_none() {
        chat.app
            .set_status(format!("model: {model_text}; active skills: {skill_count}"));
    }
}

fn apply_agent_catalog_result(
    chat: &mut ActiveChat,
    agents: Result<session_flow::AgentCatalog, String>,
) {
    match agents {
        Ok(agents) => {
            chat.app.set_agent_metadata_hydrated(true);
            chat.agents = agents;
            chat.agents.refresh_app_agent_metadata(&mut chat.app);
        }
        Err(error) => {
            chat.app
                .set_status(format!("Agent metadata unavailable: {error}"));
        }
    }
}

fn permission_summary_view(
    permission: bcode_ipc::PermissionSummary,
) -> bcode_session_view_models::PermissionView {
    let title = Some(format!("Permission requested: {}", permission.tool_name));
    let detail = permission.policy_reason.clone();
    bcode_session_view_models::PermissionView {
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
    }
}

fn batch_remaining_for(
    permission: &bcode_session_view_models::PermissionView,
    permissions: &[bcode_session_view_models::PermissionView],
) -> Option<usize> {
    let batch = permission.batch.as_ref()?;
    let count = permissions
        .iter()
        .filter(|candidate| {
            candidate
                .batch
                .as_ref()
                .is_some_and(|candidate_batch| candidate_batch.batch_id == batch.batch_id)
        })
        .count();
    Some(count.max(1))
}

fn reconcile_permission_dialog(
    dialog: &mut Option<PermissionDialogState>,
    permissions: &[bcode_session_view_models::PermissionView],
) {
    if dialog.as_ref().is_some_and(|dialog| {
        !permissions
            .iter()
            .any(|permission| permission.permission_id == dialog.permission_id())
    }) {
        *dialog = None;
    }
    if let Some(existing) = dialog.as_mut() {
        let remaining = batch_remaining_for(existing.permission(), permissions);
        existing.set_batch_remaining(remaining);
    } else if let Some(permission) = permissions.first().cloned() {
        let remaining = batch_remaining_for(&permission, permissions);
        let next = match remaining {
            Some(count) => PermissionDialogState::new(permission).with_batch_remaining(count),
            None => PermissionDialogState::new(permission),
        };
        *dialog = Some(next);
    }
}

/// Where a permission routed to the viewed session comes from, for its prompt: the inbox's
/// origin (session, workflow run and step) when it lists the request, else the source session's
/// title when this TUI knows it, else its short id. Presentation only.
fn routed_permission_origin(
    chat: &ActiveChat,
    permission: &bcode_ipc::PermissionSummary,
) -> String {
    if let Some(origin) = chat
        .app
        .attention()
        .permission_origin(&permission.permission_id)
    {
        return origin;
    }
    chat.app
        .known_session_title(permission.session_id)
        .map_or_else(
            || {
                let id = permission.session_id.to_string();
                format!("session {}", id.chars().take(8).collect::<String>())
            },
            |title| format!("session \"{title}\""),
        )
}

fn apply_permission_list_result(
    chat: &mut ActiveChat,
    loop_state: &mut ChatLoopState,
    result: Result<Vec<bcode_ipc::PermissionSummary>, ClientError>,
) {
    match result {
        Ok(permissions) => {
            let viewing = chat.viewing_session_id();
            let active_permissions = permissions
                .iter()
                // The chat presents the native agent's own requests from its session view.
                .filter(|permission| {
                    permission.native_request.is_none()
                        && viewing.is_some_and(|session_id| permission.is_addressed_to(session_id))
                })
                .cloned()
                .map(|permission| {
                    // A request routed here from another session (a sub-agent or a workflow
                    // agent step) says where it comes from; deciding it still resolves it in
                    // that session.
                    let origin = (Some(permission.session_id) != viewing)
                        .then(|| routed_permission_origin(chat, &permission));
                    let mut view = permission_summary_view(permission);
                    if let Some(origin) = origin {
                        view.title = view.title.map(|title| format!("{title} (from {origin})"));
                    }
                    view
                })
                .collect::<Vec<_>>();
            chat.app
                .set_pending_permission_views(active_permissions.clone());
            if chat.app.status() == "Refreshing pending permissions…" {
                chat.app.set_status(if active_permissions.is_empty() {
                    "No pending permissions for this session".to_owned()
                } else {
                    format!("{} pending permission(s)", active_permissions.len())
                });
            }
            reconcile_permission_dialog(&mut loop_state.permission_dialog, &active_permissions);
        }
        Err(error) => report_nonfatal_client_error(chat, "Pending permissions unavailable", &error),
    }
}

fn apply_save_draft_result(
    chat: &mut ActiveChat,
    draft_autosave: &mut DraftAutosave,
    text: String,
    result: Result<(), ClientError>,
) {
    match result {
        Ok(()) => draft_autosave.mark_save_completed(text),
        Err(error) => report_nonfatal_client_error(chat, "Draft autosave unavailable", &error),
    }
}

fn slash_completion_context(chat: &ActiveChat) -> slash_palette::SlashCompletionContext {
    slash_palette::SlashCompletionContext {
        session_id: chat.app.session_id(),
        working_directory: chat
            .app
            .working_directory()
            .map(std::path::Path::to_path_buf),
        provider_plugin_id: chat.app.selected_provider_plugin_id().map(str::to_owned),
        model_id: chat.app.selected_model_id().map(str::to_owned),
    }
}

fn apply_slash_palette_result(
    chat: &ActiveChat,
    loop_state: &mut ChatLoopState,
    query: &str,
    palette: slash_palette::SlashPalette,
    generation: u64,
) {
    if loop_state
        .slash_completion
        .set_context(slash_completion_context(chat))
    {
        loop_state.slash_palette = None;
    }
    let fallback = palette.clone();
    if !loop_state
        .slash_completion
        .accept(generation, query, palette)
    {
        return;
    }
    let current_query = chat.app.composer().text();
    if !current_query.starts_with('/') || loop_state.slash_completion.is_dismissed(current_query) {
        return;
    }
    if let Some(mut palette) = loop_state
        .slash_completion
        .cached(current_query)
        .or_else(|| loop_state.slash_completion.snapshot(current_query))
        .or_else(|| {
            (slash_palette::discovery_scope(query) == slash_palette::discovery_scope(current_query))
                .then(|| {
                    let mut palette = fallback;
                    palette.refilter(current_query, loop_state.slash_completion.settings);
                    palette
                })
        })
    {
        if let Some(previous) = loop_state
            .slash_palette
            .as_ref()
            .and_then(slash_palette::SlashPalette::explicit_selection)
        {
            palette.select_command(previous);
        }
        loop_state.slash_palette = (!palette.is_empty()).then_some(palette);
    }
}

#[allow(clippy::too_many_lines)]
fn apply_root_slash_command_outcome(
    settings: &TuiRuntimeSettings,
    chat: &mut ActiveChat,
    loop_state: &mut ChatLoopState,
    message: &str,
    outcome: super::slash_commands::SlashCommandOutcome,
) {
    use super::slash_commands::SlashCommandOutcome;
    let Some(outcome) = super::managed_flow::intercept_slash_outcome(chat, loop_state, outcome)
    else {
        return;
    };
    match outcome {
        SlashCommandOutcome::ManagedConfigure(_) => chat
            .app
            .set_status("Native settings require a managed conversation".to_owned()),
        SlashCommandOutcome::ManagedComposer {
            expected_native_turn_id,
            retry_submission_id,
        } => {
            // The request would overtake what is being sent, and the placement would apply to that.
            if chat.app.defers_command(Some(message)) {
                return;
            }
            if let Some(identity) = retry_submission_id {
                if !resend_retained_native(chat, &identity, settings.launch_working_directory()) {
                    chat.app.set_status(
                        "No retained native request for this session and submission".into(),
                    );
                    return;
                }
                chat.app.release_submission(
                    &bcode_session_models::SubmissionId(identity),
                    bcode_ipc::PromptPlacement::FollowUp,
                );
                chat.app
                    .set_status("Retrying exact retained native request; no new attempt".into());
            } else {
                chat.app.managed_composer.placement = Some(expected_native_turn_id.map_or(
                    bcode_harness_models::HarnessPlacement::NextTurn,
                    |expected_native_turn_id| bcode_harness_models::HarnessPlacement::Steer {
                        expected_native_turn_id,
                    },
                ));
                chat.app.set_status("Native composer placement selected; ordinary Send uses it. /native composer next or /native composer steer <native-turn>".into());
            }
        }
        SlashCommandOutcome::PresetImport(text) => chat.app.push_ephemeral_system_plain(text),
        SlashCommandOutcome::ImportSearch(text) => {
            chat.app.push_ephemeral_system_plain(text);
            chat.app.set_status("ready".to_owned());
        }
        SlashCommandOutcome::Handled(status) => {
            chat.app.set_status(status);
            if chat.app.waits_for_limit() {
                // `/stop` ends the wait, which no session event tells.
                chat.replace_effect(TuiEffect::LoadManagedQueue);
            }
        }
        SlashCommandOutcome::SystemMarkdown(text) => {
            chat.append_durable_presentation_note(
                "bcode.host",
                text,
                bcode_command::CommandTextFormat::Markdown,
            );
            chat.app.set_status("ready".to_owned());
        }
        SlashCommandOutcome::SystemPlain(text) => {
            chat.append_durable_presentation_note(
                "bcode.host",
                text,
                bcode_command::CommandTextFormat::PlainText,
            );
            chat.app.set_status("ready".to_owned());
        }
        SlashCommandOutcome::SetThinkingDisplay(show) => {
            chat.app.set_reasoning_visible(show);
            chat.app.set_status(if show {
                "reasoning display enabled".to_owned()
            } else {
                "reasoning display hidden".to_owned()
            });
        }
        SlashCommandOutcome::ToggleThinkingDisplay => {
            let show = !chat.app.reasoning_visible();
            chat.app.set_reasoning_visible(show);
            chat.app.set_status(if show {
                "reasoning output shown".to_owned()
            } else {
                "reasoning output hidden".to_owned()
            });
        }
        SlashCommandOutcome::SetThinkingMode(mode) => {
            chat.app.set_reasoning_display_mode(mode);
        }
        SlashCommandOutcome::NewDraftSession => session_flow::switch_to_draft_session(chat),
        SlashCommandOutcome::CancelTurn { session_id } => {
            let expected_submission_id = interrupt_target(chat);
            chat.start_effect(TuiEffect::CancelTurn {
                session_id,
                expected_submission_id,
            });
            chat.app.set_cancelling();
            chat.app.set_status("requesting cancellation…".to_owned());
        }
        SlashCommandOutcome::CancelRuntimeWork {
            session_id,
            work_id,
        } => {
            let work_id = bcode_session_models::WorkId::new(work_id);
            chat.start_effect(TuiEffect::CancelRuntimeWork {
                session_id,
                work_id,
            });
        }
        SlashCommandOutcome::CompactContext { session_id } => {
            chat.start_effect(TuiEffect::CompactContext { session_id });
        }
        SlashCommandOutcome::AttachWorktree { session_id, path } => {
            chat.start_effect(TuiEffect::AttachWorktree { session_id, path });
        }
        SlashCommandOutcome::PickAuthPool => {
            if let Some(session_id) = chat.attached_session_id() {
                chat.start_effect(TuiEffect::LoadAuthPoolPicker { session_id });
            } else {
                chat.app
                    .set_status("Open a session before choosing accounts".to_owned());
                return;
            }
            chat.app.set_status("loading accounts…".to_owned());
        }
        SlashCommandOutcome::SetLocalModel {
            provider_plugin_id,
            model_id,
        } => {
            chat.app
                .apply_local_model_selection(provider_plugin_id, &model_id, None);
        }
        SlashCommandOutcome::SetSessionModel {
            account_reference,
            expected_revision,
            session_id,
            provider_plugin_id,
            model_id,
        } => chat.start_effect(TuiEffect::SetSessionModel {
            expected_revision,
            effort: None,
            session_id,
            provider_plugin_id,
            model_id,
            external_auth_binding: None,
            account_reference,
        }),
        SlashCommandOutcome::SetSessionReasoning {
            session_id,
            effort,
            summary,
            status,
        } => chat.start_effect(TuiEffect::SetSessionReasoning {
            session_id,
            effort,
            summary,
            effort_generation: chat.app.pending_reasoning_effort_generation(),
            status,
        }),
        SlashCommandOutcome::PluginCommand {
            action,
            execution: _,
            session,
            arguments,
        } => match action {
            bcode_command::CommandAction::Plugin {
                plugin_id,
                command_id,
            } => {
                let session_id = chat.attached_session_id();
                if let Some(refusal) = session.refusal(session_id.is_some()) {
                    chat.app.set_status(refusal.message().to_owned());
                    return;
                }
                if let Some(result) = chat.app.plugin_presentation().and_then(|presentation| {
                    presentation.invoke_frontend_command(&plugin_id, &command_id)
                }) {
                    chat.app.set_status(match result {
                        Ok(()) => "local frontend action accepted".to_owned(),
                        Err(message) => message,
                    });
                    return;
                }
                let working_directory = chat.app.working_directory().map_or_else(
                    || settings.launch_working_directory().to_path_buf(),
                    std::path::Path::to_path_buf,
                );
                chat.start_effect(TuiEffect::InvokePluginCommand {
                    plugin_id,
                    command_id,
                    arguments: Some(arguments),
                    working_directory,
                    session_id,
                });
            }
            bcode_command::CommandAction::Host { route } => chat
                .app
                .set_status(format!("host slash route pending root navigation: {route}")),
        },
        SlashCommandOutcome::ReviewPermissions => {
            chat.replace_effect(TuiEffect::ListPermissions);
            chat.app
                .set_status("Refreshing pending permissions…".to_owned());
        }
        SlashCommandOutcome::PermissionBypass(request) => {
            super::permission_bypass::request(&mut loop_state.bypass, chat, request);
        }
        SlashCommandOutcome::OpenJobs => loop_state.open_jobs_dialog(chat, Instant::now()),
        SlashCommandOutcome::OpenTimeline => {
            loop_state.milestone_requests.cancel();
            chat.app.retry_older_input_history();
            loop_state.timeline_dialog = Some(if chat.viewing_session_id().is_some() {
                super::timeline_dialog::TimelineDialogState::prompts(
                    chat.app.timeline_entries(),
                    chat.app.has_older_input_history(),
                )
            } else {
                super::timeline_dialog::TimelineDialogState::new(Vec::new())
            });
            chat.app
                .set_status("timeline: select a user message".to_owned());
        }
        SlashCommandOutcome::DraftAgentSelected {
            agent_id,
            agent_name,
            agent_accent,
        } => {
            tracing::info!(target: "bcode_tui::agent", session = ?chat.app.session_id(), ?agent_id, "agent selected by command");
            select_session_agent(chat, agent_id, &agent_name, agent_accent);
        }
        SlashCommandOutcome::OpenThinkingSettings(focus) => {
            chat.replace_effect(TuiEffect::LoadThinkingDialog {
                session_id: chat.attached_session_id(),
                focus,
            });
            chat.app
                .set_status("loading reasoning output settings…".to_owned());
        }
        SlashCommandOutcome::InvokeSkill {
            skill_id,
            arguments,
        } => {
            if chat.app.defers_command(Some(message)) {
                return;
            }
            chat.app.begin_skill_action(&skill_id);
            chat.start_effect(TuiEffect::SkillAction {
                request: Box::new(super::effects::SkillActionRequest {
                    session_id: chat.attached_session_id(),
                    launch_working_directory: chat.app.working_directory().map_or_else(
                        || settings.launch_working_directory().to_path_buf(),
                        std::path::Path::to_path_buf,
                    ),
                    skill_id,
                    action: super::effects::SkillActionKind::Invoke,
                    arguments,
                    provider_plugin_id: chat
                        .app
                        .selected_provider_plugin_id()
                        .map(ToOwned::to_owned),
                    model_id: chat.app.selected_model_id().map(ToOwned::to_owned),
                    account_reference: chat.app.selected_account_reference().map(ToOwned::to_owned),
                    agent: Some(chat.app.displayed_agent()),
                    reasoning_effort: chat.app.reasoning_effort().map(ToOwned::to_owned),
                    reasoning_summary: chat.app.reasoning_summary().map(ToOwned::to_owned),
                    reasoning_effort_generation: chat.app.pending_reasoning_effort_generation(),
                    execution: settings
                        .launch_options()
                        .session_turn_execution_options(chat.app.permission_mode()),
                    event_sender: chat.event_sender.clone(),
                }),
            });
        }
        SlashCommandOutcome::OpenWorkingDirectoryDialog => {
            loop_state.open_working_directory_dialog(chat);
        }
        SlashCommandOutcome::OpenWorktreeCreateDialog => {
            loop_state.open_worktree_create_dialog(chat);
        }
        SlashCommandOutcome::PreviewTheme { theme_id } => {
            if chat.app.preview_theme(&theme_id) {
                chat.app.set_status(format!(
                    "previewing theme {theme_id}; use /theme apply {theme_id} or /theme cancel"
                ));
            } else {
                chat.app
                    .set_status(format!("unknown bundled theme: {theme_id}"));
            }
        }
        SlashCommandOutcome::ApplyTheme { theme_id } => {
            if chat.app.preview_theme(&theme_id) {
                chat.replace_effect(TuiEffect::PersistThemeSelection {
                    name: theme_id.clone(),
                });
                chat.app
                    .set_status(format!("saving theme {theme_id} to user state…"));
            } else {
                chat.app
                    .set_status(format!("unknown bundled theme: {theme_id}"));
            }
        }
        SlashCommandOutcome::ShowProfileCatalog => {
            let markdown = super::slash_commands::format_profile_catalog_markdown(
                &super::theme::profile_catalog(&mut chat.app),
            );
            chat.append_durable_presentation_note(
                "bcode.host",
                markdown,
                bcode_command::CommandTextFormat::Markdown,
            );
            chat.app.set_status("profile catalog shown".to_owned());
        }
        SlashCommandOutcome::ApplyProfile { profile_id } => {
            if chat.app.apply_profile(Some(&profile_id)) {
                chat.replace_effect(TuiEffect::PersistProfileSelection {
                    name: Some(profile_id.clone()),
                });
                chat.app
                    .set_status(format!("saving profile {profile_id} to user state…"));
            } else {
                chat.app
                    .set_status(format!("unknown profile: {profile_id}"));
            }
        }
        SlashCommandOutcome::ResetProfile => {
            chat.replace_effect(TuiEffect::PersistProfileSelection { name: None });
            chat.app.set_status("clearing saved profile…".to_owned());
        }
        SlashCommandOutcome::ResetTheme => {
            chat.replace_effect(TuiEffect::ClearThemeSelection);
            chat.app
                .set_status("clearing saved theme override…".to_owned());
        }
        SlashCommandOutcome::CancelThemePreview => {
            chat.app.cancel_theme_preview();
            chat.app.set_status("theme preview cancelled".to_owned());
        }
        SlashCommandOutcome::OpenAppearancePicker(axis) => {
            loop_state.open_appearance_picker(chat, axis);
        }
        SlashCommandOutcome::OpenStreamingConfigurator => {
            loop_state.open_streaming_configurator(chat);
        }
        SlashCommandOutcome::ShowThemeCatalog => {
            let markdown = super::slash_commands::format_theme_catalog_markdown(
                &super::theme::catalog_view(&mut chat.app),
            );
            chat.append_durable_presentation_note(
                "bcode.host",
                markdown,
                bcode_command::CommandTextFormat::Markdown,
            );
            chat.app.set_status("theme catalog shown".to_owned());
        }
        SlashCommandOutcome::PickModel => {
            request_execution_picker(chat, loop_state);
        }
        SlashCommandOutcome::PickSkill => {
            chat.replace_effect(TuiEffect::LoadSkillPicker {
                session_id: chat.app.session_id(),
            });
            chat.app.set_status("loading skills…".to_owned());
        }
        SlashCommandOutcome::PickSession => {
            loop_state.open_session_picker(chat);
        }
        SlashCommandOutcome::Exit => chat.app.request_exit(),
        SlashCommandOutcome::OpenChildMonitor => {
            chat.app.open_child_panel();
            schedule_monitor_refresh(chat);
        }
        SlashCommandOutcome::SearchSessions => {
            loop_state.open_session_search(chat);
        }
        SlashCommandOutcome::Unknown(_) => {
            chat.app.restore_pending_submission(message);
            chat.app.set_status("unknown slash command".to_owned());
        }
    }
}

fn dispatch_prepared_managed_composer(
    chat: &mut ActiveChat,
    request: Box<super::effects::SubmitMessageRequest>,
) {
    let Some(retained) = request.managed.clone() else {
        return;
    };
    if chat
        .app
        .managed_composer
        .requests
        .get(&request.submission_id.0)
        .is_some_and(|previous| previous != &retained)
    {
        // The one that is on its way already is answered for.
        tracing::warn!(target: "bcode_tui", submission_id = %request.submission_id.0, "a message was prepared twice; the first stays");
        return;
    }
    if !chat
        .app
        .managed_composer
        .requests
        .contains_key(&request.submission_id.0)
        && chat.app.managed_composer.requests.len() >= 128
    {
        chat.app.settle_released(&request.submission_id);
        take_back_undelivered(
            chat,
            &request.submission_id,
            Some(&retained),
            &request.message,
        );
        chat.app.set_status(
            "Too many messages without an answer from the agent; this one is back in the composer"
                .into(),
        );
        return;
    }
    chat.app
        .managed_composer
        .requests
        .insert(request.submission_id.0.clone(), retained);
    if chat.attached_session_id() != request.session_id {
        chat.app.settle_released(&request.submission_id);
        chat.app.set_status(format!("Native input prepared but not sent after session switch. Attach its original session, then /native retry {}", request.submission_id.0));
        return;
    }
    chat.app.managed_composer.placement = None;
    chat.start_effect(TuiEffect::SubmitMessage { request });
    chat.app.set_status("Sending your message…".into());
}

fn apply_managed_composer_receipt(
    chat: &mut ActiveChat,
    submission_id: &bcode_session_models::SubmissionId,
    message: &str,
    response: &bcode_session_models::ExternalHarnessResponse,
) {
    use bcode_session_models::ExternalHarnessResponseKind;
    let label = chat
        .app
        .managed_label()
        .unwrap_or("The native agent")
        .to_owned();
    let retained = chat.app.managed_composer.requests.remove(&submission_id.0);
    chat.app.forget_native_resends(&submission_id.0);
    chat.app.settle_released(submission_id);
    let mut held = false;
    let status = match &response.kind {
        ExternalHarnessResponseKind::Receipt(receipt)
            if receipt.state == bcode_harness_models::HarnessDeliveryState::Rejected =>
        {
            take_back_undelivered(chat, submission_id, retained.as_ref(), message);
            format!("{label} refused that message; it is back in the composer")
        }
        ExternalHarnessResponseKind::Receipt(receipt) => {
            let exact = retained.as_ref().is_some_and(|request| matches!(&request.kind,
                bcode_session_models::ExternalHarnessRequestKind::Submit { submission, .. }
                if submission.submission_id == receipt.submission_id && submission.attempt_id == receipt.attempt_id
                    && submission.generation == receipt.generation && submission.session_id == receipt.session_id));
            match receipt.state {
                bcode_harness_models::HarnessDeliveryState::Uncertain => {
                    // Later messages must not overtake one that may not have arrived.
                    held = chat.app.has_waiting_messages();
                    chat.app.return_waiting_to_composer(None);
                }
                bcode_harness_models::HarnessDeliveryState::Accepted => {
                    chat.app.mark_managed_queued(submission_id);
                    chat.replace_effect(TuiEffect::LoadManagedQueue);
                }
                _ => chat.app.acknowledge_managed_composer(submission_id),
            }
            if exact {
                match receipt.state {
                    // Held by the daemon with this session: it goes out when the turn ends.
                    bcode_harness_models::HarnessDeliveryState::Accepted => {
                        let keys = super::keymap::BmuxKeyMap::from_registry(
                            chat.app.shared_effective_keymap(),
                        );
                        format!(
                            "Queued; {label} gets it when its current turn ends · {} edit · {} withdraw",
                            keys.hint("chat", "tui.queue.edit"),
                            keys.hint("chat", "tui.queue.cancel"),
                        )
                    }
                    // The native record of what arrived settles this. The exact attempt is
                    // kept for an explicit retry, but nothing else waits on it.
                    bcode_harness_models::HarnessDeliveryState::Uncertain => {
                        if let Some(request) = retained.clone() {
                            chat.app
                                .managed_composer
                                .requests
                                .insert(submission_id.0.clone(), request);
                        }
                        format!(
                            "Delivery to {label} is uncertain; its reply will show whether it arrived{}",
                            if held {
                                ". Your later messages are back in the composer"
                            } else {
                                ""
                            }
                        )
                    }
                    _ => "Sent".to_owned(),
                }
            } else {
                "Sent".to_owned()
            }
        }
        ExternalHarnessResponseKind::Failure(failure) => {
            tracing::warn!(target: "bcode_tui", submission_id = %submission_id.0, ?failure, "the agent did not take a message");
            take_back_undelivered(chat, submission_id, retained.as_ref(), message);
            format!("{label} did not take that message; it is back in the composer")
        }
        _ => "Sent".to_owned(),
    };
    chat.app.set_status(status);
    ensure_session_stream_after_foreground_wake(chat);
}

/// `submission_id` definitely was not delivered: its text comes back before what was written since,
/// and later messages come back with it, because they must not overtake it.
fn take_back_undelivered(
    chat: &mut ActiveChat,
    submission_id: &bcode_session_models::SubmissionId,
    retained: Option<&bcode_session_models::ExternalHarnessRequest>,
    message: &str,
) {
    chat.app.forget_native_agent_announcement();
    // Only what the user wrote comes back; the agent announcement is re-added on send.
    let text = written_text(retained.and_then(submitted_text).unwrap_or(message));
    chat.app.acknowledge_managed_composer(submission_id);
    chat.app.return_waiting_to_composer(Some(text));
}

/// What the user wrote of a submitted `text`, without what Bcode put before it.
pub fn written_text(text: &str) -> &str {
    let text = bcode_session_models::external_harness::split_host_note(text);
    bcode_session_view::external_projection::split_agent_block(text).1
}

/// The text of a retained native submission.
pub const fn submitted_text(
    request: &bcode_session_models::ExternalHarnessRequest,
) -> Option<&str> {
    match &request.kind {
        bcode_session_models::ExternalHarnessRequestKind::Submit { submission, .. } => {
            Some(submission.text.as_str())
        }
        _ => None,
    }
}

/// Resend a retained native submission under its exact identities. The daemon fences every
/// identity, so a resend delivers it once if it never arrived and otherwise returns what was
/// recorded; it never produces a second native message. Returns whether one was resent.
pub fn resend_retained_native(
    chat: &mut ActiveChat,
    identity: &str,
    launch_working_directory: &std::path::Path,
) -> bool {
    let Some(request) = chat.app.managed_composer.requests.get(identity).cloned() else {
        return false;
    };
    let bcode_session_models::ExternalHarnessRequestKind::Submit { submission, .. } = &request.kind
    else {
        return false;
    };
    let Ok(session_id) = submission.session_id.parse() else {
        return false;
    };
    if chat.attached_session_id() != Some(session_id) {
        return false;
    }
    chat.start_effect(TuiEffect::SubmitMessage {
        request: Box::new(super::effects::SubmitMessageRequest {
            submission_id: bcode_session_models::SubmissionId(submission.submission_id.clone()),
            session_id: Some(session_id),
            // What the user wrote, which is what comes back if this fails too.
            message: written_text(&submission.text).to_owned(),
            managed: Some(request.clone()),
            attempt_id: submission.attempt_id.clone(),
            managed_only: true,
            expected_native_turn_id: None,
            steering_refusal_hint: None,
            steering_fallback: false,
            steering_fallback_reason: None,
            placement: bcode_ipc::PromptPlacement::FollowUp,
            launch_working_directory: launch_working_directory.to_path_buf(),
            provider_plugin_id: None,
            model_id: None,
            account_reference: None,
            agent_generation: None,
            native_agent: None,
            native_agent_change: None,
            reasoning_effort: None,
            reasoning_summary: None,
            reasoning_effort_generation: None,
            execution: bcode_session_models::TurnExecutionOptions::default(),
            event_sender: chat.event_sender.clone(),
            native_denials: Vec::new(),
        }),
    });
    true
}

/// Whether `error` shows that this view of an agent's conversation has no daemon any more, or no
/// longer the right one. The stream of events tells the same, sooner or later: the conversation is
/// attached again either way.
fn lost_the_daemon(chat: &mut ActiveChat, error: &ClientError) -> bool {
    use super::app::ManagedExitRequest::{Reattach, Recover};
    if super::managed_controls::is_stale_owner(error) {
        chat.app.request_managed_exit(Recover);
    } else if error.is_daemon_unavailable() || error.is_daemon_stopped() {
        chat.app.request_managed_exit(Reattach);
    }
    matches!(chat.app.managed_exit_request(), Some(Reattach | Recover))
}

/// Automatic resends of one native submission whose delivery could not be confirmed.
const MAX_NATIVE_RESENDS: u8 = 3;

/// Only a failed preparation is known not to have sent anything. The caller handles
/// retained envelopes first, preserving exact retry identities for uncertain deliveries.
fn recover_managed_preparation(
    chat: &mut ActiveChat,
    submission_id: &bcode_session_models::SubmissionId,
    message: &str,
    error: &ClientError,
) {
    let waited = chat.app.awaits(submission_id);
    chat.app.settle_released(submission_id);
    if chat.app.managed_execution_session().is_none()
        || !chat
            .app
            .pending_submissions()
            .iter()
            .any(|row| row.id() == submission_id)
    {
        daemon_issue::report_client_issue(
            &mut chat.app,
            &format!(
                "submission {} unresolved; retained pending",
                submission_id.0
            ),
            error,
        );
        if waited {
            chat.app.return_waiting_to_composer(None);
        }
        return;
    }
    chat.app.acknowledge_managed_composer(submission_id);
    // Later messages must not overtake this one.
    chat.app.return_waiting_to_composer(Some(message));
    if let ClientError::Protocol(reason) = error {
        chat.app.set_status(format!("Not sent: {reason}"));
    } else {
        daemon_issue::report_client_issue(&mut chat.app, "Not sent; draft restored", error);
    }
}

/// Keep the text of a message that the daemon certainly did not take, because the external agent of
/// the session is starting, for whichever window, or is gone. That may be known here only by this
/// answer. Returns whether `error` says so.
fn keep_refused_message(
    chat: &mut ActiveChat,
    loop_state: &mut ChatLoopState,
    submission_id: &bcode_session_models::SubmissionId,
    message: &str,
    error: &ClientError,
) -> bool {
    use bcode_plugin_sdk::managed_session::{SESSION_MODEL_REQUIRED, SESSION_STARTING};
    let ClientError::Server { code, .. } = error else {
        return false;
    };
    let is_starting = code == SESSION_STARTING;
    if !is_starting && code != SESSION_MODEL_REQUIRED {
        return false;
    }
    if !chat.app.awaits(submission_id) {
        // The user is in another conversation by now.
        chat.app.settle_released(submission_id);
        chat.app.push_ephemeral_system_plain(format!(
            "The conversation that you left did not take this message: {message}"
        ));
        return true;
    }
    if is_starting {
        loop_state.starting_external_agent = chat.viewing_session_id();
        chat.app.hold_refused(submission_id, message);
        return true;
    }
    loop_state.without_external_agent = chat.viewing_session_id();
    chat.app.settle_released(submission_id);
    chat.app.acknowledge_managed_composer(submission_id);
    chat.app.return_waiting_to_composer(Some(message));
    chat.app.set_status(
        "Nothing was sent: the agent of this session cannot go on. Choose a model with /model"
            .to_owned(),
    );
    true
}

fn apply_submit_message_result(
    chat: &mut ActiveChat,
    submission_id: &bcode_session_models::SubmissionId,
    message: &str,
    result: Result<super::effects::SubmitMessageResult, ClientError>,
) {
    match result {
        Ok(mut result) => {
            if let Some(request) = result.prepared_request.take() {
                dispatch_prepared_native(chat, &mut result, request);
                return;
            }
            if let Some(super::effects::ComposerReceipt::Managed(response)) = &result.receipt {
                apply_managed_composer_receipt(chat, submission_id, message, response);
                return;
            }
            let sent_from = chat.sent_from(result.session_id, submission_id);
            chat.app.settle_released(submission_id);
            if let Some(super::effects::ComposerReceipt::Model(receipt)) = &result.receipt
                && receipt.submission_id != *submission_id
            {
                chat.app
                    .set_status("Model receipt mismatch; retained unresolved input".into());
                return;
            }
            chat.app
                .set_daemon_connection(super::app::DaemonConnectionState::Connected);
            let shown = chat.take_outcome(
                sent_from,
                session_flow::SentOutcome {
                    session_id: result.session_id,
                    created_session: result.created_session,
                    event_task: result.event_task,
                    committed_agent: result.committed_agent,
                    committed_reasoning_effort_generation: result
                        .committed_reasoning_effort_generation,
                    event_stream_release: result.event_stream_release,
                },
            );
            if !shown {
                return;
            }
            match result.submission {
                Ok(Some(record)) => {
                    chat.app
                        .apply_submission_records(std::slice::from_ref(&record));
                    chat.app
                        .set_status(format!("Submission {} accepted", submission_id.0));
                }
                Ok(None) => chat
                    .app
                    .set_status("Submission accepted; lifecycle unavailable".to_owned()),
                Err(error) => daemon_issue::report_client_issue(
                    &mut chat.app,
                    "Submission accepted; lifecycle lookup failed",
                    &error,
                ),
            }
            ensure_session_stream_after_foreground_wake(chat);
        }
        Err(error) if chat.app.awaits(submission_id) && lost_the_daemon(chat, &error) => {
            // It stays the one on its way, with the later ones behind it. The next view finds out
            // what became of it.
            tracing::warn!(target: "bcode_tui", submission_id = %submission_id.0, %error, "the daemon was lost while a message was sent");
        }
        Err(error) => {
            // An error can follow durable acceptance: retain identity and do not stage a duplicate.
            if chat
                .app
                .managed_composer
                .requests
                .contains_key(&submission_id.0)
            {
                // Resending the exact attempt is safe (the daemon fences its identity), so a
                // failed hand-off recovers by itself instead of waiting for the user.
                // It still is the one on its way, so later messages keep waiting.
                let attempts = chat.app.note_native_resend(&submission_id.0);
                tracing::warn!(target: "bcode_tui", submission_id = %submission_id.0, attempts, %error, "a message was not confirmed");
                let label = chat
                    .app
                    .managed_label()
                    .unwrap_or("The native agent")
                    .to_owned();
                let directory = chat
                    .app
                    .working_directory()
                    .map_or_default(std::path::Path::to_path_buf);
                if attempts <= MAX_NATIVE_RESENDS
                    && resend_retained_native(chat, &submission_id.0, &directory)
                {
                    chat.app.set_status(format!(
                        "{label} did not answer. Sending your message again ({attempts} of {MAX_NATIVE_RESENDS})…"
                    ));
                } else {
                    give_back_uncertain(chat, submission_id, written_text(message));
                }
                return;
            }
            // Native input that was never prepared did not carry its agent announcement.
            chat.app.forget_native_agent_announcement();
            recover_managed_preparation(chat, submission_id, message, &error);
        }
    }
}

/// Nobody can tell whether the agent got `submission_id`, of which the user wrote `text`: the user
/// decides whether it goes out again. Later messages come back with it.
pub fn give_back_uncertain(
    chat: &mut ActiveChat,
    submission_id: &bcode_session_models::SubmissionId,
    text: &str,
) {
    let label = chat
        .app
        .managed_label()
        .unwrap_or("The native agent")
        .to_owned();
    chat.app.managed_composer.requests.remove(&submission_id.0);
    chat.app.settle_released(submission_id);
    chat.app.forget_native_resends(&submission_id.0);
    chat.app.acknowledge_managed_composer(submission_id);
    chat.app.return_waiting_to_composer(Some(text));
    chat.app.forget_native_agent_announcement();
    chat.app.set_status(format!(
        "It is not certain that {label} got your message. It is back in the composer; look at the conversation before you send it again."
    ));
}

/// Commit what the native message applied (its staged agent and native mode), then send it.
fn dispatch_prepared_native(
    chat: &mut ActiveChat,
    result: &mut super::effects::SubmitMessageResult,
    request: Box<super::effects::SubmitMessageRequest>,
) {
    if let Some(setting) = result.applied_native_setting.take() {
        chat.app.apply_managed_setting(&setting);
    }
    if let Some(agent) = result.committed_agent.take() {
        let id = agent.id.clone();
        chat.app.commit_submitted_agent(agent);
        super::managed_flow::note_native_agent_switch(chat, &id);
    }
    let fallback = request.steering_fallback_reason.clone();
    dispatch_prepared_managed_composer(chat, request);
    if let Some(reason) = fallback {
        chat.app
            .set_status(format!("Queued as a follow-up: {reason}"));
    }
}

fn ensure_session_stream_after_foreground_wake(chat: &mut ActiveChat) {
    let Some(session_id) = chat.attached_session_id() else {
        return;
    };
    if chat
        .event_task
        .as_ref()
        .is_some_and(|event_task| !event_task.is_finished())
    {
        return;
    }
    session_flow::start_switch_session(
        chat,
        session_id,
        session_flow::initial_transcript_window_request(bmux_tui::geometry::Rect::new(
            0, 0, 80, 24,
        )),
    );
}

fn apply_skill_action_result(
    chat: &mut ActiveChat,
    action: super::effects::SkillActionKind,
    skill_id: &bcode_skill_models::SkillId,
    result: Result<super::effects::SkillActionResult, ClientError>,
) {
    let sent_from = result
        .as_ref()
        .ok()
        .map(|result| chat.sent_from(result.session_id, &super::app::skill_action_id(skill_id)));
    chat.app.settle_skill_action(skill_id);
    match result {
        Ok(result) => {
            let shown = chat.take_outcome(
                sent_from.unwrap_or(session_flow::SentFrom::Left),
                session_flow::SentOutcome {
                    session_id: result.session_id,
                    created_session: result.created_session,
                    event_task: result.event_task,
                    committed_agent: result.committed_agent,
                    committed_reasoning_effort_generation: result
                        .committed_reasoning_effort_generation,
                    event_stream_release: result.event_stream_release,
                },
            );
            if !shown {
                return;
            }
            match action {
                super::effects::SkillActionKind::Activate => {
                    chat.app.set_status(format!("activated skill {skill_id}"));
                }
                super::effects::SkillActionKind::Deactivate => {
                    chat.app.set_status(format!("deactivated skill {skill_id}"));
                }
                super::effects::SkillActionKind::Invoke => {
                    let queued = result
                        .acceptance
                        .is_some_and(|acceptance| acceptance.queued);
                    chat.app.set_status(if queued {
                        format!("skill {skill_id} queued")
                    } else {
                        format!("skill {skill_id} invoked")
                    });
                }
            }
        }
        Err(error) => {
            let label = match action {
                super::effects::SkillActionKind::Activate => "skill activation failed",
                super::effects::SkillActionKind::Deactivate => "skill deactivation failed",
                super::effects::SkillActionKind::Invoke => "skill invocation failed",
            };
            daemon_issue::report_client_issue(&mut chat.app, label, &error);
        }
    }
}

fn apply_set_session_model_result(
    chat: &mut ActiveChat,
    session_id: bcode_session_models::SessionId,
    provider_plugin_id: Option<&String>,
    model_id: &str,
    result: Result<(), ClientError>,
) {
    if chat.viewing_session_id() != Some(session_id) {
        return;
    }
    match result {
        Ok(()) => chat.app.set_status(provider_plugin_id.map_or_else(
            || format!("model set to {model_id}"),
            |provider| format!("model set to {provider}/{model_id}"),
        )),
        Err(ClientError::Server { code, .. })
            if code == "model_revision_conflict" || code == "revision_conflict" =>
        {
            chat.app.set_status(
                "Model changed elsewhere. Refreshing; reopen /model to choose again.".to_owned(),
            );
            chat.replace_effect(TuiEffect::LoadSessionStatus { session_id });
        }
        Err(error) => {
            daemon_issue::report_client_issue(&mut chat.app, "model selection failed", &error);
        }
    }
}

fn apply_set_session_reasoning_result(
    chat: &mut ActiveChat,
    session_id: bcode_session_models::SessionId,
    effort: Option<String>,
    effort_generation: Option<u64>,
    status: String,
    result: Result<(), ClientError>,
) {
    if chat.viewing_session_id() != Some(session_id) {
        return;
    }
    match result {
        Ok(()) => {
            if let Some(generation) = effort_generation {
                chat.app.clear_pending_reasoning_effort(generation);
            } else if let Some(effort) = effort {
                chat.app.reconcile_pending_reasoning_effort(&effort);
            }
            chat.app.set_status(status);
        }
        Err(error) => {
            daemon_issue::report_client_issue(&mut chat.app, "reasoning setting failed", &error);
        }
    }
}

fn apply_compact_context_result(
    chat: &mut ActiveChat,
    session_id: bcode_session_models::SessionId,
    result: Result<String, ClientError>,
) {
    if chat.viewing_session_id() != Some(session_id) {
        return;
    }
    match result {
        Ok(message) => chat.app.set_status(message),
        Err(error) => {
            daemon_issue::report_client_issue(&mut chat.app, "compact unavailable", &error);
        }
    }
}

fn apply_attach_worktree_result(
    chat: &mut ActiveChat,
    path: &std::path::Path,
    result: Result<bcode_session_models::SessionSummary, ClientError>,
) {
    match result {
        Ok(session) => {
            chat.app.apply_session_summary(&session);
            chat.app.set_status(format!(
                "working directory: {}",
                display_from_current_dir(path)
            ));
        }
        Err(error) => {
            daemon_issue::report_client_issue(
                &mut chat.app,
                "working directory change failed",
                &error,
            );
        }
    }
}

fn apply_create_worktree_result(
    chat: &mut ActiveChat,
    origin: super::effects::WorktreeCreateOrigin,
    result: Result<bcode_worktree_models::WorktreeCreateOperationStatus, ClientError>,
) {
    let status = match result {
        Ok(status) => status,
        Err(error) => {
            daemon_issue::report_client_issue(&mut chat.app, "worktree create failed", &error);
            return;
        }
    };
    if !status.is_terminal() {
        let label = match status.state {
            bcode_worktree_models::WorktreeCreateOperationState::Queued => {
                "worktree creation queued"
            }
            bcode_worktree_models::WorktreeCreateOperationState::Creating => "creating worktree…",
            bcode_worktree_models::WorktreeCreateOperationState::ApplyingSetup => {
                "applying worktree setup…"
            }
            bcode_worktree_models::WorktreeCreateOperationState::FinalizingSession => {
                "finalizing worktree session…"
            }
            bcode_worktree_models::WorktreeCreateOperationState::Succeeded
            | bcode_worktree_models::WorktreeCreateOperationState::Failed => unreachable!(),
        };
        chat.app.set_status(label.to_owned());
        chat.replace_effect(TuiEffect::WaitWorktreeCreate {
            origin,
            operation_id: status.operation_id,
            after_revision: status.revision,
        });
        return;
    }
    if let Some(error) = status.error {
        let suffix = error.created_path.map_or_else(String::new, |path| {
            format!(
                "; worktree was created at {} before finalization failed",
                display_from_current_dir(&path)
            )
        });
        chat.app
            .set_status(format!("worktree create failed: {}{suffix}", error.message));
        return;
    }
    let Some(response) = status.response else {
        chat.app
            .set_status("worktree operation ended without a result".to_owned());
        return;
    };
    let path = display_from_current_dir(&response.path);
    let warnings = response.warnings;
    if chat.viewing_session_id() != origin.viewed {
        // The user is somewhere else by now. Leave them there, and leave that transcript alone.
        let session = match response.session {
            Some(_) if origin.new_session => "; its new session is in the session list",
            Some(_) => "; the session that asked for it moved there",
            None => "",
        };
        let mut status = format!("created worktree {path}{session}");
        for warning in &warnings {
            status.push_str("; ");
            status.push_str(warning);
        }
        chat.app.set_status(status);
        return;
    }
    if let Some(session) = response.session {
        if origin.new_session {
            // A new session has its own transcript and event stream, so open it like any other.
            session_flow::start_switch_session(
                chat,
                session.id,
                session_flow::initial_transcript_window_request(bmux_tui::geometry::Rect::new(
                    0, 0, 80, 24,
                )),
            );
        } else if chat.attached_session_id() == Some(session.id) {
            chat.app.apply_session_summary(&session);
        }
    }
    let mut note = format!("Created worktree\n* Path: {path}");
    for warning in &warnings {
        note.push_str("\n* Warning: ");
        note.push_str(warning);
    }
    chat.push_presentation_markdown("bcode.host", note);
    chat.app.set_status("created worktree".to_owned());
}

fn apply_cancel_runtime_work_result(
    chat: &mut ActiveChat,
    work_id: &bcode_session_models::WorkId,
    result: Result<bool, ClientError>,
) {
    match result {
        Ok(true) => chat
            .app
            .set_status(format!("runtime work cancellation requested: {work_id}")),
        Ok(false) => chat
            .app
            .set_status(format!("runtime work not active: {work_id}")),
        Err(error) => {
            daemon_issue::report_client_issue(&mut chat.app, "runtime cancellation failed", &error);
        }
    }
}

fn apply_permission_resolution_result(
    chat: &mut ActiveChat,
    loop_state: &mut ChatLoopState,
    permission_id: &str,
    approved: bool,
    remember: bool,
    apply_to_batch: bool,
    result: Result<bool, ClientError>,
) {
    match result {
        Ok(resolved) => {
            loop_state.permission_dialog = None;
            chat.replace_effect(TuiEffect::ListPermissions);
            chat.app.set_status(if !resolved {
                format!("permission {permission_id} was already resolved")
            } else if apply_to_batch {
                format!(
                    "{} permission batch",
                    if approved { "approved" } else { "denied" }
                )
            } else if approved {
                if remember {
                    format!("approved and remembered permission {permission_id}")
                } else {
                    format!("approved permission {permission_id}")
                }
            } else if remember {
                format!("denied and remembered permission {permission_id}")
            } else {
                format!("denied permission {permission_id}")
            });
        }
        Err(error) => {
            report_nonfatal_client_error(chat, "Permission resolution unavailable", &error);
        }
    }
}

fn refresh_permissions_after_cancellation(chat: &mut ActiveChat) {
    ChatLoopState::queue_effect_cancellation(chat, TuiEffect::ListPermissions);
    chat.replace_effect(TuiEffect::ListPermissions);
}

fn close_permission_dialog_for_session(
    permission_dialog: &mut Option<PermissionDialogState>,
    session_id: bcode_session_models::SessionId,
) {
    if permission_dialog
        .as_ref()
        .is_some_and(|dialog| dialog.permission().session_id == Some(session_id))
    {
        *permission_dialog = None;
    }
}

pub fn apply_cancel_turn_result(
    chat: &mut ActiveChat,
    loop_state: &mut ChatLoopState,
    session_id: bcode_session_models::SessionId,
    result: Result<bool, ClientError>,
) {
    match result {
        Ok(true) if Some(session_id) == chat.app.session_id() => {
            close_permission_dialog_for_session(&mut loop_state.permission_dialog, session_id);
            refresh_permissions_after_cancellation(chat);
            chat.app.set_cancelling();
            chat.app
                .set_status("turn cancellation requested".to_owned());
        }
        Ok(false) if Some(session_id) == chat.app.session_id() => {
            close_permission_dialog_for_session(&mut loop_state.permission_dialog, session_id);
            refresh_permissions_after_cancellation(chat);
            chat.app.set_idle();
            if chat.app.waits_for_limit() {
                chat.app.set_limit_wait(None);
                chat.replace_effect(TuiEffect::LoadManagedQueue);
                chat.app.set_status(
                    "Waits no longer for the usage limit; send a message to go on".to_owned(),
                );
            } else {
                chat.app.set_status("no active turn".to_owned());
            }
        }
        Ok(_) => {}
        Err(error) => {
            if Some(session_id) == chat.app.session_id() {
                chat.app.set_idle();
            }
            report_nonfatal_client_error(chat, "Cancel unavailable", &error);
        }
    }
}

/// In a managed conversation, the native submission an interrupt requested now should name.
fn interrupt_target(chat: &mut ActiveChat) -> Option<String> {
    chat.app.managed_execution_session()?;
    chat.app
        .managed_composer
        .interrupt_target
        .target(std::time::Instant::now())
}

pub fn start_cancel_turn(chat: &mut ActiveChat, _loop_state: &mut ChatLoopState) {
    let Some(session_id) = chat.app.session_id() else {
        chat.app.set_status("No active session".to_owned());
        return;
    };
    {
        let expected_submission_id = interrupt_target(chat);
        let effect = TuiEffect::CancelTurn {
            session_id,
            expected_submission_id,
        };
        if chat.pending_effects.contains_effect(&effect) {
            chat.app
                .set_status("turn cancellation already requested".to_owned());
            return;
        }
        chat.start_effect(effect);
    }
    if chat.app.managed_execution_session().is_some() {
        chat.app.set_status("Requesting native stop…".into());
    } else {
        chat.app.set_cancelling();
        chat.app
            .set_status("turn cancellation requested".to_owned());
    }
}

pub fn start_draft_save(chat: &mut ActiveChat, draft_autosave: &mut DraftAutosave) {
    if chat.app.reads_stored_draft() {
        // The end of the read arms the timer again.
        draft_autosave.save_at = None;
        return;
    }
    // An in-flight editor is neither a launch-directory draft nor an attached
    // session. Completion re-arms the timer for the committed identity.
    if chat.opening_session_id().is_some() {
        draft_autosave.mark_save_started();
        return;
    }
    let Some((scope, text)) = draft_autosave.pending_save(chat) else {
        return;
    };
    draft_autosave.mark_save_started();
    chat.queue_latest_effect(TuiEffect::SaveDraft { scope, text });
}

fn update_slash_palette_async(chat: &mut ActiveChat, loop_state: &mut ChatLoopState) -> bool {
    let context = slash_completion_context(chat);
    if loop_state.slash_completion.set_context(context) {
        loop_state.slash_palette = None;
    }
    let query = chat.app.composer().text().to_owned();
    if !query.starts_with('/') {
        loop_state.slash_completion.dismiss(&query);
        loop_state.slash_palette = None;
        ChatLoopState::queue_effect_cancellation(
            chat,
            TuiEffect::LoadSlashPalette {
                provider_plugin_id: None,
                query: String::new(),
                session_id: None,
                generation: 0,
            },
        );
        return true;
    }
    if loop_state.slash_completion.is_dismissed(&query) {
        return false;
    }
    if chat.app.managed_execution_session().is_some() {
        // Managed completions come only from the managed allow-list; no discovery effect.
        let previous = loop_state
            .slash_palette
            .as_ref()
            .and_then(slash_palette::SlashPalette::explicit_selection)
            .map(str::to_owned);
        let mut palette =
            slash_palette::SlashPalette::managed(&query, loop_state.slash_completion.settings);
        if let Some(previous) = previous {
            palette.select_command(&previous);
        }
        loop_state.slash_palette = (!palette.is_empty()).then_some(palette);
        return true;
    }
    if let Some(mut palette) = loop_state.slash_completion.cached(&query) {
        if let Some(previous) = loop_state
            .slash_palette
            .as_ref()
            .and_then(slash_palette::SlashPalette::explicit_selection)
        {
            palette.select_command(previous);
        }
        loop_state.slash_palette = (!palette.is_empty()).then_some(palette);
        return true;
    }
    // Expiry triggers discovery without discarding the last scoped snapshot.
    if let Some(mut palette) = loop_state.slash_completion.snapshot(&query) {
        if let Some(previous) = loop_state
            .slash_palette
            .as_ref()
            .and_then(slash_palette::SlashPalette::explicit_selection)
        {
            palette.select_command(previous);
        }
        loop_state.slash_palette = (!palette.is_empty()).then_some(palette);
    }
    // Retain a same-scope popup while discovery is pending; never hide/fetch/show on typing.
    if let Some(palette) = loop_state.slash_palette.as_mut() {
        if slash_palette::discovery_scope(palette.query()) == slash_palette::discovery_scope(&query)
        {
            palette.refilter(&query, loop_state.slash_completion.settings);
        } else {
            loop_state.slash_palette = None;
        }
    }
    if loop_state.slash_palette.is_none() {
        let palette =
            slash_palette::SlashPalette::immediate(&query, loop_state.slash_completion.settings);
        loop_state.slash_palette = (!palette.is_empty()).then_some(palette);
    }
    if let Some(generation) = loop_state.slash_completion.request(&query) {
        chat.replace_effect(TuiEffect::LoadSlashPalette {
            provider_plugin_id: chat.app.selected_provider_plugin_id().map(str::to_owned),
            query,
            session_id: chat.app.session_id(),
            generation,
        });
    }
    true
}

fn report_nonfatal_tui_error(chat: &mut ActiveChat, label: &str, error: &TuiError) {
    daemon_issue::report_tui_issue(&mut chat.app, label, error);
}

fn report_nonfatal_client_error(chat: &mut ActiveChat, label: &str, error: &ClientError) {
    chat.app
        .set_status(daemon_issue::client_issue_status(label, error));
}

fn record_artifact_stream_stats(loop_state: &mut ChatLoopState) {
    let Some(stream) = &mut loop_state.artifact_stream else {
        return;
    };
    let stats = stream.drain_stats();
    if let Some(telemetry) = &mut loop_state.telemetry {
        telemetry.add_counter("tui.artifact.target_observed_total", stats.observed_targets);
    }
    if let Some(telemetry) = &mut loop_state.telemetry {
        telemetry.add_counter(
            "tui.artifact.target_coalesced_total",
            stats.coalesced_targets,
        );
    }
    if let Some(telemetry) = &mut loop_state.telemetry {
        telemetry.add_counter("tui.artifact.fetch_started_total", stats.fetches_started);
    }
    if let Some(telemetry) = &mut loop_state.telemetry {
        telemetry.add_counter("tui.artifact.completion_total", stats.completions);
    }
    if let Some(telemetry) = &mut loop_state.telemetry {
        telemetry.add_counter(
            "tui.artifact.stale_completion_total",
            stats.stale_completions,
        );
    }
    if let Some(telemetry) = &mut loop_state.telemetry {
        telemetry.add_counter("tui.artifact.delivered_total", stats.delivered_chunks);
    }
    if let Some(telemetry) = &mut loop_state.telemetry {
        telemetry.add_counter("tui.artifact.delivered_bytes", stats.delivered_bytes);
    }
    if let Some(telemetry) = &mut loop_state.telemetry {
        telemetry.add_counter("tui.artifact.retry_total", stats.retries);
    }
    if let Some(telemetry) = &mut loop_state.telemetry {
        telemetry.add_counter(
            "tui.artifact.terminal_failure_total",
            stats.terminal_failures,
        );
    }
    if let Some(telemetry) = &mut loop_state.telemetry {
        telemetry.set_gauge(
            "tui.artifact.backlog",
            i64::try_from(stats.backlog).unwrap_or(i64::MAX),
        );
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub fn draw_chat_frame<W: Write>(
    terminal: &mut Terminal<&mut W>,
    chat: &mut ActiveChat,
    loop_state: &mut ChatLoopState,
    schedule_delay: Duration,
    frame_interval: Option<Duration>,
    damage: bmux_tui::damage::Damage,
    committed_layout: Option<render::FrameLayout>,
    transcript: &mut super::transcript_v2_host::TranscriptV2Host,
) -> Result<(bmux_tui::terminal::DrawStats, Option<render::FrameLayout>), TuiError> {
    // Modal scenes replace all interaction metadata, not just damaged cells.
    let damage = if loop_state.modal_foreground() || terminal.retained_buffer().is_none() {
        bmux_tui::damage::Damage::Full
    } else {
        damage
    };
    // Every painter this frame, including canvas-owning foregrounds that skip
    // the transcript renderer, uses the same focus phase.
    render::begin_focus_frame(chat.app.focus_phase(), damage.is_full());
    // The frame path keeps theme and accent changes reaching dialog and component chrome (the
    // composer reads its theme from the frame's `TuiTheme`).
    render::set_chrome_theme(&chat.app.presented_theme());
    let frame_started = loop_state
        .telemetry
        .as_ref()
        .is_some_and(super::telemetry::TuiTelemetry::is_enabled)
        .then(Instant::now);
    let prepare_started = frame_started;
    let full_transcript_area = render::transcript_area_for_frame(&chat.app, terminal.area());
    let interaction_rows = loop_state
        .interactive_surface
        .as_mut()
        .map(|surface| surface.preferred_height(full_transcript_area.width).max(1));
    // With transcript placement the surface is placed over rows its interaction unit reserves
    // in the transcript engine (C37, D10).
    let pinned = chat.app.tui_config().interactions.placement
        == bcode_config::TuiInteractionPlacement::Pinned;
    let pinned_offset = if pinned {
        let previous = loop_state.pinned_interaction_viewport.clone();
        let result = loop_state.interactive_surface.as_mut().map(|surface| {
            let interaction_id = surface.interaction_id().to_owned();
            let viewport_height = interactive_surface_height(surface, full_transcript_area);
            let logical_height = interaction_rows.unwrap_or(1);
            let offset = previous
                .filter(|(id, _)| id == &interaction_id)
                .map_or(0, |(_, offset)| offset)
                .min(logical_height.saturating_sub(viewport_height));
            let focused = surface.focused_row_range(full_transcript_area.width);
            let offset = focused.map_or(offset, |focused| {
                if focused.start < offset {
                    focused.start
                } else if focused.end > offset.saturating_add(viewport_height) {
                    focused.end.saturating_sub(viewport_height)
                } else {
                    offset
                }
            });
            let offset = offset.min(logical_height.saturating_sub(viewport_height));
            (interaction_id, offset)
        });
        if let Some((interaction_id, offset)) = result {
            loop_state.pinned_interaction_viewport = Some((interaction_id, offset));
            offset
        } else {
            loop_state.pinned_interaction_viewport = None;
            0
        }
    } else {
        loop_state.pinned_interaction_viewport = None;
        0
    };
    let dock_height = if pinned {
        loop_state
            .interactive_surface
            .as_mut()
            .map_or(0, |surface| {
                interactive_surface_height(surface, full_transcript_area)
            })
    } else {
        0
    };
    let active_inline_rows = (!pinned)
        .then(|| {
            Some((
                loop_state.interactive_surface.as_ref()?.interaction_id(),
                interaction_rows?,
            ))
        })
        .flatten();
    // The transcript body is the engine's: only the shared chrome layout is derived here. A
    // docked permission dialog takes the composer's place; other docks sit above it.
    let docked_permission = docked_permission_dialog(chat, loop_state, terminal.area().width);
    let prepared = match &docked_permission {
        Some(dialog) => render::prepare_chrome_with_takeover_dock(
            &mut chat.app,
            terminal.area(),
            dialog.height(),
        ),
        None => {
            render::prepare_chrome_with_bottom_dock(&mut chat.app, terminal.area(), dock_height)
        }
    };
    loop_state.permission_dock = prepared
        .filter(|_| docked_permission.is_some())
        .map(|(_, dock)| dock);
    let layout = prepared.map(|(layout, _dock)| layout);
    // Layout-dependent transcript state is synced at this frame's clock (the clock the frame is
    // prepared at, F2). A reservation change made here repaints the transcript region in this
    // frame (F5).
    let transcript_drawn_change = layout.is_some_and(|layout| {
        let now = transcript
            .presentation_frame_clock(terminal.presentation_clock())
            .now;
        transcript.sync_geometry(
            super::transcript_v2_host::paint::transcript_region(layout),
            now,
        );
        transcript.set_composer_area(layout.composer());
        let changed = transcript.sync_inline_interaction(active_inline_rows, now);
        let reveal = active_inline_rows.is_some() && std::mem::take(&mut loop_state.reveal_surface);
        (reveal && transcript.reveal_inline_interaction(now)) || changed
    });
    let inspector_component_theme = transcript
        .inspector_open()
        .then(|| chat.app.presented_theme().component_theme());
    let jump_key =
        super::transcript_v2_host::focus::jump_to_latest_label(chat.app.effective_keymap());
    let glow_window = chat.app.motion_policy().latest_bar_window();
    let canvas = chat.app.presented_theme().canvas;
    let surface_area = if pinned {
        prepared.map_or_else(
            || {
                Rect::new(
                    full_transcript_area.x,
                    full_transcript_area.bottom(),
                    full_transcript_area.width,
                    0,
                )
            },
            |(_layout, dock)| dock,
        )
    } else {
        Rect::new(
            full_transcript_area.x,
            full_transcript_area.bottom(),
            full_transcript_area.width,
            0,
        )
    };
    if let Some(presentation) = chat.app.plugin_presentation() {
        for diagnostic in presentation.drain_diagnostics() {
            if !loop_state
                .telemetry
                .as_ref()
                .is_some_and(super::telemetry::TuiTelemetry::is_enabled)
            {
                continue;
            }
            let mut labels = bcode_metrics::MetricLabels::new();
            labels.insert("plugin_id".to_owned(), diagnostic.plugin_id);
            labels.insert("diagnostic".to_owned(), diagnostic.name);
            if let Some(telemetry) = &mut loop_state.telemetry {
                telemetry.add_counter_with_labels(
                    "tui.plugin_visual.work",
                    diagnostic.value,
                    labels,
                );
            }
        }
        for timing in presentation.drain_timings() {
            if !loop_state
                .telemetry
                .as_ref()
                .is_some_and(super::telemetry::TuiTelemetry::is_enabled)
            {
                continue;
            }
            let mut labels = bcode_metrics::MetricLabels::new();
            labels.insert("operation".to_owned(), timing.operation.to_owned());
            labels.insert("plugin_id".to_owned(), timing.plugin_id);
            labels.insert("schema".to_owned(), timing.schema);
            if let Some(telemetry) = &mut loop_state.telemetry {
                telemetry.record_histogram_with_labels(
                    "tui.plugin_visual.duration_us",
                    timing.duration_micros,
                    labels,
                );
            }
        }
    }
    let prepare_ms = prepare_started.map_or(0, elapsed_millis);
    let theme = render::TuiTheme::for_app(&chat.app);
    let draw_started = loop_state
        .telemetry
        .as_ref()
        .is_some_and(super::telemetry::TuiTelemetry::is_enabled)
        .then(Instant::now);
    // Regional damage assumes the committed chrome layout; a changed layout (a resized
    // composer or status row) repaints in full (F5).
    let chrome_changed = layout != committed_layout;
    let damage = if chrome_changed {
        bmux_tui::damage::Damage::Full
    } else if transcript_drawn_change {
        transcript.with_transcript_damage(damage, terminal.area())
    } else {
        damage
    };
    let regions = damage.retained_regions().to_vec();
    let full_damage = damage.is_full();
    let intersects = |area: bmux_tui::geometry::Rect| {
        full_damage
            || regions
                .iter()
                .any(|region| !area.intersection(*region).is_empty())
    };
    let foreground_owns_canvas = loop_state.foreground_owns_canvas();
    let transcript_style = super::transcript_v2_host::paint::TranscriptPaintStyle {
        background: canvas,
        text: theme.text,
        muted: theme.muted,
        info: theme.info,
        accent: theme.focused,
        focus: theme.selection,
        selection: theme.selection,
        jump_key: &jump_key,
        glow_window,
    };
    // The engine prepares its frame once, before drawing, at the presentation clock (F1, F2);
    // the prepared frame decides whether transcript damage is a pure scroll (F5, BMUX 11).
    let damage = match layout {
        Some(layout)
            if !foreground_owns_canvas
                && intersects(super::transcript_v2_host::paint::transcript_region(layout)) =>
        {
            let region = super::transcript_v2_host::paint::transcript_region(layout);
            let clock = transcript.presentation_frame_clock(terminal.presentation_clock());
            transcript.prepare(region, clock, &transcript_style);
            terminal
                .set_scroll_region_acceleration(bmux_tui::terminal::ScrollRegionAcceleration::Auto);
            if layout.monitor_overlays_body() {
                damage
            } else {
                transcript.frame_damage(damage, terminal.area())
            }
        }
        _ => damage,
    };
    // The status row reports the reading position of the frame just prepared (C2); a changed
    // position repaints the status row with the transcript.
    let (damage, status_damaged) = match layout {
        Some(layout) => transcript.with_status_damage(damage, layout.status(), terminal.area()),
        None => (damage, false),
    };
    let chrome_inputs = render::FrameChrome {
        transcript_position: transcript.status_position(),
    };
    let geometry = loop_state.interactive_surface.as_ref().map(|_| {
        if pinned {
            InteractiveSurfaceGeometry {
                placement: InteractiveSurfacePlacement::Pinned,
                logical_height: interaction_rows.unwrap_or(surface_area.height),
                visible_logical_offset: pinned_offset,
                destination: surface_area,
            }
        } else {
            InteractiveSurfaceGeometry {
                placement: InteractiveSurfacePlacement::Transcript,
                logical_height: interaction_rows.unwrap_or(0),
                visible_logical_offset: 0,
                destination: surface_area,
            }
        }
    });
    // An inline surface is placed from the frame the engine paints (D10), so the geometry is
    // final only after the transcript painted.
    let surface_geometry = std::cell::Cell::new(geometry);
    // Output may fail after emitting image protocol bytes, including at flush.
    // Keep committed residency separate from the candidate and preserve repair debt.
    let compositor = std::cell::RefCell::new(loop_state.markdown_image_compositor.clone());
    let capabilities = loop_state.markdown_image_capabilities.clone();
    let config = loop_state.markdown_image_config.clone();
    let terminal_area = terminal.area();
    let permission_docked = loop_state.permission_dock.is_some();
    let presentation = chat.app.shared_plugin_presentation();
    // A focused page owns the keyboard: the composer presents as unfocused (no cursor).
    chat.app.set_page_keyboard_focus(transcript.page_focused());
    let draw_result = terminal.draw_damage_with_prepared_output_hooks(
        damage,
        |frame| {
            let modal = loop_state.modal_foreground();
            let area = Rect::new(0, 0, frame.area().width, frame.area().height);
            let mut paint_background = |frame: &mut bmux_tui::paint::PaintCx<'_, '_>| {
                if let Some(layout) = layout {
                    // The transcript body and latest bar are the transcript host's.
                    let region = super::transcript_v2_host::paint::transcript_region(layout);
                    if intersects(region) {
                        let now = transcript.now();
                        transcript.paint(region, frame, &transcript_style, now);
                    }
                    // Paint floating chrome over the body before higher-priority overlays.
                    render::render_prepared_damage_with(
                        &mut chat.app,
                        frame,
                        layout,
                        chrome_inputs,
                        |area| {
                            (intersects(area) || (status_damaged && area == layout.status()))
                                && area != layout.body()
                        },
                    );
                    if let Some(component_theme) = &inspector_component_theme {
                        transcript.paint_inspector(frame, &theme, component_theme);
                    }
                    if !pinned && geometry.is_some() {
                        let placed = transcript.inline_interaction_area().map_or_else(
                            || InteractiveSurfaceGeometry {
                                placement: InteractiveSurfacePlacement::Transcript,
                                logical_height: interaction_rows.unwrap_or(0),
                                visible_logical_offset: 0,
                                destination: surface_area,
                            },
                            |area| InteractiveSurfaceGeometry {
                                placement: InteractiveSurfacePlacement::Transcript,
                                logical_height: area.logical_height,
                                visible_logical_offset: area.visible_offset,
                                destination: area.destination,
                            },
                        );
                        surface_geometry.set(Some(placed));
                    }
                }
                paint_interactive_surface(loop_state, surface_geometry.get(), frame);
            };
            // A foreground owning the canvas covers every chat layer, so nothing is painted
            // beneath it: no backdrop buffer is allocated or copied for a full-screen surface.
            if !foreground_owns_canvas {
                if modal && !permission_docked {
                    super::foreground::paint_backdrop(area, frame, paint_background);
                } else {
                    paint_background(frame);
                }
            }
            paint_foreground(chat, loop_state, surface_geometry.get(), frame);
        },
        |prepared| {
            if let Some(presentation) = &presentation {
                presentation.configure_retained_prepared(prepared)?;
            }
            Ok(())
        },
        |writer| compositor.borrow_mut().prepare_output(writer),
        |writer, scene, delta| {
            let mut compositor = compositor.borrow_mut();
            compositor.apply_delta(delta);
            compositor
                .render(
                    writer,
                    scene,
                    bmux_image::compositor::PaneRect {
                        x: terminal_area.x,
                        y: terminal_area.y,
                        w: terminal_area.width,
                        h: terminal_area.height,
                    },
                    &capabilities,
                    &config,
                )
                .map_err(std::io::Error::other)
        },
    );
    // Configuration hooks have completed; the application still retains the selected owner
    // through the root presenter's successful-output acknowledgment.
    drop(presentation);
    let compositor = compositor.into_inner();
    let draw_stats = match draw_result {
        Ok(stats) => {
            loop_state.markdown_image_compositor = compositor;
            stats
        }
        Err(error) => {
            loop_state
                .markdown_image_compositor
                .invalidate_after_failed_output(&compositor);
            return Err(error.into());
        }
    };
    loop_state.interactive_surface_geometry = surface_geometry.get();
    record_frame_telemetry(
        loop_state,
        &draw_stats,
        schedule_delay,
        frame_interval,
        frame_started,
        draw_started,
        prepare_ms,
    );
    Ok((draw_stats, layout))
}

fn paint_launch_dialogs(
    loop_state: &mut ChatLoopState,
    foreground: Option<super::foreground::Foreground>,
    frame: &mut bmux_tui::paint::PaintCx<'_, '_>,
    theme: &render::TuiTheme,
    effective: &BmuxKeyMap,
) {
    if let Some(dialog) = &mut loop_state.child_follow_up
        && foreground == Some(super::foreground::Foreground::ChildFollowUp)
    {
        dialog.paint(frame, theme, effective);
    }
    if let Some(dialog) = &mut loop_state.working_directory_dialog
        && foreground == Some(super::foreground::Foreground::WorkingDirectory)
    {
        super::working_directory_dialog_render::render_dialog_with_keymap(
            dialog, frame, theme, effective,
        );
    }
    if let Some(dialog) = &mut loop_state.worktree_create_dialog
        && foreground == Some(super::foreground::Foreground::Worktree)
    {
        super::wt_create_dialog_render::render_dialog_with_keymap(dialog, frame, theme, effective);
    }
}

fn paint_plugin_foreground(
    chat: &ActiveChat,
    loop_state: &mut ChatLoopState,
    foreground: Option<super::foreground::Foreground>,
    frame: &mut bmux_tui::paint::PaintCx<'_, '_>,
) {
    if let Some(surface) = &mut loop_state.plugin_surface
        && foreground == Some(super::foreground::Foreground::Plugin)
    {
        let area = Rect::new(0, 0, frame.area().width, frame.area().height);
        let plugin_theme = render::plugin_theme_for_app(&chat.app);
        if let Some(active) = surface.surface.as_mut() {
            if let Some(launch) = loop_state.render_launch.clone()
                && let Some(client) = loop_state.foreground_client.clone()
            {
                let host = super::plugin_surface_host::root_host(
                    surface.invalidation.clone(),
                    client,
                    launch,
                    std::sync::Arc::clone(&surface.active_tasks),
                );
                active.render_with_host(area, frame, Some(&plugin_theme), &host);
            } else {
                active.render_with_theme(area, frame, Some(&plugin_theme));
            }
        } else {
            let message = if surface.close_after_drain {
                "Finishing operation safely before closing…"
            } else {
                "Finishing plugin operation… Esc / Ctrl-C requests exit after settlement"
            };
            frame.write_line_with_fallback_style(
                bmux_tui::paint::LocalRect::new(0, 0, frame.area().width, 1),
                &bmux_tui::prelude::Line::from(message),
                bmux_tui::prelude::Style::new(),
            );
        }
    }
}

fn paint_owner_completion_overlay(
    chat: &ActiveChat,
    state: &mut ChatLoopState,
    foreground: Option<super::foreground::Foreground>,
    frame: &mut bmux_tui::paint::PaintCx<'_, '_>,
    theme: &render::TuiTheme,
) {
    if foreground.is_none() || foreground == Some(super::foreground::Foreground::Plugin) {
        super::composer_interaction_render::paint(
            &mut state.composer_interaction,
            chat.app.composer_panel_area(),
            frame,
            theme,
        );
    } else {
        state.composer_interaction.painted_list = None;
        state.composer_interaction.painted_layout = None;
    }
}

fn paint_foreground_pickers(
    chat: &ActiveChat,
    loop_state: &mut ChatLoopState,
    frame: &mut bmux_tui::paint::PaintCx<'_, '_>,
    foreground: Option<super::foreground::Foreground>,
    effective: &super::keymap::BmuxKeyMap,
) {
    let theme = render::TuiTheme::for_app(&chat.app);
    if let Some(picker) = &mut loop_state.appearance_picker
        && foreground == Some(super::foreground::Foreground::Appearance)
    {
        super::appearance_picker_render::render_appearance_picker_with_keymap(
            picker, frame, &theme, effective,
        );
    }
}

/// Compose every foreground surface in the same order for full and temporal frames.
/// Preparation may be skipped; composition must never be skipped.
fn paint_foreground(
    chat: &ActiveChat,
    loop_state: &mut ChatLoopState,
    _geometry: Option<InteractiveSurfaceGeometry>,
    frame: &mut bmux_tui::paint::PaintCx<'_, '_>,
) {
    let foreground = loop_state.foreground();
    let effective = super::keymap::BmuxKeyMap::from_registry(chat.app.shared_effective_keymap());
    if loop_state.modal_foreground() {
        frame.set_cursor(bmux_tui::geometry::Point::new(0, 0), false);
        frame.set_focus_scope(Some(bmux_tui::hit::HitId::new("bcode.foreground")));
    }
    let theme = render::TuiTheme::for_app(&chat.app);
    paint_owner_completion_overlay(chat, loop_state, foreground, frame, &theme);
    if let Some(slash_palette) = &loop_state.slash_palette
        && foreground == Some(super::foreground::Foreground::Slash)
    {
        slash_palette_render::render_palette(
            slash_palette,
            chat.app.composer_content_area(),
            frame,
            &theme,
            chat.app.presented_theme().unit_chrome.menus,
        );
    }
    if let Some(palette) = &mut loop_state.palette
        && foreground == Some(super::foreground::Foreground::Commands)
    {
        command_palette_render::render_palette(palette, frame, &theme);
    }
    paint_foreground_configurator(chat, loop_state, frame, &effective);
    paint_foreground_pickers(chat, loop_state, frame, foreground, &effective);
    if let Some(review) = &mut loop_state.workspace_review
        && foreground == Some(super::foreground::Foreground::Permission)
    {
        review.paint(frame, &theme, &effective);
    } else if let Some(dialog) = &mut loop_state.permission_dialog
        && foreground == Some(super::foreground::Foreground::Permission)
    {
        if let Some(dock) = loop_state.permission_dock {
            let numbered = chat.app.presented_theme().unit_chrome.dialogs.actions
                == bcode_tui_theme::chrome::DialogActions::Numbered;
            permission_dialog_render::DockedDialog::new(dialog, dock.width, &theme, numbered)
                .paint(dock, frame, &theme, numbered);
        } else {
            permission_dialog_render::render_permission_dialog(dialog, frame, &theme);
        }
        dialog.note_painted();
    }
    if let Some(dialog) = &loop_state.thinking_dialog
        && foreground == Some(super::foreground::Foreground::Thinking)
    {
        thinking_dialog_render::render_thinking_dialog_with_keymap(
            dialog, frame, &theme, &effective,
        );
    }
    if let Some(dialog) = &mut loop_state.timeline_dialog
        && foreground == Some(super::foreground::Foreground::Timeline)
    {
        timeline_dialog_render::render_timeline_dialog_with_keymap(
            dialog, frame, &theme, &effective,
        );
    }
    if let Some(dialog) = &mut loop_state.jobs_dialog
        && foreground == Some(super::foreground::Foreground::Jobs)
    {
        super::jobs_dialog_render::render_jobs_dialog(dialog, frame, &theme, &effective);
    }
    if let Some(picker) = &mut loop_state.session_picker
        && foreground == Some(super::foreground::Foreground::Sessions)
    {
        let _changed = picker.set_waiting(chat.app.attention().sessions());
        super::session_picker_render::render_picker_with_keymap(picker, frame, &theme, &effective);
    }
    paint_plugin_foreground(chat, loop_state, foreground, frame);
    if foreground == Some(super::foreground::Foreground::Plugin) {
        super::composer_interaction_render::paint(
            &mut loop_state.composer_interaction,
            chat.app.composer_panel_area(),
            frame,
            &theme,
        );
    }
    if let Some(open) = &mut loop_state.model_switcher
        && foreground == Some(super::foreground::Foreground::Model)
    {
        let switcher_theme =
            super::model_switcher::SwitcherTheme::from_presented(&chat.app.presented_theme());
        let area = bmux_tui::geometry::Rect::new(0, 0, frame.area().width, frame.area().height);
        open.switcher.paint(&switcher_theme, area, frame);
    }
    if let Some(picker) = &mut loop_state.auth_pool_picker
        && foreground == Some(super::foreground::Foreground::AuthPool)
    {
        super::auth_pool_picker_render::render_auth_pool_picker_with_keymap(
            picker, frame, &theme, &effective,
        );
    }
    if let Some(picker) = &mut loop_state.skill_picker
        && foreground == Some(super::foreground::Foreground::Skill)
    {
        super::skill_picker_render::render_skill_picker_with_keymap(
            picker, frame, &theme, &effective,
        );
    }
    paint_launch_dialogs(loop_state, foreground, frame, &theme, &effective);
}

/// The docked layout of the permission dialog in the foreground, when the theme docks dialogs.
fn docked_permission_dialog(
    chat: &ActiveChat,
    loop_state: &ChatLoopState,
    width: u16,
) -> Option<permission_dialog_render::DockedDialog> {
    let theme = render::TuiTheme::for_app(&chat.app);
    let dialogs = chat.app.presented_theme().unit_chrome.dialogs;
    if loop_state.workspace_review.is_some()
        || dialogs.placement != bcode_tui_theme::chrome::DialogPlacement::Docked
        || loop_state.foreground() != Some(super::foreground::Foreground::Permission)
    {
        return None;
    }
    let dialog = loop_state.permission_dialog.as_ref()?;
    Some(permission_dialog_render::DockedDialog::new(
        dialog,
        width,
        &theme,
        dialogs.actions == bcode_tui_theme::chrome::DialogActions::Numbered,
    ))
}

fn paint_foreground_configurator(
    chat: &ActiveChat,
    loop_state: &mut ChatLoopState,
    frame: &mut bmux_tui::paint::PaintCx<'_, '_>,
    keymap: &BmuxKeyMap,
) {
    let foreground = loop_state.foreground();
    let theme = render::TuiTheme::for_app(&chat.app);
    if let Some(configurator) = &mut loop_state.streaming_configurator
        && foreground == Some(super::foreground::Foreground::Streaming)
    {
        let geometry = super::streaming_configurator_render::streaming_configurator_geometry(
            configurator,
            Rect::new(0, 0, frame.area().width, frame.area().height),
            &theme,
        );
        configurator.commit_geometry(geometry);
        super::streaming_configurator_render::render_streaming_configurator_with_keymap(
            configurator,
            frame,
            &theme,
            keymap,
        );
    }
}

fn paint_interactive_surface(
    loop_state: &mut ChatLoopState,
    geometry: Option<InteractiveSurfaceGeometry>,
    frame: &mut bmux_tui::paint::PaintCx<'_, '_>,
) {
    let covered = loop_state.foreground().is_some();
    if let Some(surface) = &mut loop_state.interactive_surface
        && let Some(geometry) = geometry
        && !geometry.destination.is_empty()
    {
        if geometry.placement == InteractiveSurfacePlacement::Pinned {
            frame.fill(
                bmux_tui::paint::LocalRect::terminal(geometry.destination),
                " ",
                bmux_tui::prelude::Style::new(),
            );
        }
        surface.render_slice(
            geometry.logical_height,
            geometry.visible_logical_offset,
            geometry.destination,
            frame,
        );
        if !covered {
            let first = geometry.visible_logical_offset;
            let end = first
                .saturating_add(geometry.destination.height)
                .min(geometry.logical_height);
            surface.note_painted(&(first..end), geometry.destination.width);
        }
    }
}

fn record_frame_telemetry(
    loop_state: &mut ChatLoopState,
    draw_stats: &bmux_tui::terminal::DrawStats,
    schedule_delay: Duration,
    frame_interval: Option<Duration>,
    frame_started: Option<Instant>,
    draw_started: Option<Instant>,
    prepare_ms: u64,
) {
    if let Some(telemetry) = &mut loop_state.telemetry {
        telemetry.record_histogram(
            "tui.frame.changed_cells",
            u64::try_from(draw_stats.changed_cells).unwrap_or(u64::MAX),
        );
    }
    if draw_stats.full_repaint
        && let Some(telemetry) = &mut loop_state.telemetry
    {
        telemetry.add_counter("tui.frame.full_repaint_total", 1);
    }
    let draw_ms = draw_started.map_or(0, elapsed_millis);
    let total_ms = frame_started.map_or(0, elapsed_millis);
    if let Some(telemetry) = &mut loop_state.telemetry {
        telemetry.add_counter("tui.frame.total", 1);
    }
    let frame_budget_ms = frame_interval.map_or(u64::MAX, |interval| {
        u64::try_from(interval.as_millis()).unwrap_or(u64::MAX)
    });
    if total_ms >= frame_budget_ms
        && let Some(telemetry) = &mut loop_state.telemetry
    {
        telemetry.add_counter("tui.frame.over_budget_total", 1);
    }
    let frame_index = loop_state.frame_index;
    loop_state.frame_index = loop_state.frame_index.wrapping_add(1);
    if frame_index.is_multiple_of(16) || total_ms >= frame_budget_ms {
        if let Some(telemetry) = &mut loop_state.telemetry {
            telemetry.record_histogram("tui.frame.prepare_ms", prepare_ms);
        }
        if let Some(telemetry) = &mut loop_state.telemetry {
            telemetry.record_histogram("tui.frame.draw_ms", draw_ms);
        }
        if let Some(telemetry) = &mut loop_state.telemetry {
            telemetry.record_histogram("tui.frame.total_ms", total_ms);
        }
        if let Some(telemetry) = &mut loop_state.telemetry {
            telemetry.record_histogram(
                "tui.frame.schedule_delay_ms",
                u64::try_from(schedule_delay.as_millis()).unwrap_or(u64::MAX),
            );
        }
    }
}

fn elapsed_millis(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn interactive_surface_height(surface: &mut InteractiveSurfaceState, viewport: Rect) -> u16 {
    let preferred = surface.preferred_height(viewport.width);
    let maximum = viewport.height.saturating_mul(2).div_ceil(3);
    preferred
        .min(maximum)
        .min(viewport.height.saturating_sub(1))
}

#[derive(Debug, Default)]
struct RequestDraftHandoff {
    deferred: VecDeque<history_flow::SessionStreamUpdate>,
    awaiting_paint: BTreeSet<String>,
}

impl RequestDraftHandoff {
    fn observe_applied(&mut self, tool_call_id: Option<String>, changed: bool) {
        if changed && let Some(tool_call_id) = tool_call_id {
            self.awaiting_paint.insert(tool_call_id);
        }
    }

    fn blocks_session_stream(&self) -> bool {
        !self.awaiting_paint.is_empty()
    }

    fn mark_painted(&mut self) {
        self.awaiting_paint.clear();
    }

    fn clear(&mut self) {
        self.deferred.clear();
        self.awaiting_paint.clear();
    }
}

fn request_handoff_paint_id(update: &history_flow::SessionStreamUpdate) -> Option<&str> {
    let history_flow::SessionStreamUpdate::Event(event) = update else {
        return None;
    };
    match event.as_ref() {
        BcodeEvent::SessionLive(event) => match &event.kind {
            bcode_session_models::SessionLiveEventKind::ToolRequestDraft { event }
                if !matches!(
                    event.operation,
                    bcode_session_models::ToolRequestDraftOperation::Remove { .. }
                ) =>
            {
                Some(event.tool_call_id.as_str())
            }
            _ => None,
        },
        BcodeEvent::Session(event) => match &event.kind {
            bcode_session_models::SessionEventKind::ToolCallRequested { tool_call_id, .. }
            | bcode_session_models::SessionEventKind::PositionedToolCallRequested {
                tool_call_id,
                ..
            } => Some(tool_call_id.as_str()),
            _ => None,
        },
        _ => None,
    }
}

fn handle_artifact_completion(
    chat: &ActiveChat,
    loop_state: &mut ChatLoopState,
    completion: ActiveArtifactFetchCompletion,
) -> bool {
    let presentation = chat.app.plugin_presentation();
    let Some(stream) = &mut loop_state.artifact_stream else {
        return false;
    };
    let changed = stream.handle_completion(chat.viewing_session_id(), completion, |chunk| {
        presentation.map_or_else(
            || Err("plugin presentation unavailable".to_owned()),
            |presentation| presentation.deliver_artifact_chunk(chunk),
        )
    });
    settle_artifacts(presentation, stream) || changed
}

/// Take what adapters of loaded frontends did with artifact bytes, and whether they answered
/// for viewports. Returns whether what cards show changed.
pub fn take_frontend_artifact_answers(chat: &ActiveChat, loop_state: &mut ChatLoopState) -> bool {
    let Some(presentation) = chat.app.plugin_presentation() else {
        return false;
    };
    if presentation.take_viewport_answers() {
        loop_state.viewport_input_retry_at = Instant::now();
    }
    let answers = presentation.take_artifact_answers();
    let Some(stream) = &mut loop_state.artifact_stream else {
        return false;
    };
    let mut changed = false;
    for (chunk, taken) in answers {
        changed |= stream.handle_answer(&chunk, taken);
        changed |= settle_artifacts(Some(presentation), stream);
    }
    changed
}

/// Bring the notes of failed recordings up to date. Returns whether there are any.
fn settle_artifacts(
    presentation: Option<&super::plugin_tui::PluginTuiPresentation>,
    stream: &ArtifactStreamCoordinator,
) -> bool {
    let failures = stream.failed_invocations();
    if let Some(presentation) = presentation {
        for invocation_id in stream.recovered_invocations() {
            presentation.clear_artifact_failure(&invocation_id);
        }
        for invocation_id in &failures {
            presentation.mark_artifact_unavailable(invocation_id);
        }
    }
    !failures.is_empty()
}

fn absorb_session_stream_update(
    chat: &mut ActiveChat,
    loop_state: &mut ChatLoopState,
    update: history_flow::SessionStreamUpdate,
) -> bool {
    match update {
        history_flow::SessionStreamUpdate::QueueUnavailable { session_id } => {
            if chat.viewing_session_id() != Some(session_id) {
                return false;
            }
            chat.app.set_submission_queue_unavailable();
            true
        }
        history_flow::SessionStreamUpdate::QueueStatus { session_id, status } => {
            if chat.viewing_session_id() != Some(session_id) {
                return false;
            }
            chat.app.set_submission_queue(*status);
            true
        }
        history_flow::SessionStreamUpdate::Submission { session_id, record } => {
            if chat.viewing_session_id() != Some(session_id) {
                return false;
            }
            chat.app
                .apply_submission_records(std::slice::from_ref(&record));
            true
        }
        history_flow::SessionStreamUpdate::Event(event) => {
            absorb_bcode_event(chat, loop_state, *event)
        }
        history_flow::SessionStreamUpdate::ResyncStarted { session_id }
            if chat.attached_session_id() == Some(session_id) =>
        {
            if let Some(telemetry) = &mut loop_state.telemetry {
                telemetry.add_counter("tui.session_view.resync_started_total", 1);
            }
            // The stream connection is dropped for replacement while identity stays valid, so the
            // view is stale but session-scoped commands remain dispatchable.
            chat.mark_stream_detached(session_id);
            chat.app.set_status("Reconnecting session view…".to_owned());
            true
        }
        history_flow::SessionStreamUpdate::Resynchronized {
            session_id,
            attached,
        } if chat.attached_session_id() == Some(session_id) => {
            chat.mark_attached(session_id);
            apply_session_stream_resynchronization(chat, loop_state, &attached);
            true
        }
        history_flow::SessionStreamUpdate::ManagedOwnershipLost { session_id }
            if chat.attached_session_id() == Some(session_id) =>
        {
            chat.mark_stream_detached(session_id);
            // Why the agent could not be started again stays there.
            if !chat.app.managed_resume_unavailable() {
                chat.app
                    .set_status("Bcode was restarted; starting the agent again…".to_owned());
            }
            true
        }
        history_flow::SessionStreamUpdate::Following {
            session_id,
            following,
        } if chat.viewing_session_id() == Some(session_id) => {
            chat.app.set_status(
                match following {
                    history_flow::Following::OtherBuild => {
                        "Running in another Bcode build; showing its progress read-only"
                    }
                    history_flow::Following::NewerBuild => {
                        "Updated by a newer Bcode build; open it with the current build"
                    }
                    history_flow::Following::Incomplete => {
                        "Some progress could not be followed; reopen the session to see all of it"
                    }
                }
                .to_owned(),
            );
            true
        }
        history_flow::SessionStreamUpdate::ResyncStarted { .. }
        | history_flow::SessionStreamUpdate::ManagedOwnershipLost { .. }
        | history_flow::SessionStreamUpdate::ManagedObservationRefused { .. }
        | history_flow::SessionStreamUpdate::Resynchronized { .. }
        | history_flow::SessionStreamUpdate::Following { .. } => false,
    }
}

fn apply_session_stream_resynchronization(
    chat: &mut ActiveChat,
    loop_state: &mut ChatLoopState,
    attached: &bcode_client::AttachedSessionHistory,
) {
    chat.app.replace_session_history(&attached.history);
    chat.app.apply_submission_records(&attached.submissions);
    chat.app.apply_session_summary(&attached.session);
    chat.app.apply_usage_summary(&attached.usage_summary);
    chat.agents
        .apply_runtime_selection(&mut chat.app, attached.runtime_selection.clone());
    // A live mode change may have been missed while resynchronizing.
    loop_state.bypass.resynced();

    if let Some(stream) = &mut loop_state.artifact_stream {
        stream.reset_session(attached.session.id);
    }
    let presentation = chat.app.plugin_presentation();
    for event in &attached.history {
        if let Some(stream) = &mut loop_state.artifact_stream {
            stream.observe_finalized_artifact(
                event.session_id,
                event.sequence,
                &event.kind,
                |producer_plugin_id, schema, schema_version, reference_key, content_type| {
                    presentation.is_some_and(|presentation| {
                        presentation.accepts_artifact_reference(
                            producer_plugin_id,
                            schema,
                            schema_version,
                            reference_key,
                            content_type,
                        )
                    })
                },
            );
        }
    }
    loop_state.interactive_surface = None;
    loop_state.interactive_surface_queue.clear();
    chat.replace_effect(TuiEffect::LoadSessionStatus {
        session_id: attached.session.id,
    });
    chat.replace_effect(TuiEffect::ListPermissions);
    if let Some(telemetry) = &mut loop_state.telemetry {
        telemetry.add_counter("tui.session_view.resync_completed_total", 1);
    }
    chat.app
        .set_status("Session view resynchronized".to_owned());
}

pub fn absorb_session_live_event(
    app: &mut super::app::BmuxApp,
    artifact_stream: &mut ArtifactStreamCoordinator,
    event: &bcode_session_models::SessionLiveEvent,
) {
    app.absorb_session_live_event(event);
    let invocation_id = match &event.kind {
        bcode_session_models::SessionLiveEventKind::ToolContributionPlaced { envelope } => {
            Some(envelope.contribution.invocation_id.as_str())
        }
        bcode_session_models::SessionLiveEventKind::ToolPresentationUpdated { update } => {
            Some(update.invocation_id.as_str())
        }
        _ => None,
    };
    if invocation_id.is_some_and(|invocation_id| app.tool_invocation_is_terminal(invocation_id)) {
        return;
    }
    let presentation = app.plugin_presentation();
    artifact_stream.observe_session_live_artifact(
        event.session_id,
        &event.kind,
        |producer_plugin_id, schema, schema_version, reference_key, content_type| {
            presentation.is_some_and(|presentation| {
                presentation.accepts_artifact_reference(
                    producer_plugin_id,
                    schema,
                    schema_version,
                    reference_key,
                    content_type,
                )
            })
        },
    );
}

fn absorb_bcode_event(
    chat: &mut ActiveChat,
    loop_state: &mut ChatLoopState,
    event: BcodeEvent,
) -> bool {
    match event {
        BcodeEvent::Session(event) if Some(event.session_id) == chat.viewing_session_id() => {
            chat.app
                .observe_interactive_use(event.session_id, &event.kind);
            let presentation = chat.app.plugin_presentation();
            if let Some(stream) = &mut loop_state.artifact_stream {
                stream.observe_finalized_artifact(
                    event.session_id,
                    event.sequence,
                    &event.kind,
                    |producer_plugin_id, schema, schema_version, reference_key, content_type| {
                        presentation.is_some_and(|presentation| {
                            presentation.accepts_artifact_reference(
                                producer_plugin_id,
                                schema,
                                schema_version,
                                reference_key,
                                content_type,
                            )
                        })
                    },
                );
            }
            if let SessionEventKind::AgentChanged { agent_id } = &event.kind {
                tracing::info!(target: "bcode_tui::agent", session = %event.session_id, sequence = event.sequence, ?agent_id, "received session agent");
                chat.agents.observe_agent(&mut chat.app, agent_id.clone());
            } else {
                if matches!(event.kind, SessionEventKind::PermissionRequested { .. }) {
                    chat.replace_effect(TuiEffect::ListPermissions);
                }
                if matches!(
                    event.kind,
                    SessionEventKind::PermissionRequested { .. }
                        | SessionEventKind::PermissionResolved { .. }
                ) {
                    chat.app.attention_mut().request_soon(Instant::now());
                }
                // The end of a skill can change who sets the model without changing the model.
                if matches!(
                    event.kind,
                    SessionEventKind::ModelChanged { .. }
                        | SessionEventKind::SkillDeactivated { .. }
                ) {
                    ChatLoopState::queue_effect_cancellation(
                        chat,
                        TuiEffect::LoadSessionStatus {
                            session_id: event.session_id,
                        },
                    );
                    chat.replace_effect(TuiEffect::LoadSessionModelStatus {
                        session_id: event.session_id,
                    });
                }
                if matches!(
                    event.kind,
                    SessionEventKind::RalphLifecycle { .. }
                        | SessionEventKind::PluginStatusNote { .. }
                        | SessionEventKind::InertHistory { .. }
                ) {
                    chat.replace_effect(TuiEffect::LoadPluginStatus {
                        session_id: event.session_id,
                    });
                }
                if let SessionEventKind::PermissionResolved { permission_id, .. } = &event.kind
                    && loop_state
                        .permission_dialog
                        .as_ref()
                        .is_some_and(|dialog| dialog.permission_id() == permission_id)
                {
                    loop_state.permission_dialog = None;
                    chat.replace_effect(TuiEffect::ListPermissions);
                }
                chat.app.absorb_session_event(&event);
                let plugins = chat.app.plugin_presentation();
                observe_interactive_surface_event(loop_state, plugins, &event.kind);
            }
            true
        }
        BcodeEvent::SessionLive(event) if Some(event.session_id) == chat.viewing_session_id() => {
            if let Some(stream) = &mut loop_state.artifact_stream {
                absorb_session_live_event(&mut chat.app, stream, &event);
            } else {
                chat.app.absorb_session_live_event(&event);
            }
            true
        }
        BcodeEvent::RuntimeWork(event) if Some(event.session_id) == chat.viewing_session_id() => {
            chat.app.absorb_session_event(&event);
            true
        }
        BcodeEvent::Session(_)
        | BcodeEvent::SessionLive(_)
        | BcodeEvent::RuntimeWork(_)
        | BcodeEvent::SessionViewResyncRequired { .. }
        | BcodeEvent::SessionCatalogUpdated { .. }
        | BcodeEvent::ClientToolInvocation(_)
        | BcodeEvent::ClientToolCancelled { .. }
        | BcodeEvent::ClientToolClaimLost { .. }
        | BcodeEvent::SessionSubscription(_)
        | BcodeEvent::DaemonShutdown { .. } => false,
    }
}

fn interaction_surface_request(
    presentation: Option<&super::plugin_tui::PluginTuiPresentation>,
    interaction: &bcode_session_view_models::InteractionViewSummary,
) -> Option<InteractiveSurfaceRequest> {
    if interaction.resolved {
        return None;
    }
    let adapter = presentation?.interaction_adapter(
        interaction.producer_id.as_deref()?,
        interaction.exchange_schema.as_deref()?,
        interaction.exchange_schema_version?,
    )?;
    let surface_kind = adapter.tui_surface_kind?;
    Some(InteractiveSurfaceRequest::new(
        interaction.interaction_id.clone(),
        surface_kind,
        interaction
            .snapshot
            .clone()
            .unwrap_or(serde_json::Value::Null)
            .to_string(),
    ))
}

fn tool_exchange_surface_request(
    presentation: Option<&super::plugin_tui::PluginTuiPresentation>,
    request: &bcode_session_models::ToolExchangeRequest,
) -> Option<InteractiveSurfaceRequest> {
    let adapter = presentation?.interaction_adapter(
        &request.producer_id,
        &request.schema,
        request.schema_version,
    )?;
    Some(InteractiveSurfaceRequest::new(
        request.exchange_id.clone(),
        adapter.tui_surface_kind?,
        request.payload.to_string(),
    ))
}

fn apply_session_open_progress(
    chat: &mut ActiveChat,
    snapshot: &bcode_session_models::SessionOpenOperationSnapshot,
) -> bool {
    if chat.opening_session_id() != Some(snapshot.session_id) {
        return false;
    }
    if chat
        .opening_session_progress
        .as_ref()
        .is_some_and(|current| {
            current.operation_id == snapshot.operation_id && current.revision >= snapshot.revision
        })
    {
        return false;
    }
    chat.opening_session_progress = Some(snapshot.clone());
    chat.app.set_status(session_open_progress_status(snapshot));
    true
}

fn session_open_progress_status(
    snapshot: &bcode_session_models::SessionOpenOperationSnapshot,
) -> String {
    if matches!(
        snapshot.outcome,
        Some(bcode_session_models::SessionOpenTerminalOutcome::Ready)
    ) {
        return "Session storage validated; attaching writable runtime…".to_owned();
    }
    let epoch = snapshot.source_writer_epoch.map_or_else(
        || format!("epoch {}", snapshot.target_writer_epoch),
        |source| format!("epoch {source} → {}", snapshot.target_writer_epoch),
    );
    match (
        snapshot.progress.completed_units,
        snapshot.progress.total_units,
        snapshot.progress.unit,
    ) {
        (Some(completed), Some(total), Some(unit)) if total > 0 => {
            let filled = usize::try_from(completed.saturating_mul(12) / total)
                .unwrap_or(12)
                .min(12);
            let bar = format!("{}{}", "█".repeat(filled), "░".repeat(12 - filled));
            let units = match unit {
                bcode_session_models::SessionMigrationProgressUnit::Bytes => {
                    format!("{} / {}", readable_bytes(completed), readable_bytes(total))
                }
                bcode_session_models::SessionMigrationProgressUnit::Files => {
                    format!("{completed} / {total} files")
                }
                bcode_session_models::SessionMigrationProgressUnit::Events => {
                    format!("{completed} / {total} events")
                }
            };
            format!(
                "Upgrading session ({epoch}) · {} · {bar} {units}",
                snapshot.progress.message
            )
        }
        _ => format!(
            "{} Upgrading session ({epoch}) · {}",
            migration_spinner_frame(),
            snapshot.progress.message
        ),
    }
}

#[cfg(test)]
pub fn test_session_open_progress_status(
    snapshot: &bcode_session_models::SessionOpenOperationSnapshot,
) -> String {
    session_open_progress_status(snapshot)
}

fn readable_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    if bytes >= MIB {
        format_decimal_unit(bytes, MIB, "MiB")
    } else if bytes >= KIB {
        format_decimal_unit(bytes, KIB, "KiB")
    } else {
        format!("{bytes} B")
    }
}

fn format_decimal_unit(value: u64, divisor: u64, suffix: &str) -> String {
    let whole = value / divisor;
    let tenth = value % divisor * 10 / divisor;
    format!("{whole}.{tenth} {suffix}")
}

fn migration_spinner_frame() -> &'static str {
    const FRAMES: [&str; 4] = ["◐", "◓", "◑", "◒"];
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis());
    let index = usize::try_from((elapsed / 100) % FRAMES.len() as u128).unwrap_or(0);
    FRAMES[index]
}

fn reconcile_interactive_surfaces(
    loop_state: &mut ChatLoopState,
    presentation: Option<&super::plugin_tui::PluginTuiPresentation>,
    interactions: &[bcode_session_view_models::InteractionViewSummary],
) {
    let pending_ids = interactions
        .iter()
        .filter(|interaction| !interaction.resolved)
        .map(|interaction| interaction.interaction_id.clone())
        .collect::<BTreeSet<_>>();
    if loop_state
        .interactive_surface
        .as_ref()
        .is_some_and(|surface| !pending_ids.contains(surface.interaction_id()))
    {
        loop_state.interactive_surface = None;
    }
    loop_state.interactive_surface_queue.retain(&pending_ids);
    let active_id = loop_state
        .interactive_surface
        .as_ref()
        .map(InteractiveSurfaceState::interaction_id);
    for request in interactions
        .iter()
        .filter_map(|interaction| interaction_surface_request(presentation, interaction))
    {
        loop_state
            .interactive_surface_queue
            .enqueue(request, active_id);
    }
}

fn observe_interactive_surface_event(
    loop_state: &mut ChatLoopState,
    presentation: Option<&super::plugin_tui::PluginTuiPresentation>,
    event: &SessionEventKind,
) {
    match event {
        SessionEventKind::ToolExchangeRequested { request } => {
            if let Some(request) = tool_exchange_surface_request(presentation, request) {
                let active_id = loop_state
                    .interactive_surface
                    .as_ref()
                    .map(InteractiveSurfaceState::interaction_id);
                loop_state
                    .interactive_surface_queue
                    .enqueue(request, active_id);
            }
        }
        SessionEventKind::ToolExchangeResolved { event } => {
            loop_state
                .interactive_surface_queue
                .remove(&event.exchange_id);
            if loop_state
                .interactive_surface
                .as_ref()
                .is_some_and(|surface| surface.interaction_id() == event.exchange_id)
            {
                loop_state.interactive_surface = None;
            }
        }
        _ => {}
    }
}

fn agent_selection_status(chat: &ActiveChat, agent_name: &str) -> String {
    if matches!(chat.app.activity(), ActivityState::Idle) {
        format!("agent {agent_name} selected")
    } else {
        format!("agent {agent_name} selected for next message")
    }
}

pub fn cycle_session_agent(chat: &mut ActiveChat) {
    if chat.agents.is_empty() {
        chat.app
            .set_status("Agent metadata is still loading".to_owned());
        return;
    }
    let current_agent_id = chat
        .app
        .pending_agent_id()
        .unwrap_or_else(|| chat.app.current_agent_id());
    let Some(agent) = chat.agents.next_agent(current_agent_id) else {
        chat.app.set_status("no agents available".to_owned());
        return;
    };
    let agent_id = agent.id.clone();
    let agent_name = agent.name.clone();
    let agent_accent = agent.accent.clone();
    tracing::info!(target: "bcode_tui::agent", session = ?chat.app.session_id(), ?agent_id, "agent selected by cycling");
    select_session_agent(chat, agent_id, &agent_name, agent_accent);
}

fn select_session_agent(
    chat: &mut ActiveChat,
    agent_id: String,
    agent_name: &str,
    agent_accent: Option<String>,
) {
    // The first receipt creates the session and commits the agent sent with it.
    // A choice made while it is on its way already belongs to the next message.
    if chat.app.session_id().is_some() || chat.app.awaits_receipt() {
        chat.app.set_pending_agent(agent_id, agent_accent);
        chat.app
            .set_status(agent_selection_status(chat, agent_name));
        // A managed conversation needs the catalog to map a read-only agent to plan mode.
        if chat.agents.is_empty() {
            chat.start_effect(TuiEffect::LoadAgentCatalog);
        }
    } else {
        chat.app.set_current_agent(agent_id, agent_accent);
        chat.app.set_status(format!("agent set to {agent_name}"));
    }
}

#[cfg(test)]
mod scheduler_tests {
    use super::*;

    fn managed_test_chat() -> ActiveChat {
        let session_id = bcode_session_models::SessionId::new();
        let (event_sender, event_receiver) = super::super::history_flow::session_stream_channel();
        ActiveChat {
            app: super::super::app::BmuxApp::new_with_history(Some(session_id), &[], &[]),
            agents: super::super::session_flow::AgentCatalog::default(),
            attachment: super::super::session_flow::ChatSessionAttachment::Attached { session_id },
            event_sender,
            event_receiver,
            event_task: None,
            opening_session_progress: None,
            pending_effects: super::super::effects::TuiEffectQueue::default(),
        }
    }

    #[tokio::test]
    async fn a_model_is_asked_for_once_when_the_agent_of_the_history_is_gone() {
        use super::super::effects::ExternalAgentStanding as Standing;
        let client = BcodeClient::new(bcode_ipc::IpcEndpoint::unix_socket("/nonexistent/bcode"));
        let mut state = ChatLoopState::new(&client, &client, false);
        let mut chat = managed_test_chat();
        let session_id = chat.attached_session_id().unwrap();
        let status = |external_agent| super::super::effects::SessionStatusHydration {
            model: None,
            active_skills: None,
            runtime_work: None,
            interactions: None,
            plugin_status: Vec::new(),
            external_agent,
            error: None,
        };
        let agent = Some("Example Agent");
        for known in [None, Some(Standing::Bound), Some(Standing::Starting)] {
            apply_session_status_result(&mut chat, &mut state, session_id, status(known));
            assert!(!state.ask_for_model_after(&mut chat, agent), "{known:?}");
        }
        let gone = || status(Some(Standing::None));
        apply_session_status_result(&mut chat, &mut state, session_id, gone());
        let own = state.ask_for_model_after(&mut chat, None);
        assert!(!own, "no agent is in the history, or not yet");
        // Typed before anybody knew that the agent is gone, so it was meant for that one.
        let enter = Event::Key(bmux_keyboard::KeyStroke::simple(
            bmux_keyboard::KeyCode::Enter,
        ));
        state.typed_ahead.push(enter);
        assert!(state.ask_for_model_after(&mut chat, agent));
        assert!(chat.app.agent_is_gone());
        assert_eq!(state.typed_ahead.next(), Some(Event::Paste("\n".into())));
        apply_session_status_result(&mut chat, &mut state, session_id, gone());
        assert!(!state.ask_for_model_after(&mut chat, agent), "told before");
        let told = (chat.app.ephemeral_notices())
            .filter(|notice| notice.text().contains("Example Agent cannot go on"))
            .count();
        assert_eq!(told, 1);

        // A chosen model ends that, also before the history tells of it.
        let set = TuiEffectResult::SetSessionModel {
            session_id,
            effort: None,
            provider_plugin_id: None,
            model_id: "chosen".into(),
            result: Ok(()),
        };
        let mut settings = super::TuiRuntimeSettings::bootstrap(std::path::PathBuf::from("."), &[]);
        let mut drafts = super::DraftAutosave::new(".".into(), String::new());
        super::apply_effect_result_with_frontend(
            &mut settings,
            &mut chat,
            &mut drafts,
            &mut state,
            set,
            None,
        );
        assert!(!chat.app.agent_is_gone());
        apply_session_status_result(&mut chat, &mut state, session_id, gone());
        assert!(!state.ask_for_model_after(&mut chat, agent));
        drop(chat);
    }

    /// The start would go on alone and leave a second conversation of the agent.
    #[tokio::test]
    async fn a_session_elsewhere_waits_until_the_agent_here_has_started() {
        let mut chat = managed_test_chat();
        let mut state = ChatLoopState::new_access(None, None, None, false);
        let open = || crate::execution_flow::OpenElsewhere {
            place: "big".into(),
            arguments: Vec::new(),
        };
        chat.app.begin_agent_start(crate::agent_start::ChosenAgent {
            label: "Example".into(),
            model: "Large".into(),
        });
        request_elsewhere(&mut chat, &mut state, open());
        assert!(state.execution_picker.is_none());
        let status = chat.app.status();
        assert!(status.contains("Example is still starting"), "{status}");
        chat.app.fail_agent_start("the program is missing");
        request_elsewhere(&mut chat, &mut state, open());
        // The conversation is left for that session and nothing else, and is what comes back.
        let request = state.execution_picker.take().expect("it is left");
        assert_eq!(
            request.pending,
            Some(crate::execution_flow::PendingSwitch::Elsewhere(open()))
        );
        assert_eq!(request.session_id, chat.attached_session_id());
        drop(chat);
    }

    #[test]
    fn unsupported_steering_restores_the_unsent_draft_without_retry() {
        let mut chat = managed_test_chat();
        chat.app
            .set_managed_execution(chat.attached_session_id().unwrap());
        chat.app.replace_composer_with("adjust this");
        chat.app.stage_submission();
        let id = chat.app.pending_submissions()[0].id().clone();
        let text = chat.app.take_pending_submission();
        apply_submit_message_result(
            &mut chat,
            &id,
            &text,
            Err(ClientError::Protocol(
                "Exact steering unsupported; queue a follow-up instead".into(),
            )),
        );
        assert_eq!(chat.app.composer().text(), "adjust this");
        assert!(chat.app.status().contains("queue a follow-up"));
        assert_eq!(chat.app.pending_submissions().len(), 0);
        assert!(chat.pending_effects.drain_runtime().0.is_empty());
        drop(chat);
    }

    #[tokio::test]
    async fn the_end_of_a_skill_reloads_who_sets_the_model() {
        let client = BcodeClient::new(bcode_ipc::IpcEndpoint::unix_socket("/nonexistent/bcode"));
        let mut loop_state = ChatLoopState::new(&client, &client, false);
        let mut chat = managed_test_chat();
        let current = chat.attached_session_id().unwrap();
        absorb_bcode_event(
            &mut chat,
            &mut loop_state,
            BcodeEvent::Session(bcode_session_models::SessionEvent {
                schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
                sequence: 1,
                timestamp_ms: 1,
                session_id: current,
                provenance: None,
                kind: SessionEventKind::SkillDeactivated {
                    skill_id: bcode_skill_models::SkillId::new("review"),
                    deactivated_at_ms: 1,
                },
            }),
        );
        assert!(
            chat.pending_effects
                .contains_effect(&TuiEffect::LoadSessionModelStatus {
                    session_id: current,
                })
        );
        drop(chat);
    }

    #[test]
    fn model_conflict_only_refreshes_the_visible_session_without_retry() {
        let mut chat = managed_test_chat();
        let current = chat.attached_session_id().unwrap();
        for id in [bcode_session_models::SessionId::new(), current] {
            apply_set_session_model_result(
                &mut chat,
                id,
                None,
                "other",
                Err(ClientError::Server {
                    code: "model_revision_conflict".into(),
                    message: "conflict".into(),
                }),
            );
            let (scheduled, _) = chat.pending_effects.drain_runtime();
            if id == current {
                assert!(
                    matches!(scheduled.as_slice(), [super::super::effects::ScheduledEffect { effect: TuiEffect::LoadSessionStatus { session_id }, .. }] if *session_id == current)
                );
            } else {
                assert!(scheduled.is_empty());
            }
        }
        drop(chat);
    }

    fn managed_test_request(
        chat: &ActiveChat,
        identity: &str,
    ) -> super::super::effects::SubmitMessageRequest {
        use bcode_harness_models::{
            HarnessAuthBinding, HarnessAuthCustody, HarnessInstance, HarnessPlacement,
            HarnessPreparedSession, HarnessRequest, HarnessRequestKind, HarnessSessionTarget,
            HarnessSubmission,
        };
        let session_id = chat.attached_session_id().unwrap();
        let retained =
            bcode_session_models::ExternalHarnessRequest::from_request(&HarnessRequest {
                schema_version: 1,
                request_id: identity.into(),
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
                        submission_id: identity.into(),
                        attempt_id: format!("attempt-{identity}"),
                        session_id: session_id.to_string(),
                        generation: 3,
                        text: "native input".into(),
                        placement: HarnessPlacement::NextTurn,
                    },
                },
            })
            .unwrap();
        super::super::effects::SubmitMessageRequest {
            submission_id: bcode_session_models::SubmissionId(identity.into()),
            managed: Some(retained),
            attempt_id: format!("attempt-{identity}"),
            managed_only: true,
            expected_native_turn_id: None,
            steering_refusal_hint: None,
            steering_fallback: false,
            steering_fallback_reason: None,
            session_id: Some(session_id),
            launch_working_directory: std::path::PathBuf::from("."),
            message: "native input".into(),
            placement: bcode_ipc::PromptPlacement::FollowUp,
            provider_plugin_id: None,
            model_id: None,
            account_reference: None,
            agent_generation: None,
            native_agent: None,
            native_agent_change: None,
            reasoning_effort: None,
            reasoning_summary: None,
            reasoning_effort_generation: None,
            execution: bcode_session_models::TurnExecutionOptions::default(),
            event_sender: chat.event_sender.clone(),
            native_denials: Vec::new(),
        }
    }

    fn assert_managed_capture_rejects_conflicts_and_overflow(
        chat: &mut ActiveChat,
        identity: &bcode_session_models::SubmissionId,
        retained: &bcode_session_models::ExternalHarnessRequest,
    ) {
        use super::super::effects::SubmitMessageResult;
        let session_id = chat.attached_session_id().unwrap();
        let mut conflict = managed_test_request(chat, &identity.0);
        if let Some(retained) = &mut conflict.managed
            && let bcode_session_models::ExternalHarnessRequestKind::Submit { submission, .. } =
                &mut retained.kind
        {
            submission.attempt_id = "replacement-attempt".into();
        }
        apply_submit_message_result(
            chat,
            identity,
            "native input",
            Ok(SubmitMessageResult {
                session_id,
                created_session: None,
                submission: Ok(None),
                receipt: None,
                prepared_request: Some(Box::new(conflict)),
                committed_agent: None,
                applied_native_setting: None,
                committed_reasoning_effort_generation: None,
                event_task: None,
                event_stream_release: None,
            }),
        );
        assert_eq!(
            chat.app.managed_composer.requests.get(&identity.0),
            Some(retained)
        );
        assert_eq!(
            chat.pending_effects.queued_effect_count(),
            0,
            "conflicting attempt never replaces or dispatches"
        );
        for index in 1..128 {
            let request = managed_test_request(chat, &format!("retained-{index}"));
            chat.app
                .managed_composer
                .requests
                .insert(request.submission_id.0.clone(), request.managed.unwrap());
        }
        let overflow = managed_test_request(chat, "overflow");
        apply_submit_message_result(
            chat,
            &bcode_session_models::SubmissionId("overflow".into()),
            "native input",
            Ok(SubmitMessageResult {
                session_id,
                created_session: None,
                submission: Ok(None),
                receipt: None,
                prepared_request: Some(Box::new(overflow)),
                committed_agent: None,
                applied_native_setting: None,
                committed_reasoning_effort_generation: None,
                event_task: None,
                event_stream_release: None,
            }),
        );
        assert_eq!(chat.app.managed_composer.requests.len(), 128);
        assert!(!chat.app.managed_composer.requests.contains_key("overflow"));
        assert_eq!(chat.pending_effects.queued_effect_count(), 0);
    }

    #[tokio::test]
    async fn managed_composer_capture_is_bounded_and_uncertain_receipt_retains_exact_attempt() {
        use super::super::effects::{ComposerReceipt, SubmitMessageResult};
        let mut chat = managed_test_chat();
        chat.event_task = Some(tokio::spawn(std::future::pending()));
        chat.app.replace_composer_with("native input");
        chat.app.stage_submission();
        let identity = chat.app.pending_submissions().last().unwrap().id().clone();
        let request = managed_test_request(&chat, &identity.0);
        let retained = request.managed.clone().unwrap();
        let prepared = SubmitMessageResult {
            session_id: chat.attached_session_id().unwrap(),
            created_session: None,
            submission: Ok(None),
            receipt: None,
            prepared_request: Some(Box::new(request)),
            committed_agent: None,
            applied_native_setting: None,
            committed_reasoning_effort_generation: None,
            event_task: None,
            event_stream_release: None,
        };
        apply_submit_message_result(&mut chat, &identity, "native input", Ok(prepared));
        assert_eq!(
            chat.app.managed_composer.requests.get(&identity.0),
            Some(&retained)
        );
        assert_eq!(chat.pending_effects.queued_effect_count(), 1);
        let _ = chat.pending_effects.drain_runtime();
        let session_id = chat.attached_session_id().unwrap();
        let response = bcode_session_models::ExternalHarnessResponse::from_response(
            &retained.request().unwrap(),
            &bcode_harness_models::HarnessServiceResponse {
                schema_version: 1,
                request_id: identity.0.clone(),
                operation: bcode_harness_models::HarnessOperation::Submit,
                kind: bcode_harness_models::HarnessServiceResponseKind::Receipt {
                    response: bcode_harness_models::HarnessReceipt {
                        submission_id: identity.0.clone(),
                        attempt_id: format!("attempt-{}", identity.0),
                        session_id: session_id.to_string(),
                        generation: 3,
                        state: bcode_harness_models::HarnessDeliveryState::Uncertain,
                        native_request_id: None,
                    },
                },
            },
        )
        .unwrap();
        apply_submit_message_result(
            &mut chat,
            &identity,
            "native input",
            Ok(SubmitMessageResult {
                session_id,
                created_session: None,
                submission: Ok(None),
                receipt: Some(ComposerReceipt::Managed(Box::new(response))),
                prepared_request: None,
                committed_agent: None,
                applied_native_setting: None,
                committed_reasoning_effort_generation: None,
                event_task: None,
                event_stream_release: None,
            }),
        );
        assert_eq!(
            chat.app.managed_composer.requests.get(&identity.0),
            Some(&retained)
        );
        assert!(
            chat.app
                .pending_submissions()
                .iter()
                .any(|pending| pending.id() == &identity)
        );
        assert!(chat.app.status().contains("uncertain"));
        assert_eq!(
            chat.pending_effects.queued_effect_count(),
            0,
            "uncertainty never auto-resends"
        );
        assert_managed_capture_rejects_conflicts_and_overflow(&mut chat, &identity, &retained);
        chat.event_task.take().unwrap().abort();
    }

    /// Finish a creation started from `viewed` while the chat shows `now`, both `None` for a draft.
    /// Returns the chat, and the session that it started to open.
    fn finish_worktree_creation(
        viewed: Option<bcode_session_models::SessionId>,
        now: Option<bcode_session_models::SessionId>,
        new_session: bool,
        session_id: bcode_session_models::SessionId,
    ) -> (ActiveChat, Option<bcode_session_models::SessionId>) {
        let mut session = super::super::tests::session_summary(session_id);
        session.working_directory = std::path::PathBuf::from("/tmp/worktree");
        let (event_sender, event_receiver) = super::super::history_flow::session_stream_channel();
        let mut chat = ActiveChat {
            app: super::super::app::BmuxApp::new_with_history(now, &[], &[]),
            agents: session_flow::AgentCatalog::default(),
            attachment: now.map_or(session_flow::ChatSessionAttachment::Draft, |session_id| {
                session_flow::ChatSessionAttachment::Attached { session_id }
            }),
            event_sender,
            event_receiver,
            event_task: None,
            opening_session_progress: None,
            pending_effects: super::super::effects::TuiEffectQueue::default(),
        };
        super::apply_create_worktree_result(
            &mut chat,
            super::super::effects::WorktreeCreateOrigin {
                viewed,
                new_session,
            },
            Ok(bcode_worktree_models::WorktreeCreateOperationStatus {
                operation_id: "one".to_owned(),
                revision: 1,
                state: bcode_worktree_models::WorktreeCreateOperationState::Succeeded,
                response: Some(bcode_worktree_models::WorktreeCreateResponse {
                    repo_root: "/tmp/repo".into(),
                    path: "/tmp/worktree".into(),
                    branch: None,
                    created_branch: false,
                    setup_applied: false,
                    setup_failed: false,
                    provenance: None,
                    session: Some(session),
                    warnings: vec!["check this".to_owned()],
                }),
                error: None,
            }),
        );
        let (effects, _notes) = chat.pending_effects.drain_runtime();
        let opened = effects.iter().find_map(|entry| match entry.effect {
            TuiEffect::OpenSession { session_id, .. } => Some(session_id),
            _ => None,
        });
        (chat, opened)
    }

    #[test]
    fn a_new_worktree_session_is_opened_and_the_current_one_only_updated() {
        let session = bcode_session_models::SessionId::new();
        let other = bcode_session_models::SessionId::new();
        for viewed in [None, Some(other)] {
            let (chat, opened) = finish_worktree_creation(viewed, viewed, true, session);
            assert_eq!(opened, Some(session));
            assert_eq!(chat.viewing_session_id(), Some(session));
        }

        let (chat, opened) = finish_worktree_creation(Some(session), Some(session), false, session);
        assert_eq!(opened, None);
        assert_eq!(chat.viewing_session_id(), Some(session));
        assert_eq!(
            chat.app.working_directory(),
            Some(std::path::Path::new("/tmp/worktree"))
        );
    }

    #[test]
    fn a_finished_worktree_creation_leaves_a_user_who_moved_on_where_they_are() {
        let session = bcode_session_models::SessionId::new();
        let other = bcode_session_models::SessionId::new();
        for (viewed, now, new_session) in [
            (Some(session), Some(other), false),
            (Some(session), None, false),
            (None, Some(other), true),
        ] {
            let (chat, opened) = finish_worktree_creation(viewed, now, new_session, session);
            assert_eq!(opened, None);
            assert_eq!(chat.attached_session_id(), now);
            assert_ne!(
                chat.app.working_directory(),
                Some(std::path::Path::new("/tmp/worktree"))
            );
            let status = chat.app.status();
            assert!(status.contains("/tmp/worktree"), "{status}");
            assert!(status.contains("check this"), "{status}");
        }
    }

    #[test]
    fn navigation_admission_retains_same_record_before_preparing_session() {
        let (event_sender, event_receiver) = super::super::history_flow::session_stream_channel();
        let mut chat = ActiveChat {
            app: super::super::app::BmuxApp::new_with_history(None, &[], &[]),
            agents: session_flow::AgentCatalog::default(),
            attachment: session_flow::ChatSessionAttachment::Draft,
            event_sender,
            event_receiver,
            event_task: None,
            opening_session_progress: None,
            pending_effects: super::super::effects::TuiEffectQueue::default(),
        };
        let mut parent = super::super::plugin_tui::dynamic::completion_test_responsibility();
        parent.retained().unwrap();
        parent.dispatched().unwrap();
        let id = parent.response_id();
        let next = bcode_session_models::SessionId::new();
        let event_sender = chat.event_sender.clone();
        assert!(transfer_frontend_follow_up(
            &mut chat,
            &mut parent,
            TuiEffect::OpenSession {
                session_id: next,
                initial_window_request: session_flow::initial_transcript_window_request(
                    bmux_tui::geometry::Rect::new(0, 0, 80, 24),
                ),
                event_sender,
                allow_daemon_start: true,
            }
        ));
        session_flow::prepare_switch_session(&mut chat, next, None);
        assert_eq!(chat.opening_session_id(), Some(next));
        let (mut effects, notes) = chat.pending_effects.drain_runtime();
        assert!(notes.is_empty());
        assert_eq!(
            effects.len(),
            1,
            "preparation must not enqueue a tokenless duplicate"
        );
        let entry = effects.pop().unwrap();
        let token = entry.responsibility.as_ref().unwrap();
        assert_eq!(token.response_id(), id);
        assert_ne!(token.ordinal(), parent.ordinal());
        assert_eq!(
            token.disposition(),
            bcode_plugin_sdk::tui::portable::settlement::CompletionDisposition::Retained
        );
        assert!(
            matches!(entry.effect, TuiEffect::OpenSession { session_id, .. } if session_id == next)
        );
        drop(entry);
    }

    #[test]
    fn selecting_an_agent_before_the_catalog_loads_loads_it() {
        // The native plan mode follows a read-only agent, which needs the catalog by the time
        // the staged agent is sent.
        let mut chat = managed_test_chat();
        let settings = TuiRuntimeSettings::bootstrap(std::path::PathBuf::from("."), &[]);
        let mut loop_state = ChatLoopState::new_access(None, None, None, false);
        apply_root_slash_command_outcome(
            &settings,
            &mut chat,
            &mut loop_state,
            "/plan",
            super::super::slash_commands::SlashCommandOutcome::DraftAgentSelected {
                agent_id: "plan".into(),
                agent_name: "Plan".into(),
                agent_accent: None,
            },
        );
        assert_eq!(chat.app.pending_agent_id(), Some("plan"));
        let (effects, _) = chat.pending_effects.drain_runtime();
        assert!(
            effects
                .iter()
                .any(|scheduled| matches!(scheduled.effect, TuiEffect::LoadAgentCatalog))
        );
        apply_agent_catalog_result(&mut chat, Ok(session_flow::AgentCatalog::default()));
        assert_eq!(chat.app.display_agent_id(), "plan");
        let event = bcode_session_models::SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: 1,
            timestamp_ms: 1,
            session_id: chat.attached_session_id().unwrap(),
            provenance: None,
            kind: SessionEventKind::AgentChanged {
                agent_id: "build".into(),
            },
        };
        assert!(absorb_bcode_event(
            &mut chat,
            &mut loop_state,
            BcodeEvent::Session(event)
        ));
        assert_eq!(chat.app.current_agent_id(), "build");
        assert_eq!(chat.app.display_agent_id(), "plan");
        drop(chat);
    }

    #[tokio::test]
    async fn a_staged_native_agent_commits_only_when_its_message_is_prepared() {
        use super::super::effects::SubmitMessageResult;
        use bcode_harness_models::{HarnessPermissionMode, HarnessSessionSetting};
        let mut chat = managed_test_chat();
        chat.event_task = Some(tokio::spawn(std::future::pending()));
        chat.agents = super::super::session_flow::AgentCatalog::from_agents(vec![
            bcode_agent_profile::AgentInfo {
                id: "build".into(),
                name: "Build".into(),
                description: String::new(),
                badge: None,
                accent: None,
                aliases: Vec::new(),
                is_default: true,
                read_only: false,
            },
            bcode_agent_profile::AgentInfo {
                id: "plan".into(),
                name: "Plan".into(),
                description: String::new(),
                badge: None,
                accent: None,
                aliases: Vec::new(),
                is_default: false,
                read_only: true,
            },
        ]);
        chat.agents.apply_agent_to_app(&mut chat.app, "build");
        chat.app.set_pending_agent("plan", None);
        let switch_notes = |chat: &ActiveChat| {
            chat.app
                .ephemeral_notices()
                .filter(|notice| notice.text().starts_with("Switched to the Plan agent"))
                .count()
        };

        // Applying the agent failed: nothing was sent and the selection stays staged.
        chat.app.replace_composer_with("native input");
        chat.app.stage_submission();
        let identity = chat.app.pending_submissions().last().unwrap().id().clone();
        apply_submit_message_result(
            &mut chat,
            &identity,
            "native input",
            Err(ClientError::Protocol(
                "Switching to plan mode was not confirmed; nothing was sent".into(),
            )),
        );
        assert_eq!(chat.app.current_agent_id(), "build");
        assert_eq!(chat.app.pending_agent_id(), Some("plan"));
        assert_eq!(chat.app.managed_settings().permission_mode, None);
        assert_eq!(switch_notes(&chat), 0);
        assert_eq!(chat.pending_effects.queued_effect_count(), 0);

        // Once applied, the agent and the native mode are committed with the message.
        let request = managed_test_request(&chat, &identity.0);
        let setting = HarnessSessionSetting::PermissionMode {
            mode: HarnessPermissionMode::Plan,
        };
        let prepared = SubmitMessageResult {
            session_id: chat.attached_session_id().unwrap(),
            created_session: None,
            submission: Ok(None),
            receipt: None,
            prepared_request: Some(Box::new(request)),
            committed_agent: Some(chat.app.displayed_agent()),
            applied_native_setting: Some(setting),
            committed_reasoning_effort_generation: None,
            event_task: None,
            event_stream_release: None,
        };
        apply_submit_message_result(&mut chat, &identity, "native input", Ok(prepared));
        assert_eq!(chat.app.current_agent_id(), "plan");
        assert_eq!(chat.app.pending_agent_id(), None);
        assert_eq!(
            chat.app.managed_settings().permission_mode,
            Some(HarnessPermissionMode::Plan)
        );
        assert_eq!(switch_notes(&chat), 1);
        assert_eq!(chat.pending_effects.queued_effect_count(), 1);
        chat.event_task.take().unwrap().abort();
    }

    #[tokio::test]
    async fn a_failed_native_hand_off_resends_the_exact_attempt_then_gives_the_text_back() {
        use super::super::effects::SubmitMessageResult;
        let mut chat = managed_test_chat();
        chat.event_task = Some(tokio::spawn(std::future::pending()));
        chat.app.replace_composer_with("native input");
        chat.app.stage_submission();
        let identity = chat.app.pending_submissions().last().unwrap().id().clone();
        let request = managed_test_request(&chat, &identity.0);
        let retained = request.managed.clone().unwrap();
        let prepared = SubmitMessageResult {
            session_id: chat.attached_session_id().unwrap(),
            created_session: None,
            submission: Ok(None),
            receipt: None,
            prepared_request: Some(Box::new(request)),
            committed_agent: None,
            applied_native_setting: None,
            committed_reasoning_effort_generation: None,
            event_task: None,
            event_stream_release: None,
        };
        apply_submit_message_result(&mut chat, &identity, "native input", Ok(prepared));
        let _ = chat.pending_effects.drain_runtime();
        let failure = || Err(ClientError::Protocol("connection reset".into()));

        for attempt in 1..=MAX_NATIVE_RESENDS {
            apply_submit_message_result(&mut chat, &identity, "native input", failure());
            let (resent, _) = chat.pending_effects.drain_runtime();
            assert!(
                matches!(
                    resent.as_slice(),
                    [crate::effects::ScheduledEffect { effect: TuiEffect::SubmitMessage { request }, .. }]
                        if request.managed.as_ref() == Some(&retained)
                ),
                "attempt {attempt} resends the exact retained request"
            );
            assert!(chat.app.status().contains("Sending your message again"));
        }

        apply_submit_message_result(&mut chat, &identity, "native input", failure());
        assert_eq!(chat.pending_effects.queued_effect_count(), 0);
        assert!(!chat.app.managed_composer.requests.contains_key(&identity.0));
        assert_eq!(chat.app.composer().text(), "native input");
        assert!(chat.app.status().contains("back in the composer"));
        chat.event_task.take().unwrap().abort();
    }

    fn managed_receipt_result(
        chat: &ActiveChat,
        identity: &bcode_session_models::SubmissionId,
        retained: &bcode_session_models::ExternalHarnessRequest,
        kind: bcode_harness_models::HarnessServiceResponseKind,
    ) -> super::super::effects::SubmitMessageResult {
        let response = bcode_session_models::ExternalHarnessResponse::from_response(
            &retained.request().unwrap(),
            &bcode_harness_models::HarnessServiceResponse {
                schema_version: 1,
                request_id: identity.0.clone(),
                operation: bcode_harness_models::HarnessOperation::Submit,
                kind,
            },
        )
        .unwrap();
        super::super::effects::SubmitMessageResult {
            session_id: chat.attached_session_id().unwrap(),
            created_session: None,
            submission: Ok(None),
            receipt: Some(super::super::effects::ComposerReceipt::Managed(Box::new(
                response,
            ))),
            prepared_request: None,
            committed_agent: None,
            applied_native_setting: None,
            committed_reasoning_effort_generation: None,
            event_task: None,
            event_stream_release: None,
        }
    }

    #[tokio::test]
    async fn queued_and_refused_native_input_never_blocks_the_next_message() {
        let mut chat = managed_test_chat();
        chat.event_task = Some(tokio::spawn(std::future::pending()));
        let session_id = chat.attached_session_id().unwrap();
        for (state, refused) in [
            (
                Some(bcode_harness_models::HarnessDeliveryState::Accepted),
                false,
            ),
            (None, true),
        ] {
            chat.app.replace_composer_with("native input");
            chat.app.stage_submission();
            let identity = chat.app.pending_submissions().last().unwrap().id().clone();
            let request = managed_test_request(&chat, &identity.0);
            let retained = request.managed.unwrap();
            chat.app
                .managed_composer
                .requests
                .insert(identity.0.clone(), retained.clone());
            let kind = state.map_or(
                bcode_harness_models::HarnessServiceResponseKind::Failure {
                    response: bcode_harness_models::HarnessFailure::Conflict,
                },
                |state| bcode_harness_models::HarnessServiceResponseKind::Receipt {
                    response: bcode_harness_models::HarnessReceipt {
                        submission_id: identity.0.clone(),
                        attempt_id: format!("attempt-{}", identity.0),
                        session_id: session_id.to_string(),
                        generation: 3,
                        state,
                        native_request_id: None,
                    },
                },
            );
            let result = managed_receipt_result(&chat, &identity, &retained, kind);
            apply_submit_message_result(&mut chat, &identity, "native input", Ok(result));
            assert!(chat.app.managed_composer.requests.is_empty());
            if refused {
                // Not delivered: the text comes back so it can simply be sent again.
                assert_eq!(chat.app.composer().text(), "native input");
                chat.app.replace_composer_with("");
            } else {
                assert!(
                    chat.app.status().contains("Queued"),
                    "{}",
                    chat.app.status()
                );
            }
        }
        chat.event_task.take().unwrap().abort();
    }

    fn command_response(success: bool) -> bcode_command::InvokeCommandResponse {
        bcode_command::InvokeCommandResponse {
            success,
            message: Some("command diagnostic".to_owned()),
            updated_model: None,
            updated_provider: None,
            updated_thinking: None,
            effects: vec![
                bcode_command::CommandEffect::Status {
                    message: "must not replace failure".to_owned(),
                },
                bcode_command::CommandEffect::CopyText {
                    text: "clipboard".to_owned(),
                },
                bcode_command::CommandEffect::AppendText {
                    text: "transcript".to_owned(),
                    format: bcode_command::CommandTextFormat::PlainText,
                },
                bcode_command::CommandEffect::ToggleSurface {
                    surface_id: "surface".to_owned(),
                },
                bcode_command::CommandEffect::open_session(
                    bcode_session_models::SessionId::new(),
                    bcode_command::SessionOpenFocus::Composer,
                ),
                bcode_command::CommandEffect::OpenPluginSurface {
                    surface_kind: "kind".to_owned(),
                    instance_id: "instance".to_owned(),
                    options: serde_json::Value::Null,
                },
            ],
        }
    }

    #[test]
    fn failed_command_preserves_diagnostic_and_suppresses_native_effects() {
        let presentation = plugin_command_presentation(command_response(false));
        assert_eq!(presentation.status.as_deref(), Some("command diagnostic"));
        assert_eq!(
            presentation.failure_notice.as_deref(),
            Some("command diagnostic")
        );
        assert_eq!(
            presentation.effects,
            [] as [bcode_command::CommandEffect; 0]
        );
    }

    #[test]
    fn successful_command_preserves_native_effects_in_order() {
        let response = command_response(true);
        let expected = response.effects.clone();
        let presentation = plugin_command_presentation(response);
        assert_eq!(presentation.status.as_deref(), Some("command diagnostic"));
        assert_eq!(presentation.failure_notice, None);
        assert_eq!(presentation.effects, expected);
    }

    #[test]
    fn failed_command_without_message_has_failure_status() {
        let mut response = command_response(false);
        response.message = None;
        let presentation = plugin_command_presentation(response);
        assert_eq!(
            presentation.status.as_deref(),
            Some("Plugin command failed")
        );
        assert_eq!(
            presentation.effects,
            [] as [bcode_command::CommandEffect; 0]
        );
    }

    #[test]
    fn search_maintenance_status_messages_are_human_readable_and_truthful() {
        let migration = bcode_ipc::SessionBulkMigrationOperationStatus {
            operation_id: "migration".to_owned(),
            revision: 2,
            state: bcode_ipc::SessionBulkMigrationState::NeedsAttention,
            mode: bcode_ipc::SessionBulkMigrationMode::Migrate,
            selected: 6,
            visited: 5,
            migrated: 3,
            blocked: 1,
            failed: 1,
            current_session_id: None,
            outcomes: Vec::new(),
        };
        assert_eq!(
            bulk_migration_status_message(&migration),
            "Canonical migration needs attention: visited 5, migrated 3, blocked 1, failed 1"
        );

        let backfill = bcode_session_search::SessionSearchBackfillOperationStatus {
            operation_id: "backfill".to_owned(),
            provider_id: "all".to_owned(),
            revision: 4,
            state: bcode_session_search::SessionSearchBackfillOperationState::NeedsAttention,
            response: None,
            complete_progress: Some(
                bcode_session_search::CompleteSessionSearchBackfillProgress {
                    provider_ids: vec!["provider".to_owned()],
                    current_provider_id: None,
                    catalog_revision_started: 1,
                    convergence_pass: 1,
                    providers_completed: 1,
                    selected_sessions: 8,
                    visited_sessions: 6,
                    completed_sessions: 3,
                    incomplete_sessions: 2,
                    failed_sessions: 1,
                    providers: vec![
                        bcode_session_search::CompleteSessionSearchBackfillProviderResult {
                            provider_id: "provider".to_owned(),
                            selected_sessions: 8,
                            completed_sessions: 3,
                            incomplete_sessions: 2,
                            failed_sessions: 1,
                            catalog_pages: 1,
                            issues: Vec::new(),
                            error: None,
                        },
                    ],
                },
            ),
            complete_response: None,
            error: None,
        };
        assert_eq!(
            search_backfill_status_message(&backfill),
            "Derived search backfill needs attention: visited 6, complete 3, blocked/incomplete 2, failed 1, unvisited 2"
        );
        backfill
            .complete_progress
            .as_ref()
            .expect("progress")
            .validate()
            .expect("portable progress");
    }

    struct DelayedEffectSurface {
        commits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        release: Option<tokio::sync::oneshot::Receiver<()>>,
        polls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        callbacks: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl bcode_plugin_sdk::tui::PluginTuiSurface for DelayedEffectSurface {
        fn id(&self) -> &'static str {
            "delayed-effect"
        }
        fn title(&self) -> &'static str {
            "Delayed effect"
        }
        fn render(&mut self, _area: Rect, _frame: &mut bmux_tui::paint::PaintCx<'_, '_>) {}
        fn handle_event(
            &mut self,
            event: &Event,
            _host: &dyn bcode_plugin_sdk::tui::PluginTuiHost,
        ) -> bcode_plugin_sdk::tui::PluginTuiAction {
            if matches!(event, Event::Key(key) if key.key == bmux_keyboard::KeyCode::Char('o')) {
                return bcode_plugin_sdk::tui::PluginTuiAction::OpenSession {
                    session_id: bcode_session_models::SessionId::new(),
                };
            }
            bcode_plugin_sdk::tui::PluginTuiAction::Redraw
        }
        fn session_navigation_finished(
            &mut self,
            _session_id: bcode_session_models::SessionId,
            _result: Result<(), String>,
        ) {
            self.callbacks
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        fn poll(
            &mut self,
            _host: &dyn bcode_plugin_sdk::tui::PluginTuiHost,
        ) -> bcode_plugin_sdk::tui::PluginTuiAction {
            self.polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            bcode_plugin_sdk::tui::PluginTuiAction::None
        }
        fn drain_effects<'a>(
            &'a mut self,
            _host: &'a dyn bcode_plugin_sdk::tui::PluginTuiHost,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = bcode_plugin_sdk::tui::PluginTuiAction>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                if let Some(release) = self.release.take() {
                    release.await.expect("release delayed operation");
                    self.commits
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                bcode_plugin_sdk::tui::PluginTuiAction::Redraw
            })
        }
    }

    #[tokio::test]
    async fn surface_completion_wakes_poll_and_preserves_navigation_during_drain() {
        use bcode_plugin_sdk::tui::PluginTuiAction;
        let mut state = loop_state();
        let client = bcode_client::BcodeClient::default_endpoint();
        let launch = super::super::plugin_surface_host::FreshSessionSettings::default();
        let (release, receiver) = tokio::sync::oneshot::channel();
        let polls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        state.queue_root_plugin_surface(
            "test",
            Box::new(DelayedEffectSurface {
                commits: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                release: Some(receiver),
                polls: std::sync::Arc::clone(&polls),
                callbacks: std::sync::Arc::default(),
            }),
        );
        let _ = state.poll_root_plugin_surface(&client, launch.clone());
        let open = Event::Key(bmux_keyboard::KeyStroke::simple(
            bmux_keyboard::KeyCode::Char('o'),
        ));
        let _ = state.handle_root_plugin_surface_event(&open, &client, launch.clone());
        release.send(()).expect("operation alive");
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while state.plugin_surface.as_ref().unwrap().surface.is_none() {
                let _ = state.poll_root_plugin_surface(&client, launch.clone());
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("operation settled");
        assert_eq!(
            polls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "settlement reconciles the surface before exposing completion"
        );
        assert!(state.root_plugin_surface_invalidation().unwrap().take());
        assert!(matches!(
            state.poll_root_plugin_surface(&client, launch),
            Some(PluginTuiAction::OpenSession { .. })
        ));
        state.close_root_plugin_surface();
    }

    #[tokio::test]
    async fn nested_mounts_retain_every_unresolved_parent_drain() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut state = loop_state();
        let client = bcode_client::BcodeClient::default_endpoint();
        let launch = super::super::plugin_surface_host::FreshSessionSettings::default();
        let commits = std::sync::Arc::new(AtomicUsize::new(0));
        let mut releases = Vec::new();
        for _ in 0..3 {
            let (release, receiver) = tokio::sync::oneshot::channel();
            releases.push(release);
            state.queue_root_plugin_surface(
                "test",
                Box::new(DelayedEffectSurface {
                    commits: commits.clone(),
                    release: Some(receiver),
                    polls: std::sync::Arc::default(),
                    callbacks: std::sync::Arc::default(),
                }),
            );
            let _action = state.poll_root_plugin_surface(&client, launch.clone());
        }
        assert_eq!(state.parent_plugin_surfaces.len(), 2);
        for release in releases {
            release.send(()).expect("parent drain still owned");
        }
        assert_eq!(
            state
                .settle_root_plugin_effects()
                .await
                .expect("all settled")
                .len(),
            3
        );
        assert_eq!(commits.load(Ordering::SeqCst), 3);
        state.close_root_plugin_surface();
        assert_eq!(state.parent_plugin_surfaces.len(), 1);
        state.close_root_plugin_surface();
        assert_eq!(state.parent_plugin_surfaces.len(), 0);
        state.close_root_plugin_surface();
        assert!(!state.has_root_plugin_surface());
    }

    #[tokio::test]
    async fn failed_drain_never_becomes_a_successful_surface_close() {
        let mut state = loop_state();
        let client = bcode_client::BcodeClient::default_endpoint();
        let launch = super::super::plugin_surface_host::FreshSessionSettings::default();
        let (_release, receiver) = tokio::sync::oneshot::channel();
        state.queue_root_plugin_surface(
            "test",
            Box::new(DelayedEffectSurface {
                commits: std::sync::Arc::default(),
                release: Some(receiver),
                polls: std::sync::Arc::default(),
                callbacks: std::sync::Arc::default(),
            }),
        );
        let _action = state.poll_root_plugin_surface(&client, launch.clone());
        state
            .plugin_surface
            .as_ref()
            .expect("surface")
            .drain_task
            .as_ref()
            .expect("tracked task")
            .abort();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let action = state.poll_root_plugin_surface(&client, launch.clone());
                assert!(!matches!(
                    action,
                    Some(bcode_plugin_sdk::tui::PluginTuiAction::Close { .. })
                ));
                if state.verify_plugin_operations().is_err() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("failed task observed");
        let error = state
            .verify_plugin_operations()
            .expect_err("normalized failure");
        assert!(error.to_string().contains("effects may have occurred"));
        assert!(state.settle_root_plugin_effects().await.is_err());
    }

    #[tokio::test]
    async fn shutdown_observes_drain_completion_and_deferred_navigation_callback() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut state = loop_state();
        let client = bcode_client::BcodeClient::default_endpoint();
        let launch = super::super::plugin_surface_host::FreshSessionSettings::default();
        let commits = std::sync::Arc::new(AtomicUsize::new(0));
        let callbacks = std::sync::Arc::new(AtomicUsize::new(0));
        let (release, receiver) = tokio::sync::oneshot::channel();
        state.queue_root_plugin_surface(
            "test",
            Box::new(DelayedEffectSurface {
                commits: commits.clone(),
                release: Some(receiver),
                polls: std::sync::Arc::default(),
                callbacks: callbacks.clone(),
            }),
        );
        let _action = state.poll_root_plugin_surface(&client, launch);
        let session_id = bcode_session_models::SessionId::new();
        assert!(state.suspend_root_plugin_surface_for_session(session_id));
        assert!(state.complete_root_plugin_session_navigation(session_id, Ok(())));
        assert_eq!(callbacks.load(Ordering::SeqCst), 0);
        // No terminal events/presentation are required to observe settlement.
        let settlement = state.settle_root_plugin_effects();
        tokio::pin!(settlement);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut settlement)
                .await
                .is_err()
        );
        release.send(()).expect("accepted operation remains owned");
        let actions = settlement.await.expect("verified shutdown settlement");
        assert_eq!(actions.len(), 1);
        assert_eq!(commits.load(Ordering::SeqCst), 1);
        assert_eq!(callbacks.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn navigation_callback_waits_for_foreground_drain_settlement() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut state = loop_state();
        let client = bcode_client::BcodeClient::default_endpoint();
        let launch = super::super::plugin_surface_host::FreshSessionSettings::default();
        let callbacks = std::sync::Arc::new(AtomicUsize::new(0));
        let (release, receiver) = tokio::sync::oneshot::channel();
        state.queue_root_plugin_surface(
            "test",
            Box::new(DelayedEffectSurface {
                commits: std::sync::Arc::default(),
                release: Some(receiver),
                polls: std::sync::Arc::default(),
                callbacks: callbacks.clone(),
            }),
        );
        let _action = state.poll_root_plugin_surface(&client, launch.clone());
        let session_id = bcode_session_models::SessionId::new();
        assert!(state.suspend_root_plugin_surface_for_session(session_id));
        assert!(
            state.complete_root_plugin_session_navigation(session_id, Err("attach failed".into()))
        );
        assert_eq!(callbacks.load(Ordering::SeqCst), 0);
        release.send(()).expect("accepted operation still owned");
        tokio::time::timeout(Duration::from_secs(2), async {
            while callbacks.load(Ordering::SeqCst) == 0 {
                let _action = state.poll_root_plugin_surface(&client, launch.clone());
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("callback delivered on settlement");
        assert_eq!(callbacks.load(Ordering::SeqCst), 1);
        let _actions = state
            .settle_root_plugin_effects()
            .await
            .expect("task relinquished");
        assert_eq!(callbacks.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn suspended_surface_does_not_replay_queued_input_after_drain() {
        let mut state = loop_state();
        let client = bcode_client::BcodeClient::default_endpoint();
        let launch = super::super::plugin_surface_host::FreshSessionSettings::default();
        let (release, receiver) = tokio::sync::oneshot::channel();
        state.queue_root_plugin_surface(
            "test",
            Box::new(DelayedEffectSurface {
                commits: std::sync::Arc::default(),
                release: Some(receiver),
                polls: std::sync::Arc::default(),
                callbacks: std::sync::Arc::default(),
            }),
        );
        let _action = state.poll_root_plugin_surface(&client, launch.clone());
        let open = Event::Key(bmux_keyboard::KeyStroke::simple(
            bmux_keyboard::KeyCode::Char('o'),
        ));
        let _action = state.handle_root_plugin_surface_event(&open, &client, launch.clone());
        assert_eq!(
            state
                .plugin_surface
                .as_ref()
                .expect("surface")
                .deferred_input
                .len(),
            1
        );
        assert!(
            state.suspend_root_plugin_surface_for_session(bcode_session_models::SessionId::new())
        );
        release.send(()).expect("accepted operation remains owned");
        tokio::time::timeout(Duration::from_secs(2), async {
            while state
                .plugin_surface
                .as_ref()
                .expect("surface")
                .surface
                .is_none()
            {
                let action = state.poll_root_plugin_surface(&client, launch.clone());
                assert!(!matches!(
                    action,
                    Some(bcode_plugin_sdk::tui::PluginTuiAction::OpenSession { .. })
                ));
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("suspended operation settled");
        assert!(
            state
                .plugin_surface
                .as_ref()
                .expect("surface")
                .deferred_input
                .is_empty()
        );
        assert!(matches!(
            state.poll_root_plugin_surface(&client, launch.clone()),
            Some(
                bcode_plugin_sdk::tui::PluginTuiAction::None
                    | bcode_plugin_sdk::tui::PluginTuiAction::Redraw
            )
        ));
    }

    #[tokio::test]
    async fn mounted_surface_effect_runs_without_input_and_is_not_replayed_after_close() {
        use bcode_plugin_sdk::tui::PluginTuiAction;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut state = loop_state();
        let client = bcode_client::BcodeClient::default_endpoint();
        let launch = super::super::plugin_surface_host::FreshSessionSettings::default();
        let commits = std::sync::Arc::new(AtomicUsize::new(0));
        let (release, receiver) = tokio::sync::oneshot::channel();
        state.queue_root_plugin_surface(
            "test",
            Box::new(DelayedEffectSurface {
                commits: commits.clone(),
                release: Some(receiver),
                polls: std::sync::Arc::default(),
                callbacks: std::sync::Arc::default(),
            }),
        );
        // Mount invalidation alone dispatches; no terminal event is admitted.
        let _ = state.poll_root_plugin_surface(&client, launch.clone());
        assert!(state.plugin_surface.as_ref().unwrap().drain.is_some());
        release
            .send(())
            .expect("operation dispatched without keyboard input");
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let action = state.poll_root_plugin_surface(&client, launch.clone());
                if state.plugin_surface.as_ref().unwrap().surface.is_some() {
                    assert!(matches!(action, Some(PluginTuiAction::Redraw)));
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("completion observed without keyboard input");
        assert_eq!(commits.load(Ordering::SeqCst), 1);
        state.close_root_plugin_surface();
        assert!(state.poll_root_plugin_surface(&client, launch).is_none());
        tokio::task::yield_now().await;
        assert_eq!(commits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn root_surface_drains_exclusively_once_and_defers_close_until_settled() {
        use bcode_plugin_sdk::tui::PluginTuiAction;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut state = loop_state();
        let client = bcode_client::BcodeClient::default_endpoint();
        let launch = super::super::plugin_surface_host::FreshSessionSettings::default();
        let commits = std::sync::Arc::new(AtomicUsize::new(0));
        let (release, receiver) = tokio::sync::oneshot::channel();
        state.queue_root_plugin_surface(
            "test",
            Box::new(DelayedEffectSurface {
                commits: commits.clone(),
                release: Some(receiver),
                polls: std::sync::Arc::default(),
                callbacks: std::sync::Arc::default(),
            }),
        );
        let submit = Event::Key(bmux_keyboard::KeyStroke::simple(
            bmux_keyboard::KeyCode::Enter,
        ));
        let _ = state.handle_root_plugin_surface_event(&submit, &client, launch.clone());
        let _ = state.poll_root_plugin_surface(&client, launch.clone());
        assert!(state.plugin_surface.as_ref().unwrap().surface.is_none());
        let exit = Event::Key(bmux_keyboard::KeyStroke::simple(
            bmux_keyboard::KeyCode::Escape,
        ));
        let _ = state.handle_root_plugin_surface_event(&exit, &client, launch.clone());
        assert!(!matches!(
            state.poll_root_plugin_surface(&client, launch.clone()),
            Some(PluginTuiAction::Close { .. })
        ));
        assert_eq!(commits.load(Ordering::SeqCst), 0);
        // Programmatic close obeys the same settlement fence as terminal cancellation.
        state.close_root_plugin_surface();
        assert!(state.has_root_plugin_surface());
        release.send(()).expect("drain still owns operation");
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if matches!(
                    state.poll_root_plugin_surface(&client, launch.clone()),
                    Some(PluginTuiAction::Close { .. })
                ) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("settled close");
        assert_eq!(commits.load(Ordering::SeqCst), 1);
        state.close_root_plugin_surface();
    }

    struct PassiveSurface;

    impl bcode_plugin_sdk::tui::PluginTuiSurface for PassiveSurface {
        fn id(&self) -> &'static str {
            "passive-test"
        }

        fn title(&self) -> &'static str {
            "Passive test"
        }

        fn render(&mut self, _area: Rect, _frame: &mut bmux_tui::paint::PaintCx<'_, '_>) {}

        fn handle_event(
            &mut self,
            _event: &Event,
            _host: &dyn bcode_plugin_sdk::tui::PluginTuiHost,
        ) -> bcode_plugin_sdk::tui::PluginTuiAction {
            bcode_plugin_sdk::tui::PluginTuiAction::None
        }
    }

    struct OrderedSurface {
        delivered: std::sync::Arc<std::sync::Mutex<Vec<Event>>>,
        release: Option<tokio::sync::oneshot::Receiver<()>>,
    }

    impl bcode_plugin_sdk::tui::PluginTuiSurface for OrderedSurface {
        fn id(&self) -> &'static str {
            "ordered-pointer"
        }
        fn title(&self) -> &'static str {
            "Ordered pointer"
        }
        fn render(&mut self, _area: Rect, _frame: &mut bmux_tui::paint::PaintCx<'_, '_>) {}
        fn handle_event(
            &mut self,
            _event: &Event,
            _host: &dyn bcode_plugin_sdk::tui::PluginTuiHost,
        ) -> bcode_plugin_sdk::tui::PluginTuiAction {
            panic!("focused input must not bypass composition during replay")
        }
        fn focused_text_field_event(
            &mut self,
            event: &Event,
            _host: &dyn bcode_plugin_sdk::tui::PluginTuiHost,
        ) -> bcode_plugin_sdk::tui::PluginTuiEventResult {
            use bcode_plugin_sdk::tui::{PluginTuiAction, PluginTuiEventResult};
            use bmux_tui::event::{EventOutcome, MouseEventKind};

            self.delivered.lock().unwrap().push(event.clone());
            PluginTuiEventResult {
                outcome: if matches!(event, Event::Mouse(mouse) if matches!(mouse.kind, MouseEventKind::Down(_)))
                {
                    EventOutcome::Redraw
                } else {
                    EventOutcome::Handled
                },
                action: PluginTuiAction::None,
            }
        }
        fn drain_effects<'a>(
            &'a mut self,
            _host: &'a dyn bcode_plugin_sdk::tui::PluginTuiHost,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = bcode_plugin_sdk::tui::PluginTuiAction>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                let has_input = !self.delivered.lock().unwrap().is_empty();
                if has_input && let Some(release) = self.release.take() {
                    release.await.expect("release pointer drain");
                }
                bcode_plugin_sdk::tui::PluginTuiAction::None
            })
        }
    }

    #[tokio::test]
    async fn root_plugin_click_and_drag_input_survives_exclusive_drain_in_order() {
        use bmux_tui::event::{EventOutcome, MouseButton, MouseEvent, MouseEventKind};
        use bmux_tui::geometry::Point;

        for drag in [false, true] {
            let mut state = loop_state();
            let client = bcode_client::BcodeClient::default_endpoint();
            let launch = super::super::plugin_surface_host::FreshSessionSettings::default();
            let delivered = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let (release, receiver) = tokio::sync::oneshot::channel();
            state.queue_root_plugin_surface(
                "test",
                Box::new(OrderedSurface {
                    delivered: delivered.clone(),
                    release: Some(receiver),
                }),
            );
            // Settle opening before delivering the press.
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let _ = state.poll_root_plugin_surface(&client, launch.clone());
                    let surface = state.plugin_surface.as_ref().unwrap();
                    if !surface.effects_pending && surface.drain_task.is_none() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("opening settles");
            let pointer = |kind, x| Event::Mouse(MouseEvent::new(kind, Point::new(x, 4)));
            let mut expected = vec![pointer(MouseEventKind::Down(MouseButton::Left), 10)];
            state
                .handle_root_plugin_surface_event(&expected[0], &client, launch.clone())
                .unwrap();
            let _ = state.poll_root_plugin_surface(&client, launch.clone());
            assert!(state.plugin_surface.as_ref().unwrap().surface.is_none());
            if drag {
                expected.push(pointer(MouseEventKind::Drag(MouseButton::Left), 12));
                expected.push(pointer(MouseEventKind::Drag(MouseButton::Left), 14));
            }
            expected.push(pointer(
                MouseEventKind::Up(MouseButton::Left),
                if drag { 14 } else { 10 },
            ));
            for event in &expected[1..] {
                assert_eq!(
                    state
                        .handle_root_plugin_surface_event(event, &client, launch.clone())
                        .unwrap()
                        .outcome,
                    EventOutcome::Handled
                );
            }
            assert_eq!(*delivered.lock().unwrap(), expected[..1]);
            assert_eq!(
                state.plugin_surface.as_ref().unwrap().deferred_input.len(),
                expected.len() - 1,
                "release/drag must be retained while exclusive drain owns the surface"
            );
            release.send(()).unwrap();
            // Stop precisely when ownership returns, before queued-tail replay.
            tokio::time::timeout(Duration::from_secs(2), async {
                while state.plugin_surface.as_ref().unwrap().surface.is_none() {
                    let _ = state.poll_root_plugin_surface(&client, launch.clone());
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("pointer drain settles");
            expected.push(Event::Paste("after gesture".into()));
            state
                .handle_root_plugin_surface_event(expected.last().unwrap(), &client, launch.clone())
                .unwrap();
            assert_eq!(
                *delivered.lock().unwrap(),
                expected[..1],
                "new input must not overtake queued release"
            );
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let _ = state.poll_root_plugin_surface(&client, launch.clone());
                    let surface = state.plugin_surface.as_ref().unwrap();
                    if surface.deferred_input.is_empty()
                        && surface.drain_task.is_none()
                        && !surface.effects_pending
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("ordered replay settles");
            assert_eq!(
                *delivered.lock().unwrap(),
                expected,
                "every gesture event is delivered exactly once in order"
            );
        }
    }

    #[tokio::test]
    async fn ignored_root_plugin_pointer_events_do_not_schedule_presentations_or_drains() {
        let mut state = loop_state();
        let client = bcode_client::BcodeClient::default_endpoint();
        let launch = super::super::plugin_surface_host::FreshSessionSettings::default();
        state.queue_root_plugin_surface("test", Box::new(PassiveSurface));
        let signal = state.root_plugin_surface_invalidation().unwrap();
        let _ = state.poll_root_plugin_surface(&client, launch.clone());
        assert!(state.plugin_surface.as_ref().unwrap().surface.is_none());
        // While exclusive ownership is in the drain, pointer input is
        // deferred without asking the root for another frame.
        let busy = state
            .handle_root_plugin_surface_event(
                &Event::Mouse(bmux_tui::event::MouseEvent::new(
                    bmux_tui::event::MouseEventKind::Move,
                    bmux_tui::geometry::Point::new(3, 2),
                )),
                &client,
                launch.clone(),
            )
            .unwrap();
        assert_eq!(busy.outcome, bmux_tui::event::EventOutcome::Handled);
        assert!(matches!(
            busy.action,
            bcode_plugin_sdk::tui::PluginTuiAction::None
        ));
        // Settle the opening drain first; only subsequent ignored input is under test.
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let _ = state.poll_root_plugin_surface(&client, launch.clone());
                let surface = state.plugin_surface.as_ref().unwrap();
                if !surface.effects_pending
                    && surface.drain_task.is_none()
                    && surface.deferred_input.is_empty()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("opening drain settles");
        let _ = signal.take();
        for kind in [
            bmux_tui::event::MouseEventKind::Move,
            bmux_tui::event::MouseEventKind::Down(bmux_tui::event::MouseButton::Left),
            bmux_tui::event::MouseEventKind::Drag(bmux_tui::event::MouseButton::Left),
            bmux_tui::event::MouseEventKind::Up(bmux_tui::event::MouseButton::Left),
        ] {
            let event = Event::Mouse(bmux_tui::event::MouseEvent::new(
                kind,
                bmux_tui::geometry::Point::new(3, 2),
            ));
            let result = state
                .handle_root_plugin_surface_event(&event, &client, launch.clone())
                .unwrap();
            assert_eq!(result.outcome, bmux_tui::event::EventOutcome::Ignored);
            assert!(!signal.take());
            assert!(matches!(
                state.poll_root_plugin_surface(&client, launch.clone()),
                Some(bcode_plugin_sdk::tui::PluginTuiAction::None)
            ));
            let surface = state.plugin_surface.as_ref().unwrap();
            assert!(!surface.effects_pending);
            assert!(surface.drain_task.is_none());
            assert!(surface.surface.is_some());
            assert!(!signal.take());
        }
    }

    /// Records every routed event; optionally holds its first drain until released and can
    /// declare that it never has drain work.
    struct RecordingSurface {
        delivered: std::sync::Arc<std::sync::Mutex<Vec<Event>>>,
        release: Option<tokio::sync::oneshot::Receiver<()>>,
        drains: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        has_effects: bool,
    }

    impl RecordingSurface {
        fn new(has_effects: bool, release: Option<tokio::sync::oneshot::Receiver<()>>) -> Self {
            Self {
                delivered: std::sync::Arc::default(),
                release,
                drains: std::sync::Arc::default(),
                has_effects,
            }
        }
    }

    impl bcode_plugin_sdk::tui::PluginTuiSurface for RecordingSurface {
        fn id(&self) -> &'static str {
            "recording"
        }
        fn title(&self) -> &'static str {
            "Recording"
        }
        fn render(&mut self, _area: Rect, _frame: &mut bmux_tui::paint::PaintCx<'_, '_>) {}
        fn handle_event(
            &mut self,
            event: &Event,
            _host: &dyn bcode_plugin_sdk::tui::PluginTuiHost,
        ) -> bcode_plugin_sdk::tui::PluginTuiAction {
            self.delivered.lock().unwrap().push(event.clone());
            bcode_plugin_sdk::tui::PluginTuiAction::Redraw
        }
        fn has_pending_effects(&self) -> bool {
            self.has_effects
        }
        fn drain_effects<'a>(
            &'a mut self,
            _host: &'a dyn bcode_plugin_sdk::tui::PluginTuiHost,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = bcode_plugin_sdk::tui::PluginTuiAction>
                    + Send
                    + 'a,
            >,
        > {
            self.drains
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                if let Some(release) = self.release.take() {
                    let _ = release.await;
                }
                bcode_plugin_sdk::tui::PluginTuiAction::None
            })
        }
    }

    fn key_burst(count: usize) -> Vec<Event> {
        (0..count)
            .map(|index| {
                let key = if index % 2 == 0 { 'j' } else { 'k' };
                Event::Key(bmux_keyboard::KeyStroke::simple(
                    bmux_keyboard::KeyCode::Char(key),
                ))
            })
            .collect()
    }

    async fn settle_root_surface(
        state: &mut ChatLoopState,
        client: &bcode_client::BcodeClient,
        launch: &super::super::plugin_surface_host::FreshSessionSettings,
    ) {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let action = state.poll_root_plugin_surface(client, launch.clone());
                assert!(
                    !matches!(
                        action,
                        Some(bcode_plugin_sdk::tui::PluginTuiAction::Close { .. })
                    ),
                    "the surface must stay open"
                );
                let surface = state.plugin_surface.as_ref().unwrap();
                if surface.surface.is_some()
                    && surface.deferred_input.is_empty()
                    && surface.drain_task.is_none()
                    && !surface.effects_pending
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("surface settles");
    }

    #[tokio::test]
    async fn input_burst_during_a_drain_keeps_the_surface_open_and_replays_in_order() {
        let mut state = loop_state();
        let client = bcode_client::BcodeClient::default_endpoint();
        let launch = super::super::plugin_surface_host::FreshSessionSettings::default();
        let (release, receiver) = tokio::sync::oneshot::channel();
        let surface = RecordingSurface::new(true, Some(receiver));
        let delivered = surface.delivered.clone();
        state.queue_root_plugin_surface("test", Box::new(surface));
        // The opening drain holds the surface until released.
        let _ = state.poll_root_plugin_surface(&client, launch.clone());
        assert!(state.plugin_surface.as_ref().unwrap().surface.is_none());
        let burst = key_burst(150);
        for event in &burst {
            let _ = state.handle_root_plugin_surface_event(event, &client, launch.clone());
        }
        let surface = state.plugin_surface.as_ref().unwrap();
        assert!(!surface.close_after_drain);
        assert_eq!(surface.deferred_input.len(), burst.len());
        release.send(()).unwrap();
        // Ownership returns, then a single poll replays the whole queued burst.
        tokio::time::timeout(Duration::from_secs(2), async {
            while state.plugin_surface.as_ref().unwrap().surface.is_none() {
                let _ = state.poll_root_plugin_surface(&client, launch.clone());
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("drain settles");
        let _ = state.poll_root_plugin_surface(&client, launch.clone());
        assert_eq!(*delivered.lock().unwrap(), burst);
        settle_root_surface(&mut state, &client, &launch).await;
        assert!(state.has_root_plugin_surface());
        assert_eq!(*delivered.lock().unwrap(), burst);
    }

    #[tokio::test]
    async fn surface_without_drain_work_handles_a_burst_in_place() {
        let mut state = loop_state();
        let client = bcode_client::BcodeClient::default_endpoint();
        let launch = super::super::plugin_surface_host::FreshSessionSettings::default();
        let surface = RecordingSurface::new(false, None);
        let delivered = surface.delivered.clone();
        let drains = surface.drains.clone();
        state.queue_root_plugin_surface("test", Box::new(surface));
        settle_root_surface(&mut state, &client, &launch).await;
        let burst = key_burst(120);
        for event in &burst {
            let _ = state.handle_root_plugin_surface_event(event, &client, launch.clone());
            assert!(state.plugin_surface.as_ref().unwrap().surface.is_some());
        }
        assert_eq!(*delivered.lock().unwrap(), burst);
        settle_root_surface(&mut state, &client, &launch).await;
        assert_eq!(drains.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(*delivered.lock().unwrap(), burst);
    }

    #[tokio::test]
    async fn queued_pointer_motion_and_resizes_coalesce_while_keys_do_not() {
        use bmux_tui::event::{MouseEvent, MouseEventKind};
        use bmux_tui::geometry::{Point, Size};

        let mut state = loop_state();
        let client = bcode_client::BcodeClient::default_endpoint();
        let launch = super::super::plugin_surface_host::FreshSessionSettings::default();
        let (release, receiver) = tokio::sync::oneshot::channel();
        let surface = RecordingSurface::new(true, Some(receiver));
        let delivered = surface.delivered.clone();
        state.queue_root_plugin_surface("test", Box::new(surface));
        let _ = state.poll_root_plugin_surface(&client, launch.clone());
        let moved = |x| Event::Mouse(MouseEvent::new(MouseEventKind::Move, Point::new(x, 1)));
        let key = key_burst(1).remove(0);
        let queued = [
            moved(1),
            moved(2),
            moved(3),
            key.clone(),
            key.clone(),
            Event::Resize(Size::new(80, 24)),
            Event::Resize(Size::new(100, 30)),
            moved(4),
        ];
        for event in &queued {
            let _ = state.handle_root_plugin_surface_event(event, &client, launch.clone());
        }
        release.send(()).unwrap();
        settle_root_surface(&mut state, &client, &launch).await;
        assert_eq!(
            *delivered.lock().unwrap(),
            [
                moved(3),
                key.clone(),
                key,
                Event::Resize(Size::new(100, 30)),
                moved(4),
            ]
        );
    }

    fn loop_state() -> ChatLoopState {
        let client = bcode_client::BcodeClient::default_endpoint();
        let passive = client
            .clone()
            .with_daemon_availability(bcode_client::DaemonAvailability::RequireRunning);
        ChatLoopState::new(&client, &passive, false)
    }

    #[test]
    fn permission_refresh_preserves_focus_and_replaces_resolved_dialogs() {
        let permission = |id: &str| bcode_session_view_models::PermissionView {
            permission_id: id.to_owned(),
            session_id: Some(bcode_session_models::SessionId::new()),
            tool_call_id: id.to_owned(),
            tool_name: "shell.run".to_owned(),
            producer_plugin_id: None,
            arguments_json: "{}".to_owned(),
            batch: None,
            agent_id: "build".to_owned(),
            title: None,
            policy_source: None,
            detail: None,
            resolved: false,
            approved: None,
            can_remember: false,
            resources: Vec::new(),
            remember_options: Vec::new(),
            owner: None,
            settlement: None,
        };
        let first = permission("first");
        let second = permission("second");
        let mut dialog = None;
        reconcile_permission_dialog(&mut dialog, &[first.clone(), second.clone()]);
        assert_eq!(dialog.as_ref().unwrap().permission_id(), "first");
        reconcile_permission_dialog(&mut dialog, &[second.clone(), first]);
        assert_eq!(dialog.as_ref().unwrap().permission_id(), "first");
        reconcile_permission_dialog(&mut dialog, &[second]);
        assert_eq!(dialog.as_ref().unwrap().permission_id(), "second");
        reconcile_permission_dialog(&mut dialog, &[]);
        assert!(dialog.is_none());
    }

    #[test]
    fn reconcile_permission_dialog_resets_focus_and_confirmation_on_next_batch_item() {
        let batched = |id: &str, call_index: usize| bcode_session_view_models::PermissionView {
            permission_id: id.to_owned(),
            session_id: Some(bcode_session_models::SessionId::new()),
            tool_call_id: id.to_owned(),
            tool_name: "harness.delegate".to_owned(),
            producer_plugin_id: None,
            arguments_json: "{}".to_owned(),
            batch: Some(bcode_session_view_models::PermissionBatchView {
                batch_id: "batch-1".to_owned(),
                call_index,
                call_count: 5,
            }),
            agent_id: "build".to_owned(),
            title: None,
            policy_source: None,
            detail: None,
            resolved: false,
            approved: None,
            can_remember: false,
            resources: Vec::new(),
            remember_options: Vec::new(),
            owner: None,
            settlement: None,
        };
        let p0 = batched("p0", 0);
        let p1 = batched("p1", 1);
        let p2 = batched("p2", 2);
        let mut dialog = None;
        reconcile_permission_dialog(&mut dialog, &[p0, p1.clone(), p2.clone()]);
        let active = dialog.as_mut().expect("first batch item");
        assert_eq!(active.permission_id(), "p0");
        assert_eq!(active.focused_action_index(), 0);
        assert_eq!(active.batch_remaining_count(), Some(3));
        // Arm a decline confirmation on item 0.
        let outcome = active.handle_action(super::super::keymap::BmuxAction::PermissionDeny);
        assert!(matches!(
            outcome,
            super::super::permission_dialog::PermissionDialogOutcome::ConfirmationRequired(_)
        ));
        assert!(active.pending_decline().is_some());

        // When item 0 disappears and item 1 opens, focus and confirmation must reset cleanly.
        reconcile_permission_dialog(&mut dialog, &[p1, p2]);
        let next = dialog.as_ref().expect("second batch item");
        assert_eq!(next.permission_id(), "p1");
        assert_eq!(next.focused_action_index(), 0);
        assert_eq!(next.focused_label(), "approve once");
        assert!(next.pending_decline().is_none());
        assert_eq!(next.batch_remaining_count(), Some(2));
    }

    #[tokio::test]
    async fn session_picker_rejects_old_subscription_results() {
        let mut state = loop_state();
        state.session_picker_generation = 2;
        state.session_picker = Some(super::super::session_picker::SessionPickerApp::new(
            Vec::new(),
        ));
        let initial = state.session_picker.as_ref().unwrap().status().to_owned();
        state.apply_session_picker_result(1, Err(ClientError::Protocol("old connection".into())));
        assert_eq!(state.session_picker.as_ref().unwrap().status(), initial);
        state.apply_session_picker_result(
            2,
            Err(ClientError::Protocol("current connection".into())),
        );
        assert!(
            state
                .session_picker
                .as_ref()
                .unwrap()
                .status()
                .contains("current connection")
        );
        state.session_picker = None;
        state
            .apply_session_picker_result(2, Err(ClientError::Protocol("closed connection".into())));
        assert!(state.session_picker.is_none());
    }

    #[tokio::test]
    async fn only_the_open_list_is_filled_and_its_search_stays() {
        use super::super::session_list_loader::SessionListAddition;
        use super::super::session_picker::SessionPickerApp;
        use bcode_session_models::{SessionCatalogPage, SessionCatalogStatus};
        let mut state = loop_state();
        state.session_picker_generation = 4;
        let mut picker = SessionPickerApp::new(Vec::new());
        *picker.filter_mut() = super::super::text_input_flow::state_with_text("東京 query", false);
        state.session_picker = Some(picker);
        let page = || SessionCatalogPage {
            unclassified_origin_count: 0,
            sessions: Vec::new(),
            catalog_status: SessionCatalogStatus::Loaded,
            catalog_sources: Vec::new(),
            catalog_revision: 2,
            next_cursor: Some(bcode_session_models::SessionCatalogCursor {
                scope: bcode_session_models::SessionDiscoveryScope::AllWorkingDirectories,
                query: bcode_session_models::SessionCatalogQuery::default(),
                revision: 1,
                location_index: 0,
                after: None,
            }),
        };
        let addition = || SessionListAddition::Elsewhere {
            plugin_id: "example.places".to_owned(),
            sessions: Vec::new(),
        };
        let before = state.session_picker.clone();
        state.apply_session_picker_result(3, Ok(page()));
        state.add_to_session_picker(3, addition());
        assert_eq!(state.session_picker, before, "an earlier list");
        state.apply_session_picker_result(4, Ok(page()));
        state.add_to_session_picker(4, addition());
        let picker = state.session_picker.as_ref().unwrap();
        assert!(picker.has_older());
        assert_eq!(picker.filter().buffer().text(), "東京 query");
    }

    fn surface(interaction_id: &str) -> InteractiveSurfaceState {
        InteractiveSurfaceState::from_surface_for_test(
            interaction_id,
            Box::new(PassiveSurface),
            &BmuxKeyMap::from_config(&bcode_config::TuiConfig::default()),
        )
    }

    fn resolved_event(exchange_id: &str) -> SessionEventKind {
        SessionEventKind::ToolExchangeResolved {
            event: bcode_session_models::ToolExchangeResolutionEvent {
                invocation_id: format!("call-{exchange_id}"),
                exchange_id: exchange_id.to_owned(),
                resolution: bcode_session_models::ToolExchangeResolution::Cancelled,
            },
        }
    }

    #[tokio::test]
    async fn authoritative_resolution_closes_active_surface_in_every_presentation_state() {
        let geometries = [
            None,
            Some(InteractiveSurfaceGeometry {
                placement: InteractiveSurfacePlacement::Transcript,
                logical_height: 20,
                visible_logical_offset: 0,
                destination: Rect::new(0, 0, 80, 10),
            }),
            Some(InteractiveSurfaceGeometry {
                placement: InteractiveSurfacePlacement::Transcript,
                logical_height: 20,
                visible_logical_offset: 5,
                destination: Rect::new(0, 0, 80, 10),
            }),
            Some(InteractiveSurfaceGeometry {
                placement: InteractiveSurfacePlacement::Transcript,
                logical_height: 20,
                visible_logical_offset: 20,
                destination: Rect::new(0, 0, 80, 0),
            }),
            Some(InteractiveSurfaceGeometry {
                placement: InteractiveSurfacePlacement::Pinned,
                logical_height: 20,
                visible_logical_offset: 5,
                destination: Rect::new(0, 0, 80, 10),
            }),
        ];

        for geometry in geometries {
            let mut state = loop_state();
            state.install_interactive_surface_for_test(surface("resolved"));
            state.set_interactive_surface_geometry_for_test(geometry);
            observe_interactive_surface_event(&mut state, None, &resolved_event("resolved"));
            assert!(!state.has_interactive_surface());
        }
    }

    #[tokio::test]
    async fn resolution_removes_opening_and_queued_requests_and_stale_open_cannot_reopen() {
        let mut state = loop_state();
        assert!(state.interactive_surface_queue.enqueue(
            InteractiveSurfaceRequest::new("opening", "surface", "{}"),
            None,
        ));
        assert!(state.interactive_surface_queue.enqueue(
            InteractiveSurfaceRequest::new("queued", "surface", "{}"),
            None,
        ));
        assert!(!state.interactive_surface_queue.enqueue(
            InteractiveSurfaceRequest::new("queued", "surface", "{}"),
            None,
        ));
        assert_eq!(
            state.interactive_surface_queue.interaction_ids(),
            ["opening", "queued"]
        );

        observe_interactive_surface_event(&mut state, None, &resolved_event("opening"));
        assert_eq!(
            state.interactive_surface_queue.interaction_ids(),
            ["queued"]
        );
        assert_eq!(
            state.complete_interactive_surface_open(Ok(Box::new(surface("opening")))),
            InteractiveSurfaceOpenCompletion::Stale
        );
        assert!(!state.has_interactive_surface());
        assert_eq!(
            state.interactive_surface_queue.interaction_ids(),
            ["queued"]
        );

        observe_interactive_surface_event(&mut state, None, &resolved_event("queued"));
        assert_eq!(
            state.interactive_surface_queue.interaction_ids(),
            [] as [&str; 0]
        );
    }

    #[tokio::test]
    async fn failed_open_is_distinct_from_stale_completion_and_defers_retry() {
        let mut state = loop_state();
        assert!(state.interactive_surface_queue.enqueue(
            InteractiveSurfaceRequest::new("first", "surface", "{}"),
            None,
        ));

        assert_eq!(
            state.complete_interactive_surface_open(Err(InteractiveSurfaceRequest::new(
                "first", "surface", "{}"
            )
            .transient("unavailable"))),
            InteractiveSurfaceOpenCompletion::Failed(None)
        );
        assert!(state.next_surface_open_request().is_none());
        assert!(
            state
                .next_interactive_surface_retry_at(Instant::now())
                .is_some()
        );
        assert_eq!(state.interactive_surface_queue.interaction_ids(), ["first"]);
    }

    #[tokio::test]
    async fn an_open_question_makes_room_for_a_newer_request_until_the_user_turns_to_it() {
        let mut state = loop_state();
        let enqueue = |state: &mut ChatLoopState, id: &str| {
            assert!(
                state
                    .interactive_surface_queue
                    .enqueue(InteractiveSurfaceRequest::new(id, "surface", "{}"), None)
            );
        };
        let next = |state: &ChatLoopState| {
            state
                .next_surface_open_request()
                .map(|request| request.interaction_id().to_owned())
        };
        enqueue(&mut state, "first");
        assert_eq!(
            state.complete_interactive_surface_open(Ok(Box::new(
                surface("first").session_owned_for_test()
            ))),
            InteractiveSurfaceOpenCompletion::Opened
        );
        assert!(!state.interactive_surface_takes_keys());

        // Answering is not interrupted by a newer request.
        enqueue(&mut state, "second");
        state.focus_session_owned_surface(true);
        assert_eq!(next(&state), None);
        assert_eq!(
            state.complete_interactive_surface_open(Ok(Box::new(surface("second")))),
            InteractiveSurfaceOpenCompletion::Stale
        );
        assert!(state.focus_next_session_owned_surface());
        assert_eq!(next(&state).as_deref(), Some("second"));
        assert_eq!(
            state.complete_interactive_surface_open(Ok(Box::new(
                surface("second").session_owned_for_test()
            ))),
            InteractiveSurfaceOpenCompletion::Opened
        );
        assert_eq!(state.active_interactive_surface_id(), Some("second"));
        // The first one waits its turn instead of trading places on its own.
        assert_eq!(state.interactive_surface_queue.interaction_ids(), ["first"]);
        assert_eq!(next(&state), None);

        // The user goes on to it, and gets to answer it once it was read.
        assert!(state.interactive_surface_holds_keys());
        assert!(!state.interactive_surface_takes_keys());
        assert!(state.focus_next_session_owned_surface());
        assert_eq!(next(&state).as_deref(), Some("first"));
        assert_eq!(
            state.complete_interactive_surface_open(Ok(Box::new(
                surface("first").session_owned_for_test()
            ))),
            InteractiveSurfaceOpenCompletion::Opened
        );
        assert_eq!(state.active_interactive_surface_id(), Some("first"));
        assert!(state.interactive_surface_holds_keys());

        // Once it is answered, the other one comes back by itself.
        observe_interactive_surface_event(&mut state, None, &resolved_event("first"));
        assert_eq!(next(&state).as_deref(), Some("second"));
    }

    #[tokio::test]
    async fn fifo_open_completion_requires_the_authoritative_queue_front() {
        let mut state = loop_state();
        for id in ["first", "second"] {
            assert!(
                state
                    .interactive_surface_queue
                    .enqueue(InteractiveSurfaceRequest::new(id, "surface", "{}"), None,)
            );
        }

        assert_eq!(
            state.complete_interactive_surface_open(Ok(Box::new(surface("second")))),
            InteractiveSurfaceOpenCompletion::Stale
        );
        assert_eq!(
            state.interactive_surface_queue.interaction_ids(),
            ["first", "second"]
        );
        assert_eq!(
            state.complete_interactive_surface_open(Ok(Box::new(surface("first")))),
            InteractiveSurfaceOpenCompletion::Opened
        );
        assert_eq!(state.active_interactive_surface_id(), Some("first"));
        assert_eq!(
            state.interactive_surface_queue.interaction_ids(),
            ["second"]
        );
    }
}

#[cfg(test)]
#[path = "appearance_picker_flow_tests.rs"]
mod appearance_picker_flow_tests;

/// Open the model switcher, or only ask the user to wait while a turn is running, a managed
/// conversation is not ready for input, or an external interaction is pending.
pub fn request_execution_picker(chat: &mut ActiveChat, state: &mut ChatLoopState) {
    // A second choice now could leave two sessions for what was meant as one.
    if refuse_while_agent_starts(chat, "choose another model") {
        return;
    }
    if chat.app.has_waiting_messages()
        || chat.app.managed_execution_session().is_some() && chat.app.awaits_receipt()
    {
        chat.app
            .set_status("Your messages are being sent. Try again in a moment.".into());
        return;
    }
    if !matches!(chat.app.activity(), super::activity::ActivityState::Idle)
        || (chat.app.managed_execution_session().is_some() && !chat.app.managed_input_ready())
        || !chat.app.pending_external_interactions().is_empty()
    {
        chat.app
            .set_status("Wait for the current turn to finish before changing model/backend".into());
        return;
    }
    super::model_switcher_host::open(chat, state);
}

/// Say that the user can `act` once the agent is ready, if one starts here now. Leaving would lose
/// track of it.
fn refuse_while_agent_starts(chat: &mut ActiveChat, act: &str) -> bool {
    let Some(agent) = chat.app.starting_agent().filter(|agent| !agent.failed) else {
        return false;
    };
    let status = format!(
        "{} is still starting. You can {act} when it is ready.",
        agent.chosen.label
    );
    chat.app.set_status(status);
    true
}

/// Leave the conversation to go on with a session in another place, and come back to it afterwards.
fn request_elsewhere(
    chat: &mut ActiveChat,
    state: &mut ChatLoopState,
    open: super::execution_flow::OpenElsewhere,
) {
    if refuse_while_agent_starts(chat, "open a session elsewhere") {
        return;
    }
    chat.app
        .set_status(format!("Opening the session on {}…", open.place));
    super::model_switcher_host::hand_off(
        chat,
        state,
        super::execution_flow::PendingSwitch::Elsewhere(open),
    );
}

#[cfg(test)]
mod external_connection_notice_tests {
    #[test]
    fn an_import_tells_every_warning_and_nothing_without_any() {
        assert_eq!(super::import_notice(&[]), None);
        assert_eq!(
            super::import_notice(&[
                bcode_ipc::SessionImportWarning::new("a", "replaced the partial session"),
                bcode_ipc::SessionImportWarning::counted("b", "skipped rows", 2),
            ])
            .as_deref(),
            Some("About this import:\n- replaced the partial session\n- skipped rows (2)")
        );
    }

    #[test]
    fn notice_names_each_new_source_once_and_is_absent_without_any() {
        assert_eq!(super::external_connection_notice(&[]), None);
        let message = super::external_connection_notice(&[
            "Codex (ChatGPT sign-in)".to_owned(),
            "OpenCode".to_owned(),
        ])
        .unwrap();
        assert!(message.starts_with("Found Codex (ChatGPT sign-in) and OpenCode credentials"));
        assert!(message.contains("/model"));
    }
}

#[cfg(all(test, unix))]
pub mod typed_input_tests {
    use std::time::Duration;

    /// A daemon status this build's client accepts.
    fn matching_daemon_status() -> bcode_ipc::DaemonStatus {
        let (_path, digest) = bcode_daemon_lifecycle::current_executable_identity()
            .expect("current executable identity");
        bcode_ipc::DaemonStatus {
            namespace: bcode_ipc::daemon_namespace(),
            protocol_version: u32::from(bcode_ipc::CURRENT_PROTOCOL_VERSION),
            artifact_id: Some(bcode_ipc::ArtifactId::current()),
            build_fingerprint: bcode_ipc::BUILD_FINGERPRINT.to_owned(),
            executable_digest: Some(digest),
            storage_writer_epoch: Some(bcode_ipc::CURRENT_SESSION_STORAGE_WRITER_EPOCH),
            session_event_schema_version: Some(
                bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            ),
            state_location_id: Some(bcode_ipc::state_location_id()),
            ..bcode_ipc::DaemonStatus::default()
        }
    }

    /// A stand-in daemon taking `count` typed inputs on one connection; joins with their sessions
    /// and their text.
    pub struct TypedInputDaemon {
        pub client: bcode_client::BcodeClient,
        received: tokio::task::JoinHandle<Vec<(bcode_session_models::SessionId, String)>>,
        directory: std::path::PathBuf,
    }

    impl TypedInputDaemon {
        /// The text of all typed inputs, once they arrived.
        pub async fn texts(&mut self) -> Vec<String> {
            let received = self.received().await.into_iter();
            received.map(|(_, text)| text).collect()
        }

        /// All typed inputs with their sessions, once they arrived.
        pub async fn received(&mut self) -> Vec<(bcode_session_models::SessionId, String)> {
            tokio::time::timeout(Duration::from_secs(10), &mut self.received)
                .await
                .expect("typed input arrives")
                .expect("daemon task")
        }
    }

    impl Drop for TypedInputDaemon {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.directory);
        }
    }

    pub fn typed_input_daemon(count: usize) -> TypedInputDaemon {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        let directory = std::path::PathBuf::from(format!(
            "/tmp/bct-{}",
            bcode_session_models::SessionId::new()
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .expect("socket directory");
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
            .expect("private socket directory");
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(directory.join("typed.sock"));
        let listener = bcode_ipc::LocalIpcListener::bind(&endpoint).expect("listener");
        let daemon = matching_daemon_status();
        let received = tokio::spawn(async move {
            let mut stream = listener.accept().await.expect("accept client");
            let hello = bcode_ipc::recv_envelope(&mut stream).await.expect("hello");
            let response = bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::Hello {
                protocol_version: bcode_ipc::ProtocolVersion(bcode_ipc::CURRENT_PROTOCOL_VERSION),
                client_id: bcode_session_models::ClientId::new(),
                daemon,
            });
            let envelope =
                bcode_ipc::response_envelope(hello.request_id, &response).expect("hello response");
            bcode_ipc::send_envelope(&mut stream, &envelope)
                .await
                .expect("send hello");
            let mut received = Vec::new();
            while received.len() < count {
                let request = bcode_ipc::recv_envelope(&mut stream)
                    .await
                    .expect("typed input request");
                let bcode_ipc::Request::InvocationInput { session_id, input } =
                    bcode_ipc::decode_request(&request.payload).expect("decode request")
                else {
                    panic!("expected typed input");
                };
                let text = input.payload["text"].as_str().unwrap();
                received.push((session_id, text.to_owned()));
                let accepted = bcode_ipc::response_envelope(
                    request.request_id,
                    &bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::InvocationInputAccepted),
                )
                .expect("accepted response");
                bcode_ipc::send_envelope(&mut stream, &accepted)
                    .await
                    .expect("send accepted");
            }
            // Every keystroke came on the one connection.
            assert!(
                tokio::time::timeout(Duration::from_millis(250), listener.accept())
                    .await
                    .is_err()
            );
            received
        });
        TypedInputDaemon {
            client: bcode_client::BcodeClient::new(endpoint)
                .with_daemon_availability(bcode_client::DaemonAvailability::RequireRunning)
                .with_request_timeout(Duration::from_secs(5)),
            received,
            directory,
        }
    }

    fn typed(text: &str) -> bcode_tool::ToolInvocationInput {
        bcode_tool::ToolInvocationInput {
            invocation_id: "call".into(),
            input_id: format!("typed-{text}"),
            producer_id: "bcode.shell".into(),
            schema: "bcode.shell.invocation-input".into(),
            schema_version: 1,
            payload: serde_json::json!({"type": "input", "text": text}),
        }
    }

    #[tokio::test]
    async fn typed_input_reaches_the_daemon_in_order_on_one_connection() {
        let mut daemon = typed_input_daemon(3);
        let session_id = bcode_session_models::SessionId::new();
        let mut state = super::ChatLoopState::new(&daemon.client, &daemon.client, false);
        for text in ["a", "b", "\r"] {
            state.send_typed_input(session_id, typed(text));
        }
        assert_eq!(daemon.texts().await, ["a", "b", "\r"]);
        drop(state);
    }

    /// The daemon refuses what comes for a command on another connection than its first input.
    #[tokio::test]
    async fn typed_input_goes_with_the_sizes_of_its_card() {
        let mut daemon = typed_input_daemon(3);
        let session_id = bcode_session_models::SessionId::new();
        let mut state = super::ChatLoopState::new(&daemon.client, &daemon.client, false);
        state.send_viewport_inputs(daemon.client.clone(), session_id, vec![typed("size")]);
        state.viewport_input_task.take().unwrap().await.unwrap();
        for text in ["a", "b"] {
            state.send_typed_input(session_id, typed(text));
        }
        assert_eq!(daemon.texts().await, ["size", "a", "b"]);
        drop(state);
    }

    #[tokio::test]
    async fn typed_input_arrives_when_another_session_opens_at_once() {
        let mut daemon = typed_input_daemon(2);
        let session_id = bcode_session_models::SessionId::new();
        let mut state = super::ChatLoopState::new(&daemon.client, &daemon.client, false);
        for text in ["a", "\r"] {
            state.send_typed_input(session_id, typed(text));
        }
        state.session_changed(Some(bcode_session_models::SessionId::new()));
        assert_eq!(daemon.texts().await, ["a", "\r"]);
        drop(state);
    }
}
