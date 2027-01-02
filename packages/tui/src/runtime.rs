//! TUI startup flow.

#[cfg(all(test, unix))]
#[path = "managed_chat_tests.rs"]
mod managed_chat_tests;

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use bcode_client::{BcodeClient, DaemonAvailability};
use bcode_session_models::SessionId;
use bmux_tui::geometry::Rect;
use bmux_tui::terminal::Terminal;

use super::app::{BmuxApp, ManagedExitRequest};
use super::between_views::{BetweenViews, Carried, LeftBehind, TypedAhead};
use super::effects::{TuiEffect, TuiEffectQueue};
use super::{TuiError, chat_loop, history_flow, root_program, session_flow};

/// Why the conversation gave the terminal back.
#[derive(Debug)]
pub enum ChatEnd {
    /// The user closed it.
    Closed,
    /// A choice needs the shell to carry it out.
    ExecutionPicker(crate::ExecutionPickerRequest),
    /// The agent that started behind the conversation has its session.
    Started(crate::agent_start::OpenedAgent),
}

/// Attach to a session and run the active chat loop.
#[allow(clippy::future_not_send, dead_code)]
pub async fn run_event_loop<W: Write + Send>(
    terminal: &mut Terminal<&mut W>,
    session_id: Option<SessionId>,
) -> Result<ChatEnd, TuiError> {
    Box::pin(run_event_loop_with_static_bundled(
        terminal,
        session_id,
        &[],
        super::TuiLaunchOptions::default(),
    ))
    .await
}

/// Mount a plugin surface using resources loaded while the outer shell showed progress.
///
/// # Errors
/// Returns plugin/root runtime errors.
#[allow(clippy::future_not_send)]
pub async fn run_prepared_plugin_surface<W: Write>(
    terminal: &mut Terminal<&mut W>,
    plugin_id: impl Into<String>,
    surface: bcode_plugin_sdk::tui::BoxedPluginTuiSurface,
    presentation: PreparedPresentation,
) -> Result<Option<serde_json::Value>, TuiError> {
    let plugin_id = plugin_id.into();
    let (runtime, handle) = {
        let model =
            prepare_plugin_surface_model(terminal, plugin_id.clone(), surface, presentation);
        root_program::runtime(terminal, model)
    };
    let input_gate = std::sync::Arc::default();
    let mut model = Box::pin(root_program::run(runtime, handle, input_gate)).await?;
    let outcome = model
        .take_plugin_surface_result()
        .filter(|(closed_plugin_id, _)| closed_plugin_id == &plugin_id)
        .and_then(|(_, outcome)| outcome);
    let failed = bcode_plugin_sdk::tui::portable::SurfaceFailure::from_outcome(outcome.as_ref());
    if failed.is_some() {
        return Err(TuiError::PluginService {
            code: "frontend_failed".to_owned(),
            message: model.frontend_failure(&plugin_id),
        });
    }
    drop(model);
    Ok(outcome)
}

fn prepare_plugin_surface_model<W: Write>(
    terminal: &Terminal<&mut W>,
    plugin_id: String,
    surface: bcode_plugin_sdk::tui::BoxedPluginTuiSurface,
    presentation: PreparedPresentation,
) -> root_program::BcodeRuntimeModel {
    let InitializedTui {
        client,
        settings,
        chat,
        ..
    } = initialize_tui_with_presentation(
        terminal.area(),
        None,
        &super::static_bundled_plugins(),
        super::TuiLaunchOptions::default(),
        presentation,
        None,
    );
    let passive_client = client
        .clone()
        .with_daemon_availability(DaemonAvailability::RequireRunning);
    let loop_state =
        chat_loop::ChatLoopState::new(&client, &passive_client, settings.metrics_enabled());
    drop(passive_client);
    drop(client);
    let mut model = root_program::BcodeRuntimeModel::new(chat, settings, loop_state);
    model.queue_standalone_plugin_surface(plugin_id, surface);
    model
}

/// Attach to a session and run the active chat loop with caller-provided static bundled plugins.
#[allow(clippy::future_not_send)]
pub async fn run_event_loop_with_static_bundled<W: Write + Send>(
    terminal: &mut Terminal<&mut W>,
    session_id: Option<SessionId>,
    static_plugins: &[bcode_plugin::StaticBundledPlugin],
    launch_options: super::TuiLaunchOptions,
) -> Result<ChatEnd, TuiError> {
    let connection = prepare_connection(session_id).await?;
    Box::pin(run_prepared_chat(
        terminal,
        connection,
        static_plugins,
        launch_options,
    ))
    .await
}

pub struct PreparedConnection {
    session_id: Option<SessionId>,
    publisher: Option<super::resurrection::Publisher>,
    warning: Option<String>,
}

pub async fn prepare_connection(
    session_id: Option<SessionId>,
) -> Result<PreparedConnection, TuiError> {
    let config = bcode_config::load_config();
    let (session_id, publisher, warning) = if let Ok(config) = &config {
        super::resurrection::connect(&config.tui.session_resurrection, session_id).await?
    } else {
        // Preserve the existing in-TUI configuration error reporting path.
        (session_id, None, None)
    };
    Ok(PreparedConnection {
        session_id,
        publisher,
        warning,
    })
}

#[allow(clippy::future_not_send)]
pub async fn run_prepared_chat<W: Write + Send>(
    terminal: &mut Terminal<&mut W>,
    connection: PreparedConnection,
    static_plugins: &[bcode_plugin::StaticBundledPlugin],
    launch_options: super::TuiLaunchOptions,
) -> Result<ChatEnd, TuiError> {
    let PreparedConnection {
        session_id,
        publisher,
        warning,
    } = connection;
    let mut initialized =
        initialize_tui(terminal.area(), session_id, static_plugins, launch_options);
    if let Some(warning) = warning {
        initialized.chat.app.set_status(warning);
    }
    Box::pin(run_root(
        terminal,
        initialized,
        publisher,
        None,
        None,
        BetweenViews::default(),
    ))
    .await
}

/// Configuration and plugin resources prepared without constructing terminal or session state.
pub struct PreparedPresentation {
    config: Result<bcode_config::BcodeConfig, bcode_config::ConfigError>,
    streaming_override:
        Result<Option<bcode_config::StreamingPresentationOverride>, bcode_config::ConfigError>,
    presentation:
        Result<Arc<super::plugin_tui::PluginTuiPresentation>, bcode_plugin::PluginLoadError>,
    structure_rules:
        Result<Vec<bcode_presentation_policy::models::PresentationRule>, bcode_config::ConfigError>,
    appearance: SavedAppearance,
}

/// Interactive appearance and sidebar choices loaded once during startup.
struct SavedAppearance {
    sidebar: Option<bcode_config::SavedTuiSidebar>,
    theme: Result<Option<String>, String>,
    profile: Result<Option<String>, String>,
    contrast: Result<
        std::collections::BTreeMap<String, bcode_tui_theme::adjustment::ContrastOverride>,
        String,
    >,
}

impl SavedAppearance {
    fn load() -> Self {
        Self {
            sidebar: bcode_config::load_tui_sidebar_from(&bcode_config::default_tui_state_path())
                .unwrap_or_else(|_| {
                    tracing::warn!("could not read sidebar preference; using startup defaults");
                    None
                }),
            theme: bcode_config::load_tui_theme_selection().map_err(|error| error.to_string()),
            profile: bcode_config::load_tui_profile_selection().map_err(|error| error.to_string()),
            contrast: bcode_config::load_tui_contrast_overrides()
                .map_err(|error| error.to_string()),
        }
    }
}

/// Prepare synchronous native-plugin/configuration loading on a blocking worker.
///
/// # Errors
/// Returns worker failure; configuration/plugin failures retain the existing in-root reporting.
pub async fn prepare_presentation(
    static_plugins: &[bcode_plugin::StaticBundledPlugin],
) -> Result<PreparedPresentation, TuiError> {
    let plugins = static_plugins.to_vec();
    Ok(tokio::task::spawn_blocking(move || load_presentation(&plugins, None)).await?)
}

/// Prepare explicitly selected frontend artifacts on the blocking startup worker.
/// The supplied selection is authoritative; failure never retries bundled frontend discovery.
///
/// # Errors
/// Returns worker failure; configuration and frontend failures are reported by the root screen.
pub async fn prepare_selected_presentation(
    startup: super::plugin_tui::SelectedFrontendStartup,
) -> Result<PreparedPresentation, TuiError> {
    Ok(tokio::task::spawn_blocking(move || {
        let config = bcode_config::load_config();
        let streaming_override = bcode_config::load_tui_streaming_presentation_override();
        let structure_rules = bcode_config::load_tui_presentation_rules();
        let appearance = SavedAppearance::load();
        let visual = config
            .as_ref()
            .map_or_default(|config| config.tui.visual_adapters.clone());
        let presentation =
            super::plugin_tui::PluginTuiPresentation::with_selected_frontend_deployments(
                startup.runtime,
                visual,
                startup.deployments,
                startup.portable.as_deref(),
            )
            .map(Arc::new);
        PreparedPresentation {
            config,
            streaming_override,
            presentation,
            structure_rules,
            appearance,
        }
    })
    .await?)
}

/// Plugin presentation shared by the chat screens of one terminal journey.
///
/// Loading a presentation discovers, loads and activates every selected plugin, so screens
/// entered after switching sessions or execution reuse the one already loaded for the same
/// effective configuration. A changed configuration loads a fresh one. The presentation is
/// retained only while a [`PresentationCacheScope`] is alive, so its frontends are released
/// when the journey that owns the terminal ends.
struct PresentationCache {
    scopes: usize,
    entry: Option<(String, Arc<super::plugin_tui::PluginTuiPresentation>)>,
}

static PRESENTATION_CACHE: std::sync::Mutex<PresentationCache> =
    std::sync::Mutex::new(PresentationCache {
        scopes: 0,
        entry: None,
    });

/// Keeps loaded plugin presentation available to later chat screens until dropped.
pub struct PresentationCacheScope(());

impl PresentationCacheScope {
    /// Retain loaded plugin presentation for reuse until the returned scope is dropped.
    #[must_use]
    pub fn enter() -> Self {
        if let Ok(mut cache) = PRESENTATION_CACHE.lock() {
            cache.scopes += 1;
        }
        Self(())
    }
}

impl Drop for PresentationCacheScope {
    fn drop(&mut self) {
        let released = PRESENTATION_CACHE.lock().ok().and_then(|mut cache| {
            cache.scopes = cache.scopes.saturating_sub(1);
            if cache.scopes == 0 {
                cache.entry.take()
            } else {
                None
            }
        });
        // Frontend shutdown runs outside the lock.
        drop(released);
    }
}

fn cached_presentation(key: &str) -> Option<Arc<super::plugin_tui::PluginTuiPresentation>> {
    let cache = PRESENTATION_CACHE.lock().ok()?;
    cache
        .entry
        .as_ref()
        .filter(|(cached, _)| cached == key)
        .map(|(_, presentation)| Arc::clone(presentation))
}

fn retain_presentation(key: String, presentation: &Arc<super::plugin_tui::PluginTuiPresentation>) {
    let replaced = PRESENTATION_CACHE.lock().ok().and_then(|mut cache| {
        if cache.scopes == 0 {
            return None;
        }
        cache.entry.replace((key, Arc::clone(presentation)))
    });
    drop(replaced);
}

impl PreparedPresentation {
    /// The loaded plugins and their frontends.
    ///
    /// # Errors
    /// Returns why they did not load.
    pub const fn plugins(
        &self,
    ) -> Result<&Arc<super::plugin_tui::PluginTuiPresentation>, &bcode_plugin::PluginLoadError>
    {
        self.presentation.as_ref()
    }
}

/// The plugins `config` selects, or every plugin when it does not load, and `required`.
pub fn presentation_selection(
    config: Option<&bcode_config::BcodeConfig>,
    static_plugins: &[bcode_plugin::StaticBundledPlugin],
    required: Option<&str>,
) -> bcode_plugin::PluginSelection {
    let mut selection = config.map_or_else(bcode_plugin::PluginSelection::all_enabled, |config| {
        let ids =
            bcode_plugin::static_bundled_default_plugin_ids(static_plugins).unwrap_or_default();
        bcode_config::plugin_selection_with_default_plugin_ids(config, &ids)
    });
    if let Some(required) = required
        && !selection.is_enabled(required)
    {
        selection.disabled.remove(required);
        selection.enabled.insert(required.to_owned());
    }
    selection
}

/// Load configuration and the plugins it selects, on a blocking worker.
///
/// `required` is loaded whatever the configuration selects: naming one of its screens on the
/// command line asks for that plugin.
pub fn load_presentation(
    static_plugins: &[bcode_plugin::StaticBundledPlugin],
    required: Option<&str>,
) -> PreparedPresentation {
    let config = bcode_config::load_config();
    let streaming_override = bcode_config::load_tui_streaming_presentation_override();
    let structure_rules = bcode_config::load_tui_presentation_rules();
    let appearance = SavedAppearance::load();
    let presentation_config = config.as_ref().ok();
    if let Some(config) = presentation_config {
        // A surface may open before the first frame, which applies this too.
        super::plugin_page_surface::set_engine_config(
            &super::transcript_v2_host::pages::live::PageEngineConfig::of(&config.page),
        );
    }
    let selection = presentation_selection(presentation_config, static_plugins, required);
    let key = presentation_config
        .and_then(|config| bcode_config::encode_effective_config(config).ok())
        .map(|config| format!("{config}\n{selection:?}"));
    if let Some(presentation) = key.as_deref().and_then(cached_presentation) {
        return PreparedPresentation {
            config,
            streaming_override,
            presentation: Ok(presentation),
            structure_rules,
            appearance,
        };
    }
    let visual = presentation_config.map_or_default(|config| config.tui.visual_adapters.clone());
    let presentation = super::plugin_tui::load_default_presentation_with_static_bundled(
        &selection,
        visual,
        static_plugins,
    )
    .map(Arc::new);
    if let (Some(key), Ok(presentation)) = (key, &presentation) {
        retain_presentation(key, presentation);
    }
    PreparedPresentation {
        config,
        streaming_override,
        presentation,
        structure_rules,
        appearance,
    }
}

/// What a chat screen shows at first beside its conversation.
#[derive(Debug)]
pub struct ChatStart {
    /// Another model that the agent of the conversation gets.
    pub change: Option<ModelChange>,
    /// Open the session list over the conversation.
    pub session_list: Option<crate::SessionListStart>,
    /// What the conversation tells first, such as why its agent does not run.
    pub notice: Option<String>,
}

/// Mount prepared resources, keeping all application/terminal construction on the foreground.
///
/// # Errors
/// Returns root runtime errors.
#[allow(clippy::future_not_send)]
pub async fn run_prepared_chat_with_presentation<W: Write + Send>(
    terminal: &mut Terminal<&mut W>,
    connection: PreparedConnection,
    presentation: PreparedPresentation,
    static_plugins: &[bcode_plugin::StaticBundledPlugin],
    launch_options: super::TuiLaunchOptions,
    start: ChatStart,
    between: BetweenViews,
) -> Result<ChatEnd, TuiError> {
    let mut initialized = initialize_tui_with_presentation(
        terminal.area(),
        connection.session_id,
        static_plugins,
        launch_options,
        presentation,
        None,
    );
    if let Some(draft) = between.carried.take().draft {
        initialized.chat.app.replace_composer_with(&draft);
    }
    initialized.session_list = start.session_list;
    if let Some(notice) = start.notice {
        initialized.chat.app.set_status(notice.clone());
        initialized.chat.app.push_ephemeral_system_plain(notice);
    }
    if let Some(warning) = connection.warning {
        initialized.chat.app.set_status(warning);
    }
    Box::pin(run_root(
        terminal,
        initialized,
        connection.publisher,
        None,
        start.change,
        between,
    ))
    .await
}

/// How a conversation without a session belongs to an external agent.
pub enum AgentEntry {
    /// The agent starts.
    Starting(crate::AgentStart),
    /// It could not be used, so that another choice comes first.
    Unstarted(crate::agent_start::ChosenAgent),
}

/// Open the conversation of an agent that has no session yet, with `draft` in the composer.
///
/// Nothing is waited for: the daemon is not needed to write, and a start runs already.
pub async fn run_agent_entry_chat<W: Write + Send>(
    terminal: &mut Terminal<&mut W>,
    entry: AgentEntry,
    presentation: PreparedPresentation,
    static_plugins: &[bcode_plugin::StaticBundledPlugin],
    launch_options: super::TuiLaunchOptions,
    draft: String,
    between: BetweenViews,
) -> Result<ChatEnd, TuiError> {
    let mut initialized = initialize_tui_with_presentation(
        terminal.area(),
        None,
        static_plugins,
        launch_options,
        presentation,
        Some(&entry),
    );
    if !draft.is_empty() {
        initialized.chat.app.replace_composer_with(&draft);
    }
    let start = match entry {
        AgentEntry::Starting(start) => Some(start),
        AgentEntry::Unstarted(_) => None,
    };
    Box::pin(run_root(terminal, initialized, None, start, None, between)).await
}

struct InitializedTui {
    /// Open the session list over the conversation.
    session_list: Option<crate::SessionListStart>,
    client: BcodeClient,
    settings: chat_loop::TuiRuntimeSettings,
    chat: session_flow::ActiveChat,
    declarative_streaming_policy: bcode_config::PresentationStreamingConfig,
    streaming_presentation_override: Option<bcode_config::StreamingPresentationOverride>,
}

fn initialize_tui(
    terminal_area: Rect,
    session_id: Option<SessionId>,
    static_plugins: &[bcode_plugin::StaticBundledPlugin],
    launch_options: super::TuiLaunchOptions,
) -> InitializedTui {
    initialize_tui_with_presentation(
        terminal_area,
        session_id,
        static_plugins,
        launch_options,
        load_presentation(static_plugins, None),
        None,
    )
}

/// A chat without a session, as the chat screen begins: what a transcript outside of it
/// ([`crate::embedded_transcript`]) is presented with. Loads plugins, so it belongs on a blocking
/// thread. Nothing that a chat screen starts at its beginning is started.
pub fn sessionless_chat(
    static_plugins: &[bcode_plugin::StaticBundledPlugin],
) -> crate::embedded_transcript::Presentation {
    let InitializedTui { settings, chat, .. } = initialize_tui(
        Rect::default(),
        None,
        static_plugins,
        super::TuiLaunchOptions::default(),
    );
    crate::embedded_transcript::Presentation {
        app: chat.app,
        settings,
    }
}

fn initialize_tui_with_presentation(
    terminal_area: Rect,
    session_id: Option<SessionId>,
    static_plugins: &[bcode_plugin::StaticBundledPlugin],
    launch_options: super::TuiLaunchOptions,
    presentation: PreparedPresentation,
    entry: Option<&AgentEntry>,
) -> InitializedTui {
    let PreparedPresentation {
        config,
        streaming_override: streaming_presentation_override,
        presentation,
        structure_rules,
        appearance,
    } = presentation;
    let client = config
        .as_ref()
        .map_or_else(
            |_| BcodeClient::default_endpoint(),
            |config| {
                BcodeClient::default_endpoint()
                    .with_request_timeout(Duration::from_secs(config.client.request_timeout_secs))
            },
        )
        .with_interaction_adapters(
            presentation
                .as_ref()
                .map_or_default(|presentation| presentation.interaction_adapters()),
        );
    let (event_sender, event_receiver) = history_flow::session_stream_channel();
    let mut app = BmuxApp::new_with_history(session_id, &[], &[]);
    // The bypass indicator follows each session's mode (`BmuxApp::permission_mode`).
    app.set_launch_permission_mode(launch_options.permission_mode);
    app.set_execution_mode_indicator(
        (launch_options.tool_policy == bcode_session_models::TurnToolPolicy::Disabled)
            .then(|| "TOOLS DISABLED".to_owned()),
    );
    match presentation {
        Ok(presentation) => app.set_plugin_presentation(presentation),
        Err(error) => app.set_status(format!("plugin presentation unavailable: {error}")),
    }
    match entry {
        Some(AgentEntry::Starting(start)) => app.begin_agent_start(start.chosen.clone()),
        Some(AgentEntry::Unstarted(chosen)) => app.await_agent_choice(chosen.clone()),
        None => {}
    }
    let agents = session_flow::AgentCatalog::default();
    agents.refresh_app_agent_metadata(&mut app);
    let launch_working_directory = std::env::current_dir().unwrap_or_else(|_| ".".into());
    let mut settings =
        chat_loop::TuiRuntimeSettings::bootstrap(launch_working_directory.clone(), static_plugins)
            .with_launch_options(launch_options);
    if let Ok(config) = &config {
        settings.set_metrics_enabled(config.metrics.enabled);
    }
    let mut chat = session_flow::ActiveChat {
        app,
        agents,
        attachment: session_flow::ChatSessionAttachment::Draft,
        event_sender,
        event_receiver,
        event_task: None,
        opening_session_progress: None,
        pending_effects: TuiEffectQueue::default(),
    };
    let (declarative_streaming_policy, effective_streaming_override) = apply_initial_config(
        config,
        streaming_presentation_override,
        appearance,
        session_id,
        &launch_working_directory,
        &mut settings,
        &mut chat,
    );
    match structure_rules {
        Ok(rules) => {
            chat.app.apply_user_structure_rules(rules);
        }
        Err(error) => chat
            .app
            .set_status(format!("TUI presentation rules unavailable: {error}")),
    }
    chat.start_effect(TuiEffect::LoadAgentCatalog);
    if let Some(session_id) = session_id {
        let initial_window_request = session_flow::initial_transcript_window_request(
            super::render::transcript_area_for_frame(&chat.app, terminal_area),
        );
        session_flow::start_switch_session(&mut chat, session_id, initial_window_request);
    } else if entry.is_none() {
        chat.app.set_status("New draft".to_owned());
    }
    // Last, because opening a session replaces the app that holds the message. If the open fails,
    // the root model shows it again.
    settings.announce_configuration_notices(&mut chat);
    InitializedTui {
        session_list: None,
        client,
        settings,
        chat,
        declarative_streaming_policy,
        streaming_presentation_override: effective_streaming_override,
    }
}

fn apply_initial_config(
    config: Result<bcode_config::BcodeConfig, bcode_config::ConfigError>,
    streaming_override: Result<
        Option<bcode_config::StreamingPresentationOverride>,
        bcode_config::ConfigError,
    >,
    appearance: SavedAppearance,
    session_id: Option<SessionId>,
    launch_working_directory: &std::path::Path,
    settings: &mut chat_loop::TuiRuntimeSettings,
    chat: &mut session_flow::ActiveChat,
) -> (
    bcode_config::PresentationStreamingConfig,
    Option<bcode_config::StreamingPresentationOverride>,
) {
    if let Some(sidebar) = appearance.sidebar {
        chat.app.load_sidebar(&sidebar);
    }
    let Ok(config) = config else {
        chat.start_effect(TuiEffect::LoadConfig);
        return (bcode_config::PresentationStreamingConfig::default(), None);
    };
    // An external agent runs under its own account; Bcode's providers are not looked at for it.
    if !chat.app.external_agent_only() {
        chat.app.interactive_history = config.startup_snapshot.clone().map(|selection| {
            crate::interactive_history::InteractiveHistory::new(
                selection,
                launch_working_directory.to_path_buf(),
            )
        });
        let description = config
            .startup_source
            .launch_description()
            .unwrap_or_else(|reason| reason);
        chat.app.set_status(description.to_owned());
    }
    settings.apply_tui_config(&config.tui);
    if let Err(error) = chat.app.apply_plugin_presentation_config(&config) {
        chat.app.set_status(format!(
            "plugin presentation configuration unavailable: {error}"
        ));
    }
    if let Some(presentation) = chat.app.plugin_presentation() {
        settings.integrate_keymap_contributors(presentation.keymap_actions());
    }
    chat.app
        .set_effective_keymap(settings.keymap().shared_registry());
    settings.set_completion_settings(config.presentation.completion);
    settings.set_permissions(config.permissions);
    chat.app.apply_tui_config(config.tui.clone());
    chat.app.apply_page_config(config.page.clone());
    chat.app.apply_notifications_config(config.notifications);
    chat_loop::apply_saved_appearance(
        chat,
        appearance.theme,
        appearance.profile,
        appearance.contrast,
    );
    chat.app
        .apply_configured_structure_rules(config.presentation.rules.clone());
    let declarative = config.presentation.streaming;
    let effective_override = match streaming_override {
        Ok(streaming_override) => {
            let effective = bcode_config::effective_streaming_presentation(
                &declarative,
                streaming_override.as_ref(),
            );
            let _ = chat
                .app
                .apply_streaming_presentation_policy(effective.policy());
            streaming_override
        }
        Err(error) => {
            let _ = chat
                .app
                .apply_streaming_presentation_policy(declarative.policy());
            chat.app
                .set_status(format!("TUI streaming state unavailable: {error}"));
            None
        }
    };
    if config
        .onboarding
        .credential_discovery_enabled(false, &bcode_config::ProcessConfigEnvironment)
    {
        chat.start_effect(TuiEffect::AnnounceExternalConnections);
    }
    if !chat.app.external_agent_only() {
        chat.start_effect(TuiEffect::ReconcileAuthSecurity {
            config: Box::new(config),
        });
    }
    if session_id.is_none() {
        chat.start_effect(TuiEffect::LoadDraftStatus {
            launch_working_directory: launch_working_directory.to_path_buf(),
            model: !chat.app.external_agent_only(),
        });
    }
    (declarative, effective_override)
}

/// Which ownership of a managed session a window may attach to. Each time the agent is resumed,
/// also by another window, the ownership gets the next generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedGeneration {
    /// Only this one, for a caller that named it.
    Exactly(u64),
    /// This one or whichever took over since, for a user who only wants to open the session.
    AtLeast(u64),
}

impl ManagedGeneration {
    const fn number(self) -> u64 {
        match self {
            Self::Exactly(number) | Self::AtLeast(number) => number,
        }
    }

    /// The same permission from `number` on.
    const fn moved_to(self, number: u64) -> Self {
        match self {
            Self::Exactly(_) => Self::Exactly(number),
            Self::AtLeast(_) => Self::AtLeast(number),
        }
    }

    const fn allows(self, current: u64) -> bool {
        match self {
            Self::Exactly(number) => current == number,
            Self::AtLeast(number) => current >= number,
        }
    }
}

impl super::TerminalShell {
    /// Explicitly reattach bounded canonical state for one retained managed owner.
    ///
    /// Never starts/recreates a native process or replays an accepted mutation. When the
    /// daemon restarted and no longer recognizes the owner generation, the journey recovers a
    /// new generation through the managed recovery operation and reattaches it.
    /// # Errors
    /// Rejects missing/foreign binding, changed instance/generation/configuration and attach errors.
    // Like the other TerminalShell journeys, this future owns the calling terminal thread.
    #[allow(clippy::future_not_send)]
    pub async fn run_managed_reattach(
        &mut self,
        session_id: SessionId,
        instance_id: &str,
        generation: ManagedGeneration,
        plugins: &[bcode_plugin::StaticBundledPlugin],
        options: super::TuiLaunchOptions,
    ) -> Result<(), TuiError> {
        let between = BetweenViews::new(self.typed_ahead());
        let result = Box::pin(self.reattach_journey(
            session_id,
            instance_id,
            generation,
            plugins,
            options,
            &between,
        ))
        .await;
        self.end_journey(&between, result).await
    }

    #[allow(clippy::future_not_send, clippy::too_many_lines)]
    async fn reattach_journey(
        &mut self,
        session_id: SessionId,
        instance_id: &str,
        generation: ManagedGeneration,
        plugins: &[bcode_plugin::StaticBundledPlugin],
        options: super::TuiLaunchOptions,
        between: &BetweenViews,
    ) -> Result<(), TuiError> {
        let config = bcode_config::encode_effective_config(&bcode_config::load_config()?)?;
        let mut retained_instance = None;
        let mut generation = generation;
        let mut budget = ManagedReentryBudget::default();
        let mut notes = ManagedEntryNotes {
            between: between.clone(),
            ..ManagedEntryNotes::default()
        };
        loop {
            super::terminal_shell::require_unchanged_config(&config)?;
            let request = history_flow::initial_transcript_window_request(self.terminal()?.area());
            let attach = prepare_managed_reattachment(
                bcode_client::ManagedSessionClient::default_endpoint(),
                session_id,
                instance_id,
                generation,
                request,
            );
            let prepared = if retained_instance.is_some() {
                // The history is on the screen already, and stays there.
                match Box::pin(self.wait_behind_the_conversation(attach)).await {
                    // Nothing is left to attach to. The session opens as an ordinary one, which
                    // shows its history and asks for a model.
                    Err(error) if notes.resume_unavailable.is_some() => {
                        tracing::warn!(%error, "the conversation opens without its agent");
                        let reason = notes.resume_unavailable.unwrap_or_default();
                        let open =
                            self.open_without_agent(session_id, reason, between, plugins, options);
                        return Box::pin(open).await;
                    }
                    prepared => prepared?,
                }
            } else {
                Box::pin(self.wait_for_view("Opening the conversation…", attach)).await?
            };
            let Some((connection, attached, binding)) = prepared else {
                return Ok(());
            };
            if self.stop_requested() {
                return Ok(());
            }
            require_same_instance(retained_instance.as_ref(), &binding.instance)?;
            retained_instance = Some(binding.instance.clone());
            generation = generation.moved_to(binding.target.generation());
            notes.resumes = budget;
            let exit = Box::pin(run_managed_chat_bound(
                &mut self.terminal()?,
                connection,
                attached,
                plugins,
                options,
                Some(&binding),
                notes.for_entry(),
            ))
            .await?;
            match next_managed_step(exit, generation.number(), &mut budget) {
                ManagedJourneyStep::Continue {
                    generation: next,
                    status: next_status,
                } => {
                    notes.resumed = next != generation.number();
                    generation = generation.moved_to(next);
                    notes.status = Some(next_status);
                }
                ManagedJourneyStep::End(ManagedJourneyEnd::ExecutionPicker(request)) => {
                    self.tell_untold(between.carried.take_untold()).await?;
                    return Box::pin(self.run_execution_selection(*request, plugins, options))
                        .await;
                }
                ManagedJourneyStep::End(ManagedJourneyEnd::Closed) => return Ok(()),
                ManagedJourneyStep::End(ManagedJourneyEnd::Failed(message)) => {
                    if let Some(message) = notes.keep_readable(message) {
                        return self.fail_journey(between, message).await;
                    }
                }
                ManagedJourneyStep::End(ManagedJourneyEnd::Navigate(target)) => {
                    self.tell_untold(between.carried.take_untold()).await?;
                    return Box::pin(self.run_chat(target, plugins, options)).await;
                }
                ManagedJourneyStep::End(ManagedJourneyEnd::Auth(commands)) => {
                    // Root and its input reader have stopped. /auth login was explicit consent;
                    // the only subsequent reentry is bounded observation, never Start or replay.
                    between.typed.clear();
                    #[cfg(unix)]
                    {
                        let interface =
                            commands.terminal_auth_interface().await?.ok_or_else(|| {
                                std::io::Error::other("No native terminal auth service declared")
                            })?;
                        let mut flow = commands.auth_flow().await?;
                        let result = self.run_managed_auth_handoff(&mut flow, interface).await;
                        if result.is_err() {
                            return Err(std::io::Error::other("Native login outcome unavailable; reattach and inspect /auth status without replay").into());
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        drop(commands);
                        return Err(std::io::Error::other(
                            "Native terminal authentication unsupported",
                        )
                        .into());
                    }
                }
            }
        }
    }
}

/// Why a managed root returned control to its journey.
pub enum ManagedChatExit {
    /// Open the shared execution picker after attachment teardown.
    ExecutionPicker(Box<crate::ExecutionPickerRequest>),
    /// The user closed the conversation.
    Closed,
    /// Explicit `/auth login`: the journey hands the terminal to the native login flow.
    AuthRequested(bcode_client::ManagedSessionCommandHandle),
    /// Event continuity was lost; reattach the same owner (observation only).
    Reattach,
    /// The agent was resumed behind the conversation: the session with its new ownership, or the
    /// reason that the user reads.
    Resumed(Result<crate::StartedAgent, String>),
    /// Open another session, or a new draft for `None`, outside the managed root.
    Navigate(Option<SessionId>),
}

/// Next action of a managed journey after its root stopped.
pub enum ManagedJourneyStep {
    /// Reattach at `generation`, showing `status` in the new root.
    Continue { generation: u64, status: String },
    /// Leave the managed journey.
    End(ManagedJourneyEnd),
}

/// How a managed journey ends.
pub enum ManagedJourneyEnd {
    /// Open the shared execution picker after attachment teardown.
    ExecutionPicker(Box<crate::ExecutionPickerRequest>),
    /// The user closed the conversation.
    Closed,
    /// Explicit native login handoff requested.
    Auth(bcode_client::ManagedSessionCommandHandle),
    /// Open another session, or a new draft for `None`.
    Navigate(Option<SessionId>),
    /// Automatic continuation failed; show this actionable message, and keep what was carried.
    Failed(String),
}

const MANAGED_REENTRY_WINDOW: Duration = Duration::from_secs(60);
const MANAGED_REENTRY_LIMIT: u8 = 3;

/// Bounds automatic reattachment/recovery so a persistently failing daemon cannot loop.
#[derive(Debug, Clone, Copy)]
pub struct ManagedReentryBudget {
    window_started: std::time::Instant,
    attempts: u8,
}

impl Default for ManagedReentryBudget {
    fn default() -> Self {
        Self {
            window_started: std::time::Instant::now(),
            attempts: 0,
        }
    }
}

impl ManagedReentryBudget {
    /// Whether another automatic continuation may start at `now`.
    pub fn allow(&mut self, now: std::time::Instant) -> bool {
        if now.duration_since(self.window_started) >= MANAGED_REENTRY_WINDOW {
            self.window_started = now;
            self.attempts = 0;
        }
        if self.attempts >= MANAGED_REENTRY_LIMIT {
            return false;
        }
        self.attempts += 1;
        true
    }
}

/// Whether the daemon refused `error` because somebody else changed the session first.
#[must_use]
pub fn is_managed_conflict(error: &bcode_client::ClientError) -> bool {
    matches!(error, bcode_client::ClientError::Server { code, .. } if code == "managed_session_conflict")
}

/// Whether the daemon refused `error` because another window was having the agent started.
#[must_use]
pub fn says_another_window_resumes(error: &bcode_client::ClientError) -> bool {
    matches!(error, bcode_client::ClientError::Server { code, .. }
        if code == bcode_plugin_sdk::managed_session::SESSION_STARTING)
}

/// Why the agent of a conversation could not be started again, and what the user can do. The
/// conversation stays readable either way.
pub fn resume_failure(error: Option<&bcode_client::ClientError>) -> String {
    let Some(error) = error else {
        return "The agent could not be started again.".to_owned();
    };
    let code = match error {
        bcode_client::ClientError::Server { code, .. } => code.as_str(),
        _ => "",
    };
    let reason = match code {
        "managed_session_conflict" => {
            "another Bcode, such as an older version that still runs, has this conversation open. \
             It goes on here once that one has ended"
                .to_owned()
        }
        "managed_session_signed_out" => {
            "it is not signed in. Sign in with its own program first".to_owned()
        }
        "managed_session_no_sign_in" => {
            "none of its sign-ins may be used now. `bcode harness sign-ins` shows them".to_owned()
        }
        "managed_session_unsupported" => {
            "it cannot go on with a conversation that it ended".to_owned()
        }
        "managed_session_deadline" => "it did not answer in time".to_owned(),
        _ => error.to_string(),
    };
    format!("The agent could not be started again: {reason}.")
}

/// What a managed conversation shows as it is (re)entered.
#[derive(Debug, Default)]
pub struct ManagedEntryNotes {
    /// A status line for this entry, shown once.
    pub status: Option<String>,
    /// Why resuming the native agent failed: the conversation opens read-only with this
    /// reason, and is not resumed again in this journey.
    pub resume_unavailable: Option<String>,
    /// How often the agent may still be resumed.
    pub resumes: ManagedReentryBudget,
    /// The agent was resumed for this entry.
    pub resumed: bool,
    /// Another model for the agent, asked for by the first entry in which it runs.
    pub change: Option<ModelChange>,
    /// What the entry before left behind, and what was typed since.
    pub between: BetweenViews,
}

/// Another model that the agent of a conversation gets as soon as it runs there again.
#[derive(Debug, Clone)]
pub struct ModelChange {
    session_id: SessionId,
    model_id: String,
    requested: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl ModelChange {
    /// Give the agent of `session_id` the model `model_id`.
    #[must_use]
    pub fn new(session_id: SessionId, model_id: String) -> Self {
        Self {
            session_id,
            model_id,
            requested: std::sync::Arc::default(),
        }
    }

    /// The change that the agent of `chat` accepted and never answered with. Agents keep the model of
    /// their last answer, so that one that was resumed since needs to be told again.
    pub fn unanswered(chat: &session_flow::ActiveChat) -> Option<Self> {
        let session_id = chat.app.managed_execution_session()?;
        let model = chat
            .app
            .session_view_snapshot()
            .runtime
            .managed_model
            .as_ref()?;
        (model.source == bcode_session_view_models::external::ManagedModelSource::Switched)
            .then(|| Self::new(session_id, model.model_id.clone()))
    }

    /// The agent could not be resumed for it. By the next time somebody may have chosen otherwise.
    fn withdraw(&self) {
        self.requested
            .store(true, std::sync::atomic::Ordering::Release);
    }

    fn is_requested(&self) -> bool {
        self.requested.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Ask for the model in the attached conversation, once. An agent that was released is resumed
    /// first, which is another entry; one that cannot be resumed keeps its model.
    pub fn request(
        &self,
        chat: &mut session_flow::ActiveChat,
        loop_state: &mut chat_loop::ChatLoopState,
    ) {
        let ended = chat.app.session_view_snapshot().native_connection_ended;
        if ended.is_some() && ended == loop_state.managed_generation()
            || chat.app.managed_resume_unavailable()
            || self
                .requested
                .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return;
        }
        super::managed_flow::start_configure(
            chat,
            loop_state,
            bcode_harness_models::HarnessSessionSetting::Model {
                model_id: self.model_id.clone(),
            },
        );
    }
}

impl ManagedEntryNotes {
    /// The notes for the next entry: the status is shown once, the read-only reason stays.
    pub fn for_entry(&mut self) -> Self {
        Self {
            status: self.status.take(),
            resume_unavailable: self.resume_unavailable.clone(),
            resumes: self.resumes,
            resumed: std::mem::take(&mut self.resumed),
            change: self.change.clone().filter(|change| !change.is_requested()),
            between: self.between.clone(),
        }
    }

    /// After a failed journey, keep the conversation readable: reopen it read-only with
    /// `message` as the reason. Returns the message back when it already was read-only, and the
    /// journey ends instead.
    pub fn keep_readable(&mut self, message: String) -> Option<String> {
        if let Some(change) = &self.change {
            change.withdraw();
        }
        if self.resume_unavailable.is_some() {
            return Some(message);
        }
        self.resume_unavailable = Some(message);
        None
    }
}

/// What comes before text that is told because it is lost otherwise.
pub const NOT_STORED: &str = "This text is not stored. Copy it if you still need it.";

/// What the user can do when a conversation does not go on by itself.
const REOPEN_HINT: &str = "Open it again from /sessions, or press alt+c there to go on in a copy \
     without this agent. Nothing was sent twice.";

/// Decide what follows a managed root exit. Submissions are never replayed.
pub fn next_managed_step(
    exit: ManagedChatExit,
    generation: u64,
    budget: &mut ManagedReentryBudget,
) -> ManagedJourneyStep {
    match exit {
        ManagedChatExit::ExecutionPicker(request) => {
            ManagedJourneyStep::End(ManagedJourneyEnd::ExecutionPicker(request))
        }
        ManagedChatExit::Closed => ManagedJourneyStep::End(ManagedJourneyEnd::Closed),
        ManagedChatExit::AuthRequested(commands) => {
            ManagedJourneyStep::End(ManagedJourneyEnd::Auth(commands))
        }
        ManagedChatExit::Navigate(destination) => {
            ManagedJourneyStep::End(ManagedJourneyEnd::Navigate(destination))
        }
        ManagedChatExit::Reattach => {
            if budget.allow(std::time::Instant::now()) {
                ManagedJourneyStep::Continue {
                    generation,
                    status: "Connected again".to_owned(),
                }
            } else {
                ManagedJourneyStep::End(ManagedJourneyEnd::Failed(format!(
                    "The connection to this conversation was lost again and again. {REOPEN_HINT}"
                )))
            }
        }
        ManagedChatExit::Resumed(outcome) => {
            // The conversation asked its copy of the budget before it had the agent resumed.
            let _ = budget.allow(std::time::Instant::now());
            match outcome {
                Ok(started) => ManagedJourneyStep::Continue {
                    generation: (started.target).map_or(generation, |target| target.generation()),
                    status: "The agent goes on with this conversation".to_owned(),
                },
                Err(reason) => ManagedJourneyStep::End(ManagedJourneyEnd::Failed(format!(
                    "{reason} {REOPEN_HINT}"
                ))),
            }
        }
    }
}

/// Run a managed journey inside an existing root terminal: reattach, recover after daemon
/// restart, and return how it ended. Native login handoff is not available here; the
/// conversation is reattached with guidance instead.
#[allow(clippy::future_not_send)]
async fn run_managed_reopen<W: Write + Send>(
    terminal: &mut Terminal<&mut W>,
    request: chat_loop::ManagedOpenRequest,
    plugins: &[bcode_plugin::StaticBundledPlugin],
    options: super::TuiLaunchOptions,
    change: Option<&ModelChange>,
    between: &BetweenViews,
) -> Result<ManagedJourneyEnd, TuiError> {
    if let Some(draft) = request.draft {
        between
            .carried
            .put(LeftBehind::written(Vec::new(), Some(draft)));
    }
    let mut generation = ManagedGeneration::AtLeast(request.generation);
    let mut budget = ManagedReentryBudget::default();
    let mut notes = ManagedEntryNotes {
        change: change
            .filter(|change| change.session_id == request.session_id)
            .cloned(),
        between: between.clone(),
        ..ManagedEntryNotes::default()
    };
    loop {
        let window = history_flow::initial_transcript_window_request(terminal.area());
        let attach = prepare_managed_reattachment(
            bcode_client::ManagedSessionClient::default_endpoint(),
            request.session_id,
            &request.instance_id,
            generation,
            window,
        );
        let attached = crate::terminal_shell::wait_behind_the_conversation(
            terminal,
            &between.typed,
            Box::pin(attach),
        );
        let (connection, attached, binding) = match Box::pin(attached).await {
            Ok(Some(prepared)) => prepared,
            Ok(None) => return Ok(ManagedJourneyEnd::Closed),
            // Why the agent did not come back says more than that nothing is left to attach to.
            Err(_) if notes.resume_unavailable.is_some() => {
                let reason = notes.resume_unavailable.take().unwrap_or_default();
                return Ok(ManagedJourneyEnd::Failed(reason));
            }
            Err(error) => {
                if let Some(change) = &notes.change {
                    change.withdraw();
                }
                return Ok(ManagedJourneyEnd::Failed(format!(
                    "This conversation could not be opened: {error}. {REOPEN_HINT}"
                )));
            }
        };
        generation = generation.moved_to(binding.target.generation());
        notes.resumes = budget;
        let exit = Box::pin(run_managed_chat_bound(
            terminal,
            connection,
            attached,
            plugins,
            options,
            Some(&binding),
            notes.for_entry(),
        ))
        .await;
        let exit = match exit {
            Ok(exit) => exit,
            // It failed before the conversation opened, so the terminal is as it was.
            Err(error) if between.carried.is_held() => {
                return Ok(ManagedJourneyEnd::Failed(format!(
                    "This conversation could not be opened: {error}. {REOPEN_HINT}"
                )));
            }
            Err(error) => return Err(error),
        };
        match next_managed_step(exit, generation.number(), &mut budget) {
            ManagedJourneyStep::Continue {
                generation: next,
                status: next_status,
            } => {
                notes.resumed = next != generation.number();
                generation = generation.moved_to(next);
                notes.status = Some(next_status);
            }
            ManagedJourneyStep::End(ManagedJourneyEnd::Auth(commands)) => {
                commands.detach_commands().await;
                notes.status = Some(format!(
                    "Signing in needs the whole terminal: close Bcode, run bcode tui {}, and type /auth login there",
                    request.session_id
                ));
            }
            ManagedJourneyStep::End(ManagedJourneyEnd::Failed(message)) => {
                if let Some(message) = notes.keep_readable(message) {
                    return Ok(ManagedJourneyEnd::Failed(message));
                }
            }
            ManagedJourneyStep::End(ManagedJourneyEnd::Navigate(target)) => {
                return Ok(between.carried.take_untold().map_or(
                    ManagedJourneyEnd::Navigate(target),
                    |text| {
                        // It was meant for the target, which does not open now.
                        between.typed.do_not_send();
                        ManagedJourneyEnd::Failed(format!("{NOT_STORED}\n\n{text}"))
                    },
                ));
            }
            // The shell tells what is stored nowhere.
            ManagedJourneyStep::End(end) => return Ok(end),
        }
    }
}

async fn prepare_managed_reattachment(
    client: bcode_client::ManagedSessionClient,
    session_id: SessionId,
    instance_id: &str,
    generation: ManagedGeneration,
    request: bcode_session_models::ProjectionWindowRequest,
) -> Result<
    (
        bcode_client::ManagedSessionConnection,
        bcode_client::AttachedSessionHistory,
        bcode_plugin_sdk::managed_session::ManagedSessionTargetSnapshot,
    ),
    TuiError,
> {
    let (connection, attached) = client
        .attach_session_projection_window(session_id, request)
        .await?;
    let binding = connection.binding().await?;
    validate_reattach_binding(
        session_id,
        instance_id,
        generation,
        attached.session.id,
        &binding,
    )?;
    Ok((connection, attached, binding))
}

fn require_same_instance<T: PartialEq>(retained: Option<&T>, now: &T) -> Result<(), TuiError> {
    if retained.is_none_or(|retained| retained == now) {
        return Ok(());
    }
    Err(
        std::io::Error::other("Managed instance changed during auth recovery; reattach explicitly")
            .into(),
    )
}

fn validate_reattach_binding(
    session_id: SessionId,
    instance_id: &str,
    generation: ManagedGeneration,
    attached_session: SessionId,
    binding: &bcode_plugin_sdk::managed_session::ManagedSessionTargetSnapshot,
) -> Result<(), TuiError> {
    if binding.validate().is_err()
        || binding.session_id != session_id.into()
        || attached_session != session_id
        || binding.instance.instance_id != instance_id
        || generation.number() == 0
        || !generation.allows(binding.target.generation())
    {
        return Err(std::io::Error::other(
            "Managed reattachment owner/instance/generation mismatch; no fallback selected",
        )
        .into());
    }
    Ok(())
}

/// Run an explicit managed conversation using the same root, reducer and transcript.
/// No ordinary model client, model catalog, model status or provider credentials are
/// constructed for execution; allow-listed host operations use host-only access lazily.
/// # Errors
/// Returns managed binding, canonical attach, configuration or terminal errors.
#[allow(clippy::future_not_send)]
pub async fn run_managed_chat<W: Write + Send>(
    terminal: &mut Terminal<&mut W>,
    connection: bcode_client::ManagedSessionConnection,
    attached: bcode_client::AttachedSessionHistory,
    static_plugins: &[bcode_plugin::StaticBundledPlugin],
    launch_options: super::TuiLaunchOptions,
    notes: ManagedEntryNotes,
) -> Result<ManagedChatExit, TuiError> {
    Box::pin(run_managed_chat_bound(
        terminal,
        connection,
        attached,
        static_plugins,
        launch_options,
        None,
        notes,
    ))
    .await
}

#[allow(clippy::too_many_lines)]
async fn run_managed_chat_bound<W: Write + Send>(
    terminal: &mut Terminal<&mut W>,
    mut connection: bcode_client::ManagedSessionConnection,
    mut attached: bcode_client::AttachedSessionHistory,
    static_plugins: &[bcode_plugin::StaticBundledPlugin],
    launch_options: super::TuiLaunchOptions,
    expected_binding: Option<&bcode_plugin_sdk::managed_session::ManagedSessionTargetSnapshot>,
    notes: ManagedEntryNotes,
) -> Result<ManagedChatExit, TuiError> {
    let ManagedEntryNotes {
        status,
        resume_unavailable,
        resumes,
        resumed,
        change,
        between,
    } = notes;
    let session_id = connection.session_id();
    if attached.session.id != session_id {
        return Err(TuiError::Client(bcode_client::ClientError::Protocol(
            "Managed attachment owner mismatch".into(),
        )));
    }
    let commands = connection.command_handle();
    let binding = commands.binding().await?;
    if let Some(expected) = expected_binding {
        validate_reattach_binding(
            session_id,
            &expected.instance.instance_id,
            ManagedGeneration::Exactly(expected.target.generation()),
            attached.session.id,
            &binding,
        )?;
        if binding.instance != expected.instance {
            return Err(std::io::Error::other(
                "Managed instance configuration changed before reentry",
            )
            .into());
        }
    }
    let generation = binding.target.generation();
    let PreparedPresentation {
        config,
        streaming_override,
        presentation,
        structure_rules,
        appearance,
    } = prepare_presentation(static_plugins).await?;
    let held = if between.carried.needs_the_record(generation) {
        let window = history_flow::initial_transcript_window_request(terminal.area());
        read_the_record(&mut connection, &mut attached, window).await
    } else {
        None
    };
    // Nothing fails from here until the view has it.
    let mut left = between.carried.take();
    if let Some(held) = held {
        left.settle_by_the_record(&held, &attached);
    }
    let (event_sender, event_receiver) = history_flow::session_stream_channel();
    let agents = session_flow::AgentCatalog::default();
    let cwd = attached.session.working_directory.clone();
    let mut settings = chat_loop::TuiRuntimeSettings::bootstrap(cwd.clone(), static_plugins)
        .with_launch_options(launch_options);
    let status = if status.is_none() && left.in_doubt.is_none() {
        sign_in_status(&commands).await
    } else {
        status
    };
    let run = {
        let mut chat = session_flow::ActiveChat {
            app: {
                let mut app = BmuxApp::new_with_history(Some(session_id), &[], &[]);
                app.set_managed_execution(session_id);
                app.set_managed_label(
                    bcode_session_view::external_projection::harness_display_label(
                        &binding.instance.plugin_id,
                    ),
                );
                app.set_managed_instance(
                    binding.instance.instance_id.clone(),
                    binding.instance.plugin_id.clone(),
                );
                if let Ok(rules) = structure_rules {
                    app.apply_user_structure_rules(rules);
                }
                if let Ok(presentation) = presentation {
                    app.set_plugin_presentation(presentation);
                }
                app
            },
            agents,
            attachment: session_flow::ChatSessionAttachment::Opening {
                session_id,
                anchor_sequence: None,
            },
            event_sender: event_sender.clone(),
            event_receiver,
            event_task: None,
            opening_session_progress: None,
            pending_effects: TuiEffectQueue::default(),
        };
        let (declarative, streaming) = apply_initial_config(
            config,
            streaming_override,
            appearance,
            Some(session_id),
            &cwd,
            &mut settings,
            &mut chat,
        );
        let mut loop_state = chat_loop::ChatLoopState::new_managed(commands.clone(), generation);
        loop_state.declarative_streaming_policy = declarative;
        loop_state.streaming_presentation_override = streaming;
        loop_state.typed_ahead = between.typed;
        loop_state.resumes = resumes;
        run_managed_root_runtime(
            terminal,
            managed_root_model(
                chat,
                settings,
                loop_state,
                ManagedView {
                    attached,
                    event_task: tokio::spawn(history_flow::forward_managed_session_events(
                        connection,
                        event_sender,
                    )),
                    left,
                    status,
                    read_only: resume_unavailable,
                    change,
                    resumed,
                },
            ),
            between.carried,
        )
    };
    let outcome = finish_managed_attachment(run.await, commands.detach_commands()).await?;
    Ok(match outcome {
        ManagedRootOutcome::ExecutionPicker(request) => ManagedChatExit::ExecutionPicker(request),
        ManagedRootOutcome::Closed => ManagedChatExit::Closed,
        ManagedRootOutcome::Auth => ManagedChatExit::AuthRequested(commands),
        ManagedRootOutcome::Resumed(outcome) => ManagedChatExit::Resumed(*outcome),
        // A root resumes its agent itself; without a command channel it only attaches again.
        ManagedRootOutcome::Exit(ManagedExitRequest::Reattach | ManagedExitRequest::Recover) => {
            ManagedChatExit::Reattach
        }
        ManagedRootOutcome::Exit(ManagedExitRequest::Navigate(target)) => {
            ManagedChatExit::Navigate(target)
        }
    })
}

/// Read what the daemon's queue holds and then, into `attached`, the conversation again: its record
/// is complete for every message that is not in the queue. `None` if the daemon does not tell in time.
async fn read_the_record(
    connection: &mut bcode_client::ManagedSessionConnection,
    attached: &mut bcode_client::AttachedSessionHistory,
    window: bcode_session_models::ProjectionWindowRequest,
) -> Option<Vec<String>> {
    let read = async {
        let queue = connection.command_handle().queued_input().await?;
        *attached = connection.refresh_projection(window).await?;
        Ok::<_, bcode_client::ClientError>(queue)
    };
    match tokio::time::timeout(Duration::from_secs(5), read).await {
        Ok(Ok(queue)) => Some(
            queue
                .queued
                .into_iter()
                .map(|input| input.submission_id)
                .collect(),
        ),
        Ok(Err(error)) => {
            tracing::debug!(target: "bcode_tui", %error, "could not read what became of a message");
            None
        }
        Err(_) => None,
    }
}

/// Whether the agent is signed in, as a status line. Sending checks it itself, so this only is asked
/// when there is nothing else to say.
async fn sign_in_status(commands: &bcode_client::ManagedSessionCommandHandle) -> Option<String> {
    use bcode_provider_auth_models::managed::AuthReadiness::{Ready, Verified};
    let state = match commands.auth_flow().await {
        Ok(mut auth) => match auth.readiness().await {
            Ok(status) if matches!(status.readiness, Ready | Verified) => "Ready",
            Ok(_) => "The agent is not signed in. Type /auth login to sign in",
            Err(_) => "Ready; whether the agent is signed in is not known",
        },
        Err(_) => "Ready; whether the agent is signed in is not known",
    };
    Some(state.to_owned())
}

/// How a managed root runtime stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ManagedRootOutcome {
    ExecutionPicker(Box<crate::ExecutionPickerRequest>),
    Closed,
    Auth,
    Resumed(Box<Result<crate::StartedAgent, String>>),
    Exit(ManagedExitRequest),
}

impl ManagedRootOutcome {
    /// Outcomes that need the command handle after the root stopped.
    const fn retains_commands(&self) -> bool {
        matches!(self, Self::Auth)
    }
}

// Ordinary exit/error must await command-channel revocation, even if event-task abort
// has not yet been polled. Explicit auth handoff retains commands until its operation finishes
// and detaches afterwards.
async fn finish_managed_attachment(
    result: Result<ManagedRootOutcome, TuiError>,
    detach: impl std::future::Future<Output = ()>,
) -> Result<ManagedRootOutcome, TuiError> {
    if !matches!(&result, Ok(outcome) if outcome.retains_commands()) {
        detach.await;
    }
    result
}

/// What a view of a managed conversation begins with.
pub struct ManagedView {
    /// The daemon's answer to the attach, and the task that forwards the events since.
    pub attached: bcode_client::AttachedSessionHistory,
    pub event_task: tokio::task::JoinHandle<()>,
    /// What the view before left behind.
    pub left: LeftBehind,
    pub status: Option<String>,
    /// Why the agent does not run here.
    pub read_only: Option<String>,
    pub change: Option<ModelChange>,
    pub resumed: bool,
}

/// The root of a managed conversation, which `chat` opens. Every view of one begins here.
pub fn managed_root_model(
    mut chat: session_flow::ActiveChat,
    mut settings: chat_loop::TuiRuntimeSettings,
    mut loop_state: chat_loop::ChatLoopState,
    view: ManagedView,
) -> root_program::BcodeRuntimeModel {
    let ManagedView {
        mut attached,
        event_task,
        mut left,
        status,
        read_only,
        change,
        resumed,
    } = view;
    let session_id = attached.session.id;
    let running = loop_state
        .managed_generation()
        .filter(|_| read_only.is_none());
    let doubtful = left.take_doubtful(&attached.history, running);
    // Only what differs from the daemon's draft is stored again.
    let unsaved = left.draft.is_some() || !left.waiting.is_empty();
    if let Some(draft) = left.draft {
        attached.draft = Some(draft);
    }
    session_flow::complete_switch_session(&mut chat, session_id, Ok((attached, event_task)));
    chat.app.set_managed_execution(session_id);
    settings.announce_configuration_notices(&mut chat);
    // Input held for this conversation (also across restarts) shows as queued rows.
    chat.app.mark_queue_unread();
    chat.start_effect(TuiEffect::LoadManagedQueue);
    // Agent selection maps a read-only agent to the native plan mode, which needs the
    // catalog: without it `/plan` would change only Bcode's agent.
    chat.start_effect(TuiEffect::LoadAgentCatalog);
    if let Some(doubtful) = doubtful {
        chat.app.await_doubtful(doubtful);
        chat.app
            .set_status("Reconnected. Checking whether your last message arrived…".to_owned());
    } else if let Some(status) = status {
        chat.app.set_status(status);
    }
    let mut model = {
        for message in left.waiting {
            chat.app.hold_again(message);
        }
        if let Some(reason) = read_only {
            chat.app.mark_managed_resume_unavailable(reason);
            loop_state.typed_ahead.do_not_send();
        } else {
            for answer in left.answers {
                super::managed_flow::resume_answer(&mut chat, &mut loop_state, answer);
            }
            if left.asked {
                loop_state.typed_ahead.do_not_send();
            }
            // An open question comes before what was typed ahead.
            let _changed = super::managed_flow::reconcile_interactions(&mut chat, &mut loop_state);
        }
        let change = change.or_else(|| resumed.then(|| ModelChange::unanswered(&chat)).flatten());
        if let Some(change) = change {
            change.request(&mut chat, &mut loop_state);
        }
        root_program::BcodeRuntimeModel::new(chat, settings, loop_state)
    };
    if unsaved {
        model.draft_autosave.begin_unsaved();
    }
    model
}

/// What the view of `model`, which has ended, did not bring to an end, and the draft to store.
pub fn leave_behind(model: &mut root_program::BcodeRuntimeModel) -> (LeftBehind, Option<String>) {
    let changed = model.draft_autosave.is_changed(&model.chat);
    let unsaved = changed.then(|| model.chat.app.unsent_text().into_owned());
    let waiting = model.chat.app.take_unsent();
    // Together with messages that wait, the daemon's draft holds those too.
    let draft =
        (changed || !waiting.is_empty()).then(|| model.chat.app.composer().text().to_owned());
    let resumed = model.loop_state.handed_over.is_some() || model.loop_state.resume_ended.is_some();
    let left = LeftBehind {
        // The daemon has it and goes on with it, unless this view lost the daemon or the agent that
        // had it. Where the same conversation follows, that looks for it.
        in_doubt: (resumed
            || model.chat.app.managed_auth_requested()
            || matches!(
                model.chat.app.managed_exit_request(),
                Some(ManagedExitRequest::Reattach | ManagedExitRequest::Recover)
            ))
        .then(|| model.chat.app.take_in_doubt())
        .flatten(),
        waiting,
        draft,
        stored: !changed,
        answers: model.loop_state.managed_interactions.take_unsettled(),
        asked: model.loop_state.managed_interactions.presented().is_some(),
    };
    (left, unsaved)
}

#[cfg(test)]
pub fn managed_root_closes(model: &mut root_program::BcodeRuntimeModel) -> bool {
    managed_root_outcome(model) == ManagedRootOutcome::Closed
}

/// How the view of `model`, which has ended, goes on. Whoever closes Bcode does not want another
/// view, whatever else was asked for.
fn managed_root_outcome(model: &mut root_program::BcodeRuntimeModel) -> ManagedRootOutcome {
    if model.chat.app.should_exit() {
        ManagedRootOutcome::Closed
    } else if let Some(request) = model.loop_state.execution_picker.take() {
        ManagedRootOutcome::ExecutionPicker(Box::new(request))
    } else if model.chat.app.managed_auth_requested() {
        ManagedRootOutcome::Auth
    } else if let Some(started) = model.loop_state.handed_over.take() {
        ManagedRootOutcome::Resumed(Box::new(Ok(started)))
    } else if let Some(reason) = model.loop_state.resume_ended.take() {
        ManagedRootOutcome::Resumed(Box::new(Err(reason)))
    } else {
        model
            .chat
            .app
            .managed_exit_request()
            .map_or(ManagedRootOutcome::Closed, ManagedRootOutcome::Exit)
    }
}

// Keep root construction and the returned model in a separate poll frame from
// presentation/configuration/attachment setup. This is still the same root UI.
fn run_managed_root_runtime<'a, 'b, W: Write + Send + 'b>(
    terminal: &'a mut Terminal<&'b mut W>,
    model: root_program::BcodeRuntimeModel,
    carried: Carried,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<ManagedRootOutcome, TuiError>> + Send + 'a>,
>
where
    'b: 'a,
{
    let run = {
        let input_gate = model.loop_state.input_gate.clone();
        let (runtime, handle) = root_program::runtime(terminal, model);
        Box::pin(root_program::run(runtime, handle, input_gate))
    };
    Box::pin(async move {
        // run owns the model and drains input/accepted operations before reentry.
        let mut model = run.await?;
        let (mut left, unsaved) = leave_behind(&mut model);
        if let Some(text) = unsaved
            && let Some(commands) = model.loop_state.managed_commands()
        {
            let save = commands.set_composer_draft(text);
            let saved = tokio::time::timeout(Duration::from_secs(2), save).await;
            left.stored = matches!(saved, Ok(Ok(())));
        }
        carried.put(left);
        let outcome = managed_root_outcome(&mut model);
        drop(model);
        Ok(outcome)
    })
}

/// The managed reattachment for `session_id`, when it is bound to a managed harness.
/// Binding lookup failures keep the ordinary path, which reports them.
async fn managed_open_request(
    client: BcodeClient,
    session_id: Option<SessionId>,
    draft: String,
) -> Option<chat_loop::ManagedOpenRequest> {
    let session_id = session_id?;
    let binding = client.managed_session_binding(session_id).await.ok()??;
    if binding.validate().is_err() || binding.session_id != session_id.into() {
        return None;
    }
    Some(chat_loop::ManagedOpenRequest {
        session_id,
        instance_id: binding.instance.instance_id.clone(),
        generation: binding.target.generation(),
        draft: (!draft.is_empty()).then_some(draft),
    })
}

#[allow(clippy::future_not_send)]
async fn run_root<W: Write + Send>(
    terminal: &mut Terminal<&mut W>,
    initialized: InitializedTui,
    publisher: Option<super::resurrection::Publisher>,
    start: Option<crate::AgentStart>,
    change: Option<ModelChange>,
    between: BetweenViews,
) -> Result<ChatEnd, TuiError> {
    let mut start = start;
    let static_plugins = initialized.settings.static_plugins().to_vec();
    let launch_options = initialized.settings.launch_options();
    let mut initialized = initialized;
    let mut publisher = publisher;
    loop {
        let navigation = if let Some(request) = managed_open_request(
            initialized.client.clone(),
            initialized.chat.app.session_id(),
            initialized.chat.app.composer().text().to_owned(),
        )
        .await
        {
            // A managed conversation opens straight in the sealed managed route instead of
            // first mounting an ordinary root that only discovers the binding and exits.
            drop(initialized);
            RootNavigation::Managed(Some(request))
        } else {
            let client = initialized.client.clone();
            let launch_working_directory = (initialized.settings)
                .launch_working_directory()
                .to_path_buf();
            let (navigation, unsent) = run_root_runtime(
                terminal,
                build_root_model(
                    initialized,
                    publisher.take(),
                    start.take(),
                    between.typed.clone(),
                ),
                between.carried.clone(),
            )
            .await?;
            if let Some(unsent) = unsent {
                StoredDraft::of(client, unsent.session_id, launch_working_directory)
                    .keep(&navigation, unsent)
                    .await;
            }
            navigation
        };
        let request = match navigation {
            RootNavigation::ExecutionPicker(request) => {
                return Ok(ChatEnd::ExecutionPicker(*request));
            }
            RootNavigation::Started(opened) => return Ok(ChatEnd::Started(opened)),
            RootNavigation::Managed(Some(request)) => request,
            RootNavigation::Managed(None) => return Ok(ChatEnd::Closed),
        };
        let session_id = request.session_id;
        // The ordinary root found a managed binding: continue in the sealed managed route.
        let end = Box::pin(run_managed_reopen(
            terminal,
            request,
            &static_plugins,
            launch_options,
            change.as_ref(),
            &between,
        ))
        .await?;
        let next_session = match end {
            ManagedJourneyEnd::Closed | ManagedJourneyEnd::Auth(_) => {
                return Ok(ChatEnd::Closed);
            }
            ManagedJourneyEnd::ExecutionPicker(request) => {
                return Ok(ChatEnd::ExecutionPicker(*request));
            }
            ManagedJourneyEnd::Navigate(target) => target,
            ManagedJourneyEnd::Failed(message) => {
                let is_free = async {
                    let client = BcodeClient::default_endpoint();
                    let binding = client.settled_managed_session_binding(session_id).await;
                    matches!(binding, Ok(None))
                };
                let mut input = crate::wait_input::TerminalWaitInput::start();
                let next = after_failure(terminal, &mut input, &between, message, is_free);
                let Some(next) = Box::pin(next).await? else {
                    return Ok(ChatEnd::Closed);
                };
                drop(input);
                initialized = initialize_tui(
                    terminal.area(),
                    next.is_free.then_some(session_id),
                    &static_plugins,
                    launch_options,
                );
                next.begin(&mut initialized.chat.app);
                continue;
            }
        };
        initialized = initialize_tui(
            terminal.area(),
            next_session,
            &static_plugins,
            launch_options,
        );
    }
}

/// What follows a conversation whose agent does not run.
#[derive(Debug)]
pub struct AfterFailure {
    /// No agent has the session, so it opens as an ordinary one, with its history. Otherwise the view
    /// that follows has no session.
    pub is_free: bool,
    /// What is told there.
    pub message: String,
    /// What its composer begins with.
    pub text: Option<String>,
}

impl AfterFailure {
    fn begin(self, app: &mut BmuxApp) {
        app.set_status(self.message.clone());
        app.push_ephemeral_system_plain(self.message);
        if let Some(text) = self.text {
            app.replace_composer_with(&text);
        }
    }
}

/// Find out what follows a conversation that ended because of `message`, and what becomes of the text
/// in `between`. `input` is read until `is_free` is known, which may take as long as the daemon needs
/// to start. `None` when the user closed Bcode meanwhile; `between` then still holds the text.
pub async fn after_failure<W: Write>(
    terminal: &mut Terminal<&mut W>,
    input: &mut impl crate::wait_input::WaitInput,
    between: &BetweenViews,
    message: String,
    is_free: impl Future<Output = bool>,
) -> Result<Option<AfterFailure>, TuiError> {
    let is_free = async { Ok(is_free.await) };
    let found = crate::terminal_shell::wait_reading(terminal, input, &between.typed, is_free);
    let Some(is_free) = found.await? else {
        return Ok(None);
    };
    if !is_free {
        // The composer that follows is that of the launch directory, with a draft of its own.
        return Ok(Some(AfterFailure {
            is_free,
            message: between.told_in(message),
            text: None,
        }));
    }
    // It was meant for an agent that does not run.
    between.typed.do_not_send();
    let (text, doubtful) = text_and_doubt(between.carried.take());
    Ok(Some(AfterFailure {
        is_free,
        message: match doubtful {
            Some(doubtful) => format!("{message}\n\n{doubtful}"),
            None => message,
        },
        text,
    }))
}

/// What a view that sends nothing by itself makes of `left`: the text for its composer, and in words
/// what became of a message on its way.
pub fn text_and_doubt(left: LeftBehind) -> (Option<String>, Option<String>) {
    let mut texts: Vec<String> = (left.waiting.iter())
        .map(|message| message.text().to_owned())
        .collect();
    texts.extend(left.draft.filter(|draft| !draft.trim().is_empty()));
    let doubtful = Carried::of(LeftBehind {
        in_doubt: left.in_doubt,
        ..LeftBehind::default()
    });
    (
        (!texts.is_empty()).then(|| texts.join("\n\n")),
        doubtful.take_untold(),
    )
}

/// The stored draft of the conversation in which something was written for an agent that starts: that
/// of its session, or that of the launch directory before there is one.
struct StoredDraft {
    client: BcodeClient,
    scope: bcode_session_models::ComposerDraftScope,
}

impl StoredDraft {
    fn of(
        client: BcodeClient,
        session_id: Option<SessionId>,
        launch_working_directory: std::path::PathBuf,
    ) -> Self {
        use bcode_session_models::ComposerDraftScope;
        Self {
            client,
            scope: session_id.map_or(
                ComposerDraftScope::DraftSession {
                    launch_working_directory,
                },
                |session_id| ComposerDraftScope::Session { session_id },
            ),
        }
    }

    /// Settle what was written while an agent started: it goes on with the conversation, or it
    /// stays for the next time if the conversation was closed.
    async fn keep(self, navigation: &RootNavigation, unsent: Unsent) {
        let is_closed = matches!(navigation, RootNavigation::Managed(None));
        if !is_closed
            && matches!(
                self.scope,
                bcode_session_models::ComposerDraftScope::Session { .. }
            )
        {
            // The view that follows has the text and stores it as the same draft.
            return;
        }
        match unsent.end(is_closed) {
            DraftEnd::Replace(text) if text.is_empty() => {
                tokio::spawn(self.save(text));
            }
            DraftEnd::Replace(text) => self.save_now(text).await,
            DraftEnd::Add(text) => self.add_now(text).await,
            DraftEnd::Leave => {}
        }
    }

    /// Store `text` behind what is stored, which nobody has seen here. If that cannot be read, it is
    /// not overwritten.
    async fn add_now(self, text: String) {
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            match self.client.composer_draft(self.scope.clone()).await {
                Ok(stored) => self.save(added_draft(stored, text)).await,
                Err(error) => {
                    tracing::warn!(target: "bcode_tui", %error, "the draft could not be read, so nothing was added to it");
                }
            }
        })
        .await;
    }

    async fn save(self, text: String) {
        if let Err(error) = self.client.set_composer_draft(self.scope, text).await {
            tracing::debug!(target: "bcode_tui", %error, "could not settle the draft");
        }
    }

    /// Save before the program may end, but do not hold it up for long.
    async fn save_now(self, text: String) {
        let _ = tokio::time::timeout(Duration::from_secs(2), self.save(text)).await;
    }
}

/// The view of `model` ended: what would be stored for whom, and whether it goes to an agent, with
/// how many messages.
#[cfg(test)]
pub fn left_root(
    model: &mut root_program::BcodeRuntimeModel,
    carried: &Carried,
) -> (Option<SessionId>, Option<usize>) {
    let (navigation, unsent) = leave_root(model, carried);
    let messages = match navigation {
        RootNavigation::Started(opened) => Some(opened.waiting.len()),
        _ => None,
    };
    (unsent.and_then(|unsent| unsent.session_id), messages)
}

/// What was written while an agent started.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Unsent {
    /// The session in which it was written.
    session_id: Option<SessionId>,
    text: String,
    /// The stored draft was read before, so `text` holds what the user kept of it.
    draft_read: bool,
}

/// What happens to the stored draft at the end.
#[derive(Debug, PartialEq, Eq)]
enum DraftEnd {
    Replace(String),
    Add(String),
    Leave,
}

impl Unsent {
    /// `closed`: the conversation ends here, and the text does not go on with it.
    fn end(self, closed: bool) -> DraftEnd {
        match (self.draft_read, closed) {
            (true, true) => DraftEnd::Replace(self.text),
            (true, false) => DraftEnd::Replace(String::new()),
            (false, true) if !self.text.trim().is_empty() => DraftEnd::Add(self.text),
            (false, _) => DraftEnd::Leave,
        }
    }
}

/// `text` behind the `stored` draft, unless it holds that already.
fn added_draft(stored: Option<String>, text: String) -> String {
    match stored {
        Some(stored) if !stored.trim().is_empty() && !text.contains(&stored) => {
            format!("{stored}\n\n{text}")
        }
        _ => text,
    }
}

/// Store `text` with what was written in `launch_working_directory` without a session.
pub async fn keep_launch_draft(launch_working_directory: std::path::PathBuf, text: String) {
    StoredDraft::of(
        BcodeClient::default_endpoint(),
        None,
        launch_working_directory,
    )
    .add_now(text)
    .await;
}

fn build_root_model(
    initialized: InitializedTui,
    publisher: Option<super::resurrection::Publisher>,
    start: Option<crate::AgentStart>,
    typed_ahead: TypedAhead,
) -> root_program::BcodeRuntimeModel {
    let passive_client = initialized
        .client
        .clone()
        .with_daemon_availability(DaemonAvailability::RequireRunning);
    let mut loop_state = chat_loop::ChatLoopState::new(
        &initialized.client,
        &passive_client,
        initialized.settings.metrics_enabled(),
    );
    loop_state.declarative_streaming_policy = initialized.declarative_streaming_policy;
    loop_state.streaming_presentation_override = initialized.streaming_presentation_override;
    loop_state.agent_start = start;
    loop_state.typed_ahead = typed_ahead;
    let mut model =
        root_program::BcodeRuntimeModel::new(initialized.chat, initialized.settings, loop_state);
    model.resurrection = publisher;
    if let Some(start) = initialized.session_list {
        model
            .loop_state
            .open_session_picker_because(&mut model.chat, start.reason);
    }
    model
}

enum RootNavigation {
    Started(crate::agent_start::OpenedAgent),
    Managed(Option<chat_loop::ManagedOpenRequest>),
    ExecutionPicker(Box<crate::ExecutionPickerRequest>),
}

// Construct the runtime and its run future outside the startup coroutine. Merely
// boxing `run_root` would leave these large by-value temporaries in its poll frame.
fn run_root_runtime<W: Write>(
    terminal: &mut Terminal<&mut W>,
    model: root_program::BcodeRuntimeModel,
    carried: Carried,
) -> impl std::future::Future<Output = Result<(RootNavigation, Option<Unsent>), TuiError>> {
    let input_gate = model.loop_state.input_gate.clone();
    let (runtime, handle) = root_program::runtime(terminal, model);
    let run = Box::pin(root_program::run(runtime, handle, input_gate));
    async move {
        let mut model = run.await?;
        Ok(leave_root(&mut model, &carried))
    }
}

/// Where the user goes from the ordinary view of `model`, which has ended. What goes along to an
/// agent that works there already is put into `carried`.
fn leave_root(
    model: &mut root_program::BcodeRuntimeModel,
    carried: &Carried,
) -> (RootNavigation, Option<Unsent>) {
    // Read before the conversation's parts are taken out of it.
    let unsent = model.chat.app.starting_agent().is_some().then(|| Unsent {
        session_id: model.chat.viewing_session_id(),
        text: model.chat.app.unsent_text().into_owned(),
        draft_read: !model.chat.app.reads_stored_draft(),
    });
    let navigation = if let Some(request) = model.loop_state.execution_picker.take() {
        RootNavigation::ExecutionPicker(Box::new(request))
    } else if let Some((started, chosen)) = model.loop_state.handed_over.take().zip(
        model
            .chat
            .app
            .starting_agent()
            .map(|agent| agent.chosen.clone()),
    ) {
        let in_its_session = model.chat.viewing_session_id() == Some(started.session_id);
        RootNavigation::Started(crate::agent_start::OpenedAgent {
            chosen,
            started,
            in_its_session,
            waiting: model.chat.app.take_unsent(),
            draft: model.chat.app.composer().text().to_owned(),
        })
    } else {
        let mut request = model.loop_state.take_managed_open();
        if let Some(request) = &mut request {
            carried.put(LeftBehind {
                waiting: model.chat.app.take_unsent(),
                draft: request.draft.take(),
                ..LeftBehind::default()
            });
        }
        RootNavigation::Managed(request)
    };
    (navigation, unsent)
}

#[cfg(test)]
mod managed_reattach_tests {
    use super::*;

    #[test]
    fn text_of_a_session_is_the_draft_of_that_session() {
        use bcode_session_models::ComposerDraftScope as Scope;
        let session_id = SessionId::new();
        let of = |session| StoredDraft::of(BcodeClient::default_endpoint(), session, "/p".into());
        assert_eq!(of(Some(session_id)).scope, Scope::Session { session_id });
        let launch = Scope::DraftSession {
            launch_working_directory: "/p".into(),
        };
        assert_eq!(of(None).scope, launch);
    }

    #[test]
    fn a_stored_draft_that_nobody_saw_is_not_overwritten() {
        let unsent = |text: &str, draft_read| Unsent {
            session_id: None,
            text: text.into(),
            draft_read,
        };
        // The text goes on with the agent's conversation, so only a draft that went with it ends.
        assert_eq!(
            unsent("new", true).end(false),
            DraftEnd::Replace(String::new())
        );
        assert_eq!(unsent("new", false).end(false), DraftEnd::Leave);
        // The conversation was closed, and the text stays for the next time.
        assert_eq!(
            unsent("new", true).end(true),
            DraftEnd::Replace("new".into())
        );
        assert_eq!(unsent("new", false).end(true), DraftEnd::Add("new".into()));
        assert_eq!(unsent(" ", false).end(true), DraftEnd::Leave);
        assert_eq!(added_draft(Some("old".into()), "new".into()), "old\n\nnew");
        assert_eq!(
            added_draft(Some("old".into()), "old\n\nnew".into()),
            "old\n\nnew"
        );
        assert_eq!(added_draft(None, "new".into()), "new");
    }

    #[test]
    fn a_failed_resume_says_plainly_why_and_what_helps() {
        let blocked = resume_failure(Some(&bcode_client::ClientError::Server {
            code: "managed_session_conflict".into(),
            message: "conflicting managed harness mutation".into(),
        }));
        assert!(blocked.contains("once that one has ended"), "{blocked}");
        assert!(!blocked.contains("managed_session_conflict"), "{blocked}");
        let signed_out = resume_failure(Some(&bcode_client::ClientError::Server {
            code: "managed_session_signed_out".into(),
            message: "the agent is not signed in".into(),
        }));
        assert!(signed_out.contains("Sign in with"), "{signed_out}");
        let other = resume_failure(Some(&bcode_client::ClientError::Server {
            code: "managed_session_storage_unavailable".into(),
            message: "storage".into(),
        }));
        assert!(
            other.contains("managed_session_storage_unavailable"),
            "{other}"
        );
    }

    #[test]
    fn a_model_whose_resume_failed_is_not_asked_for_on_a_later_visit() {
        let change = ModelChange::new(SessionId::new(), "other".into());
        let visit = || ManagedEntryNotes {
            change: Some(change.clone()),
            ..ManagedEntryNotes::default()
        };
        let mut first = visit();
        assert!(first.for_entry().change.is_some());
        assert_eq!(first.keep_readable("not resumed".into()), None);
        assert!(first.for_entry().change.is_none());
        assert!(visit().for_entry().change.is_none());
    }

    #[tokio::test]
    async fn managed_exit_and_error_await_attachment_teardown() {
        for (failed, outcome) in [
            (false, ManagedRootOutcome::Closed),
            (
                false,
                ManagedRootOutcome::Exit(ManagedExitRequest::Reattach),
            ),
            (
                false,
                ManagedRootOutcome::Exit(ManagedExitRequest::Navigate(None)),
            ),
            (
                false,
                ManagedRootOutcome::ExecutionPicker(Box::new(crate::ExecutionPickerRequest {
                    session_id: Some(SessionId::new()),
                    unstarted: None,
                    draft: "retained".into(),
                    working_directory: "/workspace".into(),
                    current: crate::model_switcher::inventory::CurrentChoice::default(),
                    current_effort: None,
                    pending: None,
                })),
            ),
            (true, ManagedRootOutcome::Closed),
        ] {
            let (entered, entered_rx) = tokio::sync::oneshot::channel();
            let (release, released) = tokio::sync::oneshot::channel();
            let result = if failed {
                Err(TuiError::Io(std::io::Error::other("fixture exit")))
            } else {
                Ok(outcome)
            };
            let exit = finish_managed_attachment(result, async {
                entered.send(()).unwrap();
                released.await.unwrap();
            });
            tokio::pin!(exit);
            tokio::select! {
                biased;
                _ = &mut exit => panic!("exit returned before command teardown"),
                () = async { entered_rx.await.unwrap(); } => {},
            }
            release.send(()).unwrap();
            assert_eq!(exit.await.is_err(), failed);
        }
    }

    #[tokio::test]
    async fn explicit_auth_handoff_does_not_detach_commands_before_login() {
        let result = finish_managed_attachment(Ok(ManagedRootOutcome::Auth), async {
            panic!("auth handoff must retain its command channel");
        })
        .await;
        assert_eq!(result.unwrap(), ManagedRootOutcome::Auth);
    }

    fn binding(
        owner: SessionId,
    ) -> bcode_plugin_sdk::managed_session::ManagedSessionTargetSnapshot {
        binding_at(owner, 1)
    }

    fn binding_at(
        owner: SessionId,
        generation: u64,
    ) -> bcode_plugin_sdk::managed_session::ManagedSessionTargetSnapshot {
        serde_json::from_value(serde_json::json!({
            "session_id": owner,
            "instance": {"instance_id":"primary","plugin_id":"example.native","executable":"/native",
                "config_namespace":"/native/config","auth":{"provider_id":"example.native","profile":"native",
                "credential_namespace":"/native/config","custody":"native_managed"}},
            "target":{"state":"prepared","session":{"open_id":"open","session_id":owner,
                "instance_id":"primary","generation":generation,"native_version":"fixture","requested_native_session_id":null}}
        })).unwrap()
    }

    /// Run one probe test in an isolated child process with private state and no model
    /// credentials, so the probe can bind the default daemon endpoint.
    #[cfg(unix)]
    fn run_isolated_probe(probe: &str) {
        // Strict IPC refuses a socket below a directory that others can write to.
        let root = tempfile::Builder::new()
            .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .tempdir()
            .unwrap();
        let sockets = root.path().join("ipc");
        std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
            .create(&sockets)
            .unwrap();
        let config = root.path().join("config.toml");
        std::fs::write(
            &config,
            r#"
[model]
provider_plugin_id = "example.unrelated"
auth_profile = "unrelated"
[auth.profiles.unrelated]
backend = "env"
provider_id = "example"
owner_plugin_id = "example.unrelated"
[auth.profiles.unrelated.map.api_key]
env = "BCODE_MANAGED_REATTACH_UNSET_KEY_71E9"
"#,
        )
        .unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", probe, "--nocapture"])
            .env("BCODE_MANAGED_REATTACH_PROBE", "1")
            .env("BCODE_CONFIG", config)
            .env("BCODE_STATE_DIR", root.path().join("state"))
            .env("XDG_CONFIG_HOME", root.path().join("config-home"))
            .env(
                "BCODE_SOCKET",
                sockets.canonicalize().unwrap().join("s.sock"),
            )
            .env(
                "BCODE_IPC_ENDPOINT_NAMESPACE",
                bcode_ipc::daemon_namespace(),
            )
            .env_remove("BCODE_IPC_ENDPOINT")
            .env_remove("BCODE_DAEMON_LOG")
            .env_remove("BCODE_CONTEXT")
            .env_remove("BCODE_PROFILE")
            .env_remove("BCODE_MODEL_PROVIDER")
            .env_remove("BCODE_PROVIDER")
            .env_remove("BCODE_MODEL")
            .env_remove("BCODE_MODEL_PROFILE")
            .env_remove("BCODE_AUTH_PROFILE")
            .env_remove("BCODE_AUTH_POOL")
            .env_remove("BCODE_CLI_OVERRIDES_JSON")
            .env_remove("BCODE_MANAGED_REATTACH_UNSET_KEY_71E9")
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[cfg(unix)]
    #[test]
    fn explicit_managed_reattach_works_without_unrelated_model_credentials() {
        if std::env::var_os("BCODE_MANAGED_REATTACH_PROBE").is_some() {
            return;
        }
        run_isolated_probe("runtime::managed_reattach_tests::managed_reattach_probe");
    }

    #[cfg(unix)]
    #[test]
    fn stale_owner_after_daemon_restart_recovers_then_reattaches_new_generation() {
        if std::env::var_os("BCODE_MANAGED_REATTACH_PROBE").is_some() {
            return;
        }
        run_isolated_probe("runtime::managed_reattach_tests::managed_recovery_probe");
    }

    /// How long the client of the recovery probe waits for an ordinary answer.
    #[cfg(unix)]
    const PROBE_ANSWER: Duration = Duration::from_secs(1);

    /// Fake restarted daemon: the watch reports a stale owner until recovery advances the
    /// canonical generation; recovery records exactly one identity and replays nothing.
    #[cfg(unix)]
    #[derive(Default)]
    struct RecoveryProbe {
        generation: std::sync::atomic::AtomicU64,
        recoveries: std::sync::atomic::AtomicUsize,
        watches: std::sync::atomic::AtomicUsize,
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn managed_recovery_probe() {
        if std::env::var_os("BCODE_MANAGED_REATTACH_PROBE").is_none() {
            return;
        }
        let owner = SessionId::new();
        let listener = bcode_ipc::LocalIpcListener::bind(&bcode_ipc::default_endpoint()).unwrap();
        let probe = Arc::new(RecoveryProbe::default());
        probe
            .generation
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let (stop_peer, stop) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(serve_recoveries(listener, owner, Arc::clone(&probe), stop));
        let request = history_flow::initial_transcript_window_request(Rect::new(0, 0, 80, 24));
        let (connection, _attached, _binding) = tokio::time::timeout(
            Duration::from_secs(5),
            prepare_managed_reattachment(
                bcode_client::ManagedSessionClient::default_endpoint()
                    .with_request_timeout(PROBE_ANSWER),
                owner,
                "primary",
                ManagedGeneration::Exactly(1),
                request.clone(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let commands = connection.command_handle();
        let reader = connection.command_handle();
        let (sender, mut receiver) = history_flow::session_stream_channel();
        let forwarding = tokio::spawn(history_flow::forward_managed_session_events(
            connection, sender,
        ));
        let update = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            update,
            history_flow::SessionStreamUpdate::ManagedOwnershipLost { session_id } if session_id == owner
        ));
        tokio::time::timeout(Duration::from_secs(1), forwarding)
            .await
            .unwrap()
            .unwrap();
        let mut budget = ManagedReentryBudget::default();
        let recovery_step = next_managed_step(
            ManagedChatExit::Resumed(crate::managed_flow::resume_agent(commands, 1).await),
            1,
            &mut budget,
        );
        let ManagedJourneyStep::Continue { generation, status } = recovery_step else {
            panic!("stale ownership must recover to a new generation");
        };
        assert_eq!(generation, 2);
        read_and_write_at_earlier_generation(reader, owner).await;
        assert!(status.contains("goes on"), "{status}");
        let (_connection, _attached, rebound) = tokio::time::timeout(
            Duration::from_secs(5),
            prepare_managed_reattachment(
                bcode_client::ManagedSessionClient::default_endpoint(),
                owner,
                "primary",
                ManagedGeneration::Exactly(generation),
                request,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(rebound.target.generation(), 2);
        assert_eq!(
            probe.recoveries.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(probe.watches.load(std::sync::atomic::Ordering::SeqCst), 1);
        stop_peer.send(()).unwrap();
        server.await.unwrap();
    }

    #[cfg(unix)]
    async fn serve_recoveries(
        listener: bcode_ipc::LocalIpcListener,
        owner: SessionId,
        probe: Arc<RecoveryProbe>,
        mut stop: tokio::sync::oneshot::Receiver<()>,
    ) {
        let mut tasks = Vec::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let served = serve_recovery(accepted.unwrap(), owner, Arc::clone(&probe));
                    tasks.push(tokio::spawn(served));
                }
                _ = &mut stop => break,
            }
        }
        for task in tasks {
            task.abort();
            let _ = task.await;
        }
    }

    /// A window that was attached before the agent was resumed, maybe by another one, still reads
    /// what was said and stores what is written.
    #[cfg(unix)]
    async fn read_and_write_at_earlier_generation(
        commands: bcode_client::ManagedSessionCommandHandle,
        owner: SessionId,
    ) {
        use crate::effects::{TuiEffect, TuiEffectResult};
        use bcode_tui_transcript::window::{IssuedRequest, WindowRequest};
        let load = crate::transcript_v2_host::effects::HistoryLoad {
            session_id: owner,
            request: bcode_tui_transcript::engine::HostRequest::Window(IssuedRequest {
                generation: 1,
                request: WindowRequest::Tail,
            }),
            resident_last: None,
            epoch: 0,
        };
        let (progress, _progress) = tokio::sync::mpsc::channel(1);
        let save = TuiEffect::SaveDraft {
            scope: bcode_session_models::ComposerDraftScope::Session { session_id: owner },
            text: "not sent yet".into(),
        }
        .run_managed(commands.clone(), Some(1), None, progress.clone());
        let is_saved = matches!(
            Box::pin(save).await,
            TuiEffectResult::SaveDraft { result: Ok(()), .. }
        );
        assert!(is_saved, "a draft belongs to the session");
        let read = TuiEffect::LoadTranscriptV2History { load }.run_managed(
            commands,
            Some(1),
            None,
            progress,
        );
        let is_read = matches!(
            Box::pin(read).await,
            TuiEffectResult::TranscriptV2HistoryLoaded { result: Ok(_), .. }
        );
        assert!(is_read, "what was said belongs to the session");
    }

    #[cfg(unix)]
    async fn serve_recovery(
        mut stream: bcode_ipc::LocalIpcStream,
        owner: SessionId,
        probe: Arc<RecoveryProbe>,
    ) {
        use bcode_ipc::{Request, Response, ResponsePayload};
        reattach_handshake(&mut stream).await;
        let envelope = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
        let request = bcode_ipc::decode_request(&envelope.payload).unwrap();
        let attached_stream = matches!(&request, Request::AttachSessionProjectionWindow { .. });
        let response = match request {
            Request::ManagedSession { request } if request.operation == "binding" => {
                let generation = probe.generation.load(std::sync::atomic::Ordering::SeqCst);
                Response::Ok(ResponsePayload::ManagedSession {
                    response: bcode_ipc::ManagedSessionResponse::new::<
                        bcode_plugin_sdk::managed_session::contract::client::BindingEndpoint,
                    >(&Some(binding_at(owner, generation)))
                    .unwrap(),
                })
            }
            Request::ManagedSession { request } if request.operation == "recover" => {
                let recovery = request
                    .decode::<bcode_plugin_sdk::managed_session::contract::client::RecoverEndpoint>(
                    )
                    .unwrap()
                    .request;
                assert_eq!(recovery.session_id, owner.into());
                assert_eq!(recovery.instance_id, "primary");
                assert_eq!(recovery.expected_generation, 1);
                probe
                    .recoveries
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                probe
                    .generation
                    .store(2, std::sync::atomic::Ordering::SeqCst);
                // An agent that starts slowly, or that is slow to say whether it is signed in, is
                // awaited longer than other answers.
                tokio::time::sleep(PROBE_ANSWER * 3 / 2).await;
                let response = bcode_harness_models::HarnessServiceResponse {
                    schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
                    request_id: recovery.recovery_id,
                    operation: bcode_harness_models::HarnessOperation::Open,
                    kind: bcode_harness_models::HarnessServiceResponseKind::Opened {
                        response: bcode_harness_models::HarnessSessionBinding {
                            schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
                            session_id: owner.to_string(),
                            instance_id: "primary".into(),
                            native_session_id: "native".into(),
                            native_version: "fixture".into(),
                            generation: 2,
                        },
                    },
                };
                Response::Ok(ResponsePayload::ManagedSession {
                    response: bcode_ipc::ManagedSessionResponse::new::<
                        bcode_plugin_sdk::managed_session::contract::client::RecoverEndpoint,
                    >(&response)
                    .unwrap(),
                })
            }
            Request::SetComposerDraft { text, .. } => {
                assert_eq!(text, "not sent yet");
                Response::Ok(ResponsePayload::ComposerDraftSet)
            }
            Request::SessionHistoryPage { session_id, .. } => {
                assert_eq!(session_id, owner);
                Response::Ok(ResponsePayload::SessionHistoryPage {
                    page: bcode_session_models::SessionHistoryPage {
                        session_id: owner,
                        events: Vec::new(),
                        compatibility_issues: Vec::new(),
                        next_cursor: None,
                        has_more: false,
                    },
                })
            }
            Request::CallPluginService { operation, .. } => {
                assert_eq!(operation, "watch");
                probe
                    .watches
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Response::Err(bcode_ipc::ErrorResponse::new(
                    "managed_session_stale_owner",
                    "owner generation is not live after daemon restart",
                ))
            }
            Request::AttachSessionProjectionWindow { session_id, .. } => {
                assert_eq!(session_id, owner);
                Response::Ok(ResponsePayload::Attached {
                    session_id: owner,
                    session: serde_json::from_value(serde_json::json!({"id":owner,"name":null,"client_count":1,"created_at_ms":0,"updated_at_ms":0,"working_directory":"/workspace"})).unwrap(),
                    history: Vec::new(), input_history: Vec::new(), input_history_older_before: None, usage_summary: None, import_warnings: Vec::new(),
                    draft: None, runtime_selection: bcode_session_models::SessionRuntimeSelection::default(), projection_window: None,
                })
            }
            _ => panic!("recovery must not submit, start, or replay native work"),
        };
        let envelope = bcode_ipc::response_envelope(envelope.request_id, &response).unwrap();
        bcode_ipc::send_envelope(&mut stream, &envelope)
            .await
            .unwrap();
        if attached_stream {
            std::future::pending::<()>().await;
        }
    }

    #[test]
    fn reentry_budget_bounds_automatic_continuation_per_window() {
        let start = std::time::Instant::now();
        let mut budget = ManagedReentryBudget {
            window_started: start,
            attempts: 0,
        };
        assert!(budget.allow(start));
        assert!(budget.allow(start));
        assert!(budget.allow(start));
        assert!(!budget.allow(start));
        assert!(budget.allow(start + MANAGED_REENTRY_WINDOW));
    }

    #[test]
    fn a_failed_resume_ends_the_journey_and_says_why() {
        let step = next_managed_step(
            ManagedChatExit::Resumed(Err("The agent is not signed in.".into())),
            4,
            &mut ManagedReentryBudget::default(),
        );
        let ManagedJourneyStep::End(ManagedJourneyEnd::Failed(message)) = step else {
            panic!("the conversation is entered without its agent");
        };
        assert!(message.contains("not signed in"), "{message}");
    }

    #[test]
    fn managed_exits_map_to_journey_steps_without_recovery_for_plain_reattach() {
        let mut budget = ManagedReentryBudget::default();
        assert!(matches!(
            next_managed_step(ManagedChatExit::Closed, 4, &mut budget),
            ManagedJourneyStep::End(ManagedJourneyEnd::Closed)
        ));
        let navigate = SessionId::new();
        assert!(matches!(
            next_managed_step(ManagedChatExit::Navigate(Some(navigate)), 4, &mut budget),
            ManagedJourneyStep::End(ManagedJourneyEnd::Navigate(Some(id))) if id == navigate
        ));
        for _ in 0..MANAGED_REENTRY_LIMIT {
            assert!(matches!(
                next_managed_step(ManagedChatExit::Reattach, 4, &mut budget),
                ManagedJourneyStep::Continue { generation: 4, .. }
            ));
        }
        let ManagedJourneyStep::End(ManagedJourneyEnd::Failed(message)) =
            next_managed_step(ManagedChatExit::Reattach, 4, &mut budget)
        else {
            panic!("repeated loss must stop with an actionable message");
        };
        assert!(message.contains(REOPEN_HINT), "{message}");
    }

    #[cfg(unix)]
    #[derive(Default)]
    struct PollProbe {
        polls: std::sync::atomic::AtomicUsize,
        held: tokio::sync::Notify,
        release: tokio::sync::Notify,
        committed: tokio::sync::Notify,
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn managed_reattach_probe() {
        if std::env::var_os("BCODE_MANAGED_REATTACH_PROBE").is_none() {
            return;
        }
        let owner = SessionId::new();
        let listener = bcode_ipc::LocalIpcListener::bind(&bcode_ipc::default_endpoint()).unwrap();
        let probe = Arc::new(PollProbe::default());
        let server_probe = Arc::clone(&probe);
        let (stop_peer, mut stop) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let mut tasks = Vec::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        tasks.push(tokio::spawn(serve_reattach_observation(accepted.unwrap(), owner, Arc::clone(&server_probe))));
                    }
                    _ = &mut stop => break,
                }
            }
            for task in tasks {
                task.abort();
                let _ = task.await;
            }
        });
        let request = history_flow::initial_transcript_window_request(Rect::new(0, 0, 80, 24));
        let (connection, attached, canonical) = tokio::time::timeout(
            Duration::from_secs(5),
            prepare_managed_reattachment(
                bcode_client::ManagedSessionClient::default_endpoint(),
                owner,
                "primary",
                ManagedGeneration::Exactly(1),
                request,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        validate_reattach_binding(
            owner,
            "primary",
            ManagedGeneration::Exactly(1),
            attached.session.id,
            &canonical,
        )
        .unwrap();
        assert_eq!(attached.draft.as_deref(), Some("retained draft"));
        let commands = connection.command_handle();
        let (sender, mut receiver) = history_flow::session_stream_channel();
        let forwarding = tokio::spawn(history_flow::forward_managed_session_events(
            connection, sender,
        ));
        Box::pin(exercise_held_poll_controls(commands, &probe)).await;
        probe.release.notify_one();
        let output = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(output, history_flow::SessionStreamUpdate::Event(event)
            if matches!(*event, bcode_ipc::Event::Session(ref event)
                if matches!(&event.kind, bcode_session_models::SessionEventKind::AssistantMessage { text } if text == "native output after empty page")))
        );
        assert_eq!(probe.polls.load(std::sync::atomic::Ordering::SeqCst), 1);
        // Dropping UI observation cancels its attachment futures promptly.
        drop(receiver);
        tokio::time::timeout(Duration::from_secs(1), forwarding)
            .await
            .unwrap()
            .unwrap();
        let polls = probe.polls.load(std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(probe.polls.load(std::sync::atomic::Ordering::SeqCst), polls);
        stop_peer.send(()).unwrap();
        server.await.unwrap();
    }

    #[cfg(unix)]
    async fn exercise_held_poll_controls(
        commands: bcode_client::ManagedSessionCommandHandle,
        probe: &PollProbe,
    ) {
        tokio::time::timeout(Duration::from_secs(5), async {
            probe.held.notified().await;
            let retained = commands
                .prepare_managed_composer_submission(
                    ("poll-input".into(), "poll-attempt".into()),
                    "input during held poll".into(),
                    false,
                    None,
                )
                .await
                .unwrap();
            commands
                .submit_managed_composer_request(retained)
                .await
                .unwrap();
            commands
                .interrupt(1, "poll-interrupt".into())
                .await
                .unwrap();
        })
        .await
        .expect("native poll must not block input/interrupt");
    }

    #[cfg(unix)]
    async fn serve_reattach_observation(
        mut stream: bcode_ipc::LocalIpcStream,
        owner: SessionId,
        probe: Arc<PollProbe>,
    ) {
        use bcode_ipc::{Request, ResponsePayload};
        reattach_handshake(&mut stream).await;
        let envelope = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
        let request = bcode_ipc::decode_request(&envelope.payload).unwrap();
        let attached_stream = matches!(&request, Request::AttachSessionProjectionWindow { .. });
        let payload = match request {
            Request::ManagedSession { request } => ResponsePayload::ManagedSession {
                response: probe_managed_reply(owner, &request),
            },
            Request::CallPluginService {
                interface_id,
                operation,
                payload,
            } => {
                use bcode_plugin_sdk::managed_session::contract::client::WatchEndpoint;
                assert_eq!(
                    interface_id,
                    bcode_plugin_sdk::managed_session::INTERFACE_ID_STR
                );
                assert_eq!(operation, "watch");
                let query =
                    bcode_plugin_sdk::managed_session::decode_request_frame::<WatchEndpoint>(
                        &payload,
                    )
                    .unwrap()
                    .request;
                assert_eq!(query.session_id, owner.into());
                assert_eq!(query.instance_id, "primary");
                assert_eq!(query.generation, 1);
                // One watch per attachment: the daemon ingests and pushes committed pages.
                let poll = probe
                    .polls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                assert_eq!(poll, 0, "attachments must not poll for native output");
                probe.held.notify_one();
                probe.release.notified().await;
                probe.committed.notify_one();
                ResponsePayload::PluginServiceResult {
                    response: bcode_ipc::PluginServiceResponse {
                        payload:
                            bcode_plugin_sdk::managed_session::response_frame::<WatchEndpoint>(&())
                                .unwrap(),
                        error: None,
                    },
                }
            }
            Request::AttachSessionProjectionWindow { session_id, .. } => {
                assert_eq!(session_id, owner);
                ResponsePayload::Attached {
                    session_id: owner,
                    session: serde_json::from_value(serde_json::json!({"id":owner,"name":null,"client_count":1,"created_at_ms":0,"updated_at_ms":0,"working_directory":"/workspace"})).unwrap(),
                    history: Vec::new(), input_history: Vec::new(), input_history_older_before: None, usage_summary: None, import_warnings: Vec::new(),
                    draft: Some("retained draft".into()), runtime_selection: bcode_session_models::SessionRuntimeSelection::default(), projection_window: None,
                }
            }
            _ => panic!("reattachment must remain bounded observation only"),
        };
        reattach_reply(&mut stream, envelope.request_id, payload).await;
        if attached_stream {
            probe.committed.notified().await;
            let event = bcode_ipc::Event::Session(bcode_session_models::SessionEvent {
                schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
                sequence: 1,
                timestamp_ms: 0,
                session_id: owner,
                provenance: None,
                kind: bcode_session_models::SessionEventKind::AssistantMessage {
                    text: "native output after empty page".into(),
                },
            });
            bcode_ipc::send_envelope(&mut stream, &bcode_ipc::event_envelope(&event).unwrap())
                .await
                .unwrap();
            // Keep the event transport open; receiver drop must stop its companion poller.
            std::future::pending::<()>().await;
        }
    }

    #[cfg(unix)]
    async fn reattach_handshake(stream: &mut bcode_ipc::LocalIpcStream) {
        use bcode_ipc::{Request, ResponsePayload};
        let hello = bcode_ipc::recv_envelope(stream).await.unwrap();
        let Request::Hello {
            runtime_context: Some(context),
            ..
        } = bcode_ipc::decode_request(&hello.payload).unwrap()
        else {
            panic!("configuration-bound hello required")
        };
        assert!(context.provider_context.auth.is_none());
        let config = bcode_config::decode_effective_config(
            context.effective_config_toml.as_deref().unwrap(),
        )
        .unwrap();
        assert!(
            config.auth.profiles["unrelated"]
                .map
                .contains_key("api_key")
        );
        let (_, digest) = bcode_daemon_lifecycle::current_executable_identity().unwrap();
        reattach_reply(
            stream,
            hello.request_id,
            ResponsePayload::Hello {
                protocol_version: bcode_ipc::ProtocolVersion::current(),
                client_id: bcode_session_models::ClientId::new(),
                daemon: bcode_ipc::DaemonStatus {
                    namespace: bcode_ipc::daemon_namespace(),
                    protocol_version: u32::from(bcode_ipc::CURRENT_PROTOCOL_VERSION),
                    artifact_id: Some(bcode_ipc::ArtifactId::current()),
                    build_fingerprint: bcode_ipc::BUILD_FINGERPRINT.into(),
                    executable_digest: Some(digest),
                    storage_writer_epoch: Some(bcode_ipc::CURRENT_SESSION_STORAGE_WRITER_EPOCH),
                    session_event_schema_version: Some(
                        bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
                    ),
                    state_location_id: Some(bcode_ipc::state_location_id()),
                    ..bcode_ipc::DaemonStatus::default()
                },
            },
        )
        .await;
    }

    #[cfg(unix)]
    fn probe_managed_reply(
        owner: SessionId,
        request: &bcode_ipc::ManagedSessionRequest,
    ) -> bcode_ipc::ManagedSessionResponse {
        use bcode_harness_models::{HarnessRequestKind, HarnessServiceResponseKind};
        use bcode_plugin_sdk::managed_session::{CallOperation, contract::client};
        if let Ok(input) = request.decode::<client::BindingEndpoint>() {
            assert_eq!(input.request.session_id, owner.into());
            return bcode_ipc::ManagedSessionResponse::new::<client::BindingEndpoint>(&Some(
                binding(owner),
            ))
            .unwrap();
        }
        let call = CallOperation::from_operation(&request.operation)
            .unwrap()
            .decode_frame(&request.frame)
            .unwrap();
        assert_eq!(call.session_id, Some(owner.into()));
        let operation = call.harness.kind.operation();
        let kind = match call.harness.kind {
            HarnessRequestKind::Submit { submission, .. } => {
                assert_eq!(submission.text, "input during held poll");
                HarnessServiceResponseKind::Receipt {
                    response: bcode_harness_models::HarnessReceipt {
                        submission_id: submission.submission_id,
                        attempt_id: submission.attempt_id,
                        session_id: owner.to_string(),
                        generation: 1,
                        state: bcode_harness_models::HarnessDeliveryState::Accepted,
                        native_request_id: None,
                    },
                }
            }
            HarnessRequestKind::Interrupt { request: control } => {
                HarnessServiceResponseKind::Acknowledged {
                    mutation_id: control.mutation_id,
                }
            }
            _ => panic!("only input/control during held poll"),
        };
        bcode_ipc::ManagedSessionResponse::new::<client::FollowupEndpoint>(
            &bcode_harness_models::HarnessServiceResponse {
                schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
                request_id: call.harness.request_id,
                operation,
                kind,
            },
        )
        .unwrap()
    }

    #[cfg(unix)]
    async fn reattach_reply(
        stream: &mut bcode_ipc::LocalIpcStream,
        id: u64,
        payload: bcode_ipc::ResponsePayload,
    ) {
        let envelope = bcode_ipc::response_envelope(id, &bcode_ipc::Response::Ok(payload)).unwrap();
        bcode_ipc::send_envelope(stream, &envelope).await.unwrap();
    }

    #[test]
    fn reattachment_rejects_foreign_session_instance_generation_and_invalid_canonical_binding() {
        let owner = SessionId::new();
        let snapshot = binding(owner);
        validate_reattach_binding(
            owner,
            "primary",
            ManagedGeneration::Exactly(1),
            owner,
            &snapshot,
        )
        .unwrap();
        assert!(
            validate_reattach_binding(
                SessionId::new(),
                "primary",
                ManagedGeneration::Exactly(1),
                owner,
                &snapshot
            )
            .is_err()
        );
        assert!(
            validate_reattach_binding(
                owner,
                "primary",
                ManagedGeneration::Exactly(1),
                SessionId::new(),
                &snapshot
            )
            .is_err()
        );
        assert!(
            validate_reattach_binding(
                owner,
                "foreign",
                ManagedGeneration::Exactly(1),
                owner,
                &snapshot
            )
            .is_err()
        );
        assert!(
            validate_reattach_binding(
                owner,
                "primary",
                ManagedGeneration::Exactly(2),
                owner,
                &snapshot
            )
            .is_err()
        );
        for (allowed, generation) in [
            (true, ManagedGeneration::AtLeast(1)),
            (false, ManagedGeneration::AtLeast(2)),
            (false, ManagedGeneration::AtLeast(0)),
        ] {
            let bound = validate_reattach_binding(owner, "primary", generation, owner, &snapshot);
            assert_eq!(bound.is_ok(), allowed, "{generation:?}");
        }
        assert!(
            validate_reattach_binding(
                owner,
                "primary",
                ManagedGeneration::Exactly(0),
                owner,
                &snapshot
            )
            .is_err()
        );
        let mut inconsistent = snapshot;
        inconsistent.instance.instance_id = "foreign".into();
        assert!(
            validate_reattach_binding(
                owner,
                "foreign",
                ManagedGeneration::Exactly(1),
                owner,
                &inconsistent
            )
            .is_err()
        );
    }
}

#[cfg(test)]
mod saved_appearance_tests {
    use super::{SavedAppearance, apply_initial_config, chat_loop, session_flow};

    fn chat() -> session_flow::ActiveChat {
        let (event_sender, event_receiver) = super::history_flow::session_stream_channel();
        session_flow::ActiveChat {
            app: super::super::app::BmuxApp::new_with_history(None, &[], &[]),
            agents: session_flow::AgentCatalog::default(),
            attachment: session_flow::ChatSessionAttachment::Draft,
            event_sender,
            event_receiver,
            event_task: None,
            opening_session_progress: None,
            pending_effects: super::TuiEffectQueue::default(),
        }
    }

    fn start(appearance: SavedAppearance) -> session_flow::ActiveChat {
        start_with(bcode_config::BcodeConfig::default(), appearance)
    }

    fn start_with(
        config: bcode_config::BcodeConfig,
        appearance: SavedAppearance,
    ) -> session_flow::ActiveChat {
        let mut chat = chat();
        let cwd = std::path::PathBuf::from(".");
        let mut settings = chat_loop::TuiRuntimeSettings::bootstrap(cwd.clone(), &[]);
        let _ = apply_initial_config(
            Ok(config),
            Ok(None),
            appearance,
            None,
            &cwd,
            &mut settings,
            &mut chat,
        );
        chat
    }

    /// A start that opens `session_id` with a key bound to the unknown action `app.exti`.
    fn start_with_mistyped_binding(
        session_id: bcode_session_models::SessionId,
    ) -> super::InitializedTui {
        let mut config = bcode_config::BcodeConfig::default();
        config
            .tui
            .keybindings
            .chat
            .insert("ctrl+q".into(), "app.exti".into());
        start_with_presentation(
            config,
            session_id,
            super::super::plugin_tui::tests::presentation_with_registry(
                bcode_plugin_sdk::tui::PluginTuiRegistry::default(),
            )
            .0,
        )
    }

    fn start_with_presentation(
        config: bcode_config::BcodeConfig,
        session_id: bcode_session_models::SessionId,
        presentation: super::super::plugin_tui::PluginTuiPresentation,
    ) -> super::InitializedTui {
        super::initialize_tui_with_presentation(
            bmux_tui::geometry::Rect::new(0, 0, 80, 24),
            Some(session_id),
            &[],
            super::super::TuiLaunchOptions::default(),
            super::PreparedPresentation {
                config: Ok(config),
                streaming_override: Ok(None),
                presentation: Ok(std::sync::Arc::new(presentation)),
                structure_rules: Ok(Vec::new()),
                appearance: SavedAppearance {
                    sidebar: None,
                    theme: Ok(None),
                    profile: Ok(None),
                    contrast: Ok(std::collections::BTreeMap::new()),
                },
            },
            None,
        )
    }

    fn binding_notices(chat: &session_flow::ActiveChat) -> Vec<String> {
        chat.app
            .ephemeral_notices()
            .map(|notice| notice.text().to_owned())
            .filter(|text| text.contains("\"app.exti\""))
            .collect()
    }

    #[tokio::test]
    async fn startup_names_a_mistyped_key_binding_once() {
        let mut started = start_with_mistyped_binding(bcode_session_models::SessionId::new());
        // The same configuration again, as a reload applies it.
        started
            .settings
            .announce_configuration_notices(&mut started.chat);
        let notices = binding_notices(&started.chat);
        drop(started);
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains("did you mean \"app.exit\"?"));
    }

    #[tokio::test]
    async fn startup_names_a_left_out_plugin_frontend_once() {
        // Frontends load and stop on a blocking thread.
        let runtime = tokio::runtime::Handle::current();
        let notices = tokio::task::spawn_blocking(move || {
            let _runtime = runtime.enter();
            let mut started = start_with_presentation(
                bcode_config::BcodeConfig::default(),
                bcode_session_models::SessionId::new(),
                super::super::plugin_tui::tests::presentation_with_an_older_frontend(),
            );
            // The same presentation again, as a reload applies it.
            started
                .settings
                .announce_configuration_notices(&mut started.chat);
            let notices = started
                .chat
                .app
                .ephemeral_notices()
                .map(|notice| notice.text().to_owned())
                .filter(|text| text.contains("test.composer-fallback"))
                .collect::<Vec<_>>();
            drop(started);
            notices
        })
        .await
        .unwrap();
        assert_eq!(notices.len(), 1, "{notices:?}");
        // The frontend is built into the program.
        assert!(notices[0].ends_with("; update Bcode"), "{notices:?}");
    }

    #[tokio::test]
    async fn the_message_about_key_bindings_survives_a_failed_or_replaced_open() {
        use bmux_tui_runtime::{Program as _, RuntimeEvent};
        for replaced in [false, true] {
            let first = bcode_session_models::SessionId::new();
            let mut model = super::build_root_model(
                start_with_mistyped_binding(first),
                None,
                None,
                super::TypedAhead::default(),
            );
            let mut opening = first;
            if replaced {
                opening = bcode_session_models::SessionId::new();
                session_flow::start_switch_session(
                    &mut model.chat,
                    opening,
                    session_flow::initial_transcript_window_request(bmux_tui::geometry::Rect::new(
                        0, 0, 80, 24,
                    )),
                );
            }
            session_flow::complete_switch_session(
                &mut model.chat,
                opening,
                Err(super::TuiError::SessionUnavailable {
                    session_id: opening,
                    reason: "gone".to_owned(),
                }),
            );
            for _ in 0..2 {
                model
                    .update(RuntimeEvent::Terminal(bmux_tui::event::Event::Tick))
                    .unwrap();
            }
            let notices = binding_notices(&model.chat);
            let status = model.chat.app.status().to_owned();
            drop(model);
            assert!(status.contains("session open failed"), "{status}");
            assert_eq!(notices.len(), 1, "replaced: {replaced}, {notices:?}");
        }
    }

    #[tokio::test]
    async fn startup_restores_sidebar_visibility_and_requested_width() {
        // Zero, the automatic width older versions saved, is the default width.
        for (visible, width, requested) in [(true, 48, 48), (false, 42, 42), (true, 0, 36)] {
            let chat = start(SavedAppearance {
                sidebar: Some(bcode_config::SavedTuiSidebar {
                    visible,
                    width,
                    layout: None,
                }),
                theme: Ok(None),
                profile: Ok(None),
                contrast: Ok(std::collections::BTreeMap::new()),
            });
            assert_eq!(chat.app.monitor_pinned(), visible);
            assert_eq!(chat.app.sidebar_width(), requested);
        }
    }

    #[tokio::test]
    async fn startup_applies_the_saved_theme_and_profile() {
        let configured = start(SavedAppearance {
            sidebar: None,
            theme: Ok(None),
            profile: Ok(None),
            contrast: Ok(std::collections::BTreeMap::new()),
        });
        let chat = start(SavedAppearance {
            sidebar: None,
            theme: Ok(Some("bcode-light".to_owned())),
            profile: Ok(Some("zen".to_owned())),
            contrast: Ok(std::collections::BTreeMap::new()),
        });
        assert_eq!(chat.app.tui_config().theme.name, "bcode-light");
        assert_eq!(chat.app.tui_config().theme.profile.as_deref(), Some("zen"));
        assert_ne!(
            chat.app.presented_theme().canvas,
            configured.app.presented_theme().canvas
        );
    }

    #[tokio::test]
    async fn startup_applies_contrast_saved_for_the_presented_theme() {
        let exact = start(SavedAppearance {
            sidebar: None,
            theme: Ok(Some("bcode-light".to_owned())),
            profile: Ok(None),
            contrast: Ok(std::collections::BTreeMap::new()),
        });
        let raised = start(SavedAppearance {
            sidebar: None,
            theme: Ok(Some("bcode-light".to_owned())),
            profile: Ok(None),
            contrast: Ok(std::collections::BTreeMap::from([(
                "bcode-light".to_owned(),
                bcode_tui_theme::adjustment::ContrastOverride {
                    contrast: Some(
                        bcode_tui_theme::adjustment::ContrastFactor::new(1.6).expect("factor"),
                    ),
                    ..Default::default()
                },
            )])),
        });
        assert_eq!(
            raised
                .app
                .theme_contrast_settings("bcode-light")
                .factor
                .get(),
            1.6
        );
        assert_ne!(
            raised.app.presented_theme().muted,
            exact.app.presented_theme().muted
        );
    }

    #[tokio::test]
    async fn startup_keeps_the_configured_theme_when_the_saved_one_is_unavailable() {
        let configured = start(SavedAppearance {
            sidebar: None,
            theme: Ok(None),
            profile: Ok(None),
            contrast: Ok(std::collections::BTreeMap::new()),
        });
        let chat = start(SavedAppearance {
            sidebar: None,
            theme: Ok(Some("no-such-theme".to_owned())),
            profile: Ok(None),
            contrast: Ok(std::collections::BTreeMap::new()),
        });
        assert_eq!(
            chat.app.tui_config().theme.name,
            configured.app.tui_config().theme.name
        );
    }

    #[tokio::test]
    async fn saved_appearance_precedence_is_the_shared_resolution() {
        use bcode_tui_theme::appearance::{self, ThemePreferences, VariantPreference};

        assert_eq!(
            super::super::theme::theme_preferences(&bcode_config::TuiThemeConfig::default()),
            ThemePreferences::default(),
            "bcode's configured defaults are the shared defaults"
        );
        let mut config = bcode_config::BcodeConfig::default();
        config.tui.theme.name = "nord".to_owned();
        config.tui.theme.profile = Some("bare".to_owned());
        config.tui.theme.variant = bcode_config::TuiThemeVariant::Dark;
        for (theme, profile) in [
            (Some("catppuccin-mocha"), Some("structured")),
            (Some("no-such-theme"), Some("structured")),
            (Some("catppuccin-mocha"), Some("nord")),
            (Some("catppuccin-mocha"), Some(appearance::NO_PROFILE)),
            (None, None),
        ] {
            let chat = start_with(
                config.clone(),
                SavedAppearance {
                    sidebar: None,
                    theme: Ok(theme.map(str::to_owned)),
                    profile: Ok(profile.map(str::to_owned)),
                    contrast: Ok(std::collections::BTreeMap::new()),
                },
            );
            let configured = ThemePreferences {
                name: "nord".to_owned(),
                profile: Some("bare".to_owned()),
                variant: VariantPreference::Dark,
                ..ThemePreferences::default()
            };
            let (shared, _) = appearance::apply_saved_appearance(
                &configured,
                &appearance::SavedAppearance {
                    theme: theme.map(str::to_owned),
                    profile: profile.map(str::to_owned),
                },
                &bcode_tui_theme::definition::ThemeCatalog::bundled().expect("bundled"),
                bcode_tui_theme::definition::ResolvedThemeVariant::Dark,
            );
            assert_eq!(chat.app.tui_config().theme.name, shared.name, "{theme:?}");
            assert_eq!(
                chat.app.tui_config().theme.profile,
                shared.profile,
                "{profile:?}"
            );
        }
    }
}
