//! Terminal user interface for Bcode.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

pub mod harness_sessions;
mod queue_recovery_command;
mod terminal_shell;
pub use terminal_shell::{TerminalRecoveryAction, TerminalShell};

pub(crate) mod activity;
pub(crate) mod app;
pub(crate) mod appearance_picker;
mod appearance_picker_axes;
pub(crate) mod appearance_picker_render;
mod appearance_picker_sample;
pub(crate) mod artifact_stream;
pub(crate) mod attention;
mod auth_browser;
pub mod auth_inline;
pub(crate) mod auth_pool_picker;
pub(crate) mod auth_pool_picker_render;
pub(crate) mod chat_loop;
mod child_request_fence;
pub(crate) mod clipboard_image;
pub(crate) mod command_palette;
pub(crate) mod command_palette_render;
pub(crate) mod composer_flow;
pub(crate) mod composer_submit;
pub(crate) mod cursor_blink;
pub(crate) mod daemon_issue;
pub(crate) mod effects;
pub(crate) mod ephemeral_notices;
pub mod eval_launcher;
mod execution_flow;
mod execution_picker;
pub mod model_switcher;
mod model_switcher_host;
mod native_setup;
pub use execution_flow::{ExecutionPickerRequest, run_native_setup_in_shell};
pub use native_setup::{NativeSetupOutcome, harness_instance};
pub(crate) mod exit_state;
pub(crate) mod filtered_list;
pub(crate) mod foreground;
pub(crate) mod history_flow;
pub(crate) mod input;
pub(crate) mod input_history;
pub mod inspector;
pub(crate) mod inspector_render;
pub(crate) mod interactive_surface;
pub(crate) mod invalidation;
pub(crate) mod keymap;
mod main_panels;
pub(crate) mod markdown_activation;
pub(crate) mod markdown_image;
pub(crate) mod markdown_mermaid;
pub mod metrics_launcher;
pub mod monitor_presentation;
pub(crate) mod mouse_flow;
pub mod onboarding;
pub use execution_picker::{SwitcherExit, run_model_switcher_in_shell};
mod quick_onboarding;
mod xray_inspectors;
pub use quick_onboarding::{
    QuickConnectionChoice, QuickOnboardingInput, QuickOnboardingOutcome,
    run_backend_selection_in_shell, run_execution_confirmation_in_shell, run_quick_onboarding,
    run_quick_onboarding_in_shell,
};
pub mod browser_presentation;
mod child_follow_up;
pub(crate) mod composer_interaction;
pub(crate) mod composer_interaction_render;
mod interactive_history;
pub(crate) mod jobs_dialog;
pub(crate) mod jobs_dialog_render;
pub(crate) mod managed_controls;
pub(crate) mod managed_flow;
#[cfg(test)]
mod managed_progress_tests;
mod onboarding_program;
pub(crate) mod onboarding_render;
mod onboarding_state;
pub(crate) mod page_bridge;
pub(crate) mod page_proposals;
pub(crate) mod palette_flow;
pub(crate) mod pending_submission;
pub(crate) mod pending_submissions;
pub(crate) mod permission_bypass;
pub(crate) mod permission_dialog;
pub(crate) mod permission_dialog_render;
pub(crate) mod permission_present;
pub(crate) mod picker_mouse;
pub(crate) mod picker_render;
pub mod plugin_page_surface;
pub(crate) mod plugin_surface_host;
pub mod plugin_surface_launcher;
pub mod plugin_tui;
mod preset_import;
pub(crate) mod render;
mod resurrection;
mod root_program;
pub(crate) mod runtime;
mod runtime_adapter;
pub(crate) mod session_flow;
pub(crate) mod session_picker;
pub(crate) mod session_picker_render;
mod session_rescan;
pub mod session_search;
pub mod session_search_effect;
pub(crate) mod setup_board;
mod setup_connection_form;
mod setup_device_login;
mod setup_settings_form;
mod setup_steps;
pub use setup_steps::{SetupResult, failure_reason};
mod sidebar_state;
pub(crate) mod skill_flow;
pub(crate) mod skill_picker;
pub(crate) mod skill_picker_render;
pub(crate) mod slash_commands;
pub(crate) mod slash_palette;
pub(crate) mod slash_palette_render;
pub(crate) mod slash_registry;
mod status_report;
pub(crate) mod streaming_configurator;
pub(crate) mod streaming_configurator_render;
pub(crate) mod streaming_source_scenario;
pub(crate) mod telemetry;
#[cfg(test)]
pub(crate) mod tests;
pub(crate) mod text_input_flow;
pub mod theme;
pub mod theme_gallery;
mod thinking_dialog;
pub(crate) mod thinking_dialog_render;
pub(crate) mod thinking_flow;
pub(crate) mod time_format;
pub(crate) mod timeline_dialog;
pub(crate) mod timeline_dialog_render;
pub(crate) mod transcript_resident_window;
#[cfg(test)]
mod transcript_scenarios;
pub(crate) mod transcript_v2_host;
pub(crate) mod working_directory_dialog;
pub(crate) mod working_directory_dialog_render;
mod workspace_review;
pub(crate) mod wt_create_dialog;
pub(crate) mod wt_create_dialog_render;

static BUILD_INFO: std::sync::OnceLock<bcode_build_info::BuildInfo> = std::sync::OnceLock::new();

/// Initialize immutable build information for all TUI entry points.
///
/// # Panics
///
/// Panics if a different build identity was already installed in this process.
pub fn initialize_build_info(build_info: bcode_build_info::BuildInfo) {
    set_build_info(build_info);
}

fn set_build_info(build_info: bcode_build_info::BuildInfo) {
    if let Some(current) = BUILD_INFO.get() {
        assert_eq!(
            current, &build_info,
            "TUI build information changed at runtime"
        );
    } else {
        BUILD_INFO
            .set(build_info)
            .expect("TUI build information initialized more than once");
    }
}

pub(crate) fn build_info() -> bcode_build_info::BuildInfo {
    BUILD_INFO.get().cloned().unwrap_or_else(|| {
        bcode_build_info::BuildInfo::new(
            env!("CARGO_PKG_VERSION"),
            bcode_build_info::BuildMode::Developer,
            bcode_build_info::GitState::Unavailable,
            "00000000",
        )
        .expect("fallback TUI build information")
    })
}

use std::io;
use std::time::{SystemTime, UNIX_EPOCH};

use bcode_session_models::SessionId;
use bmux_terminal::terminal::size;
use bmux_tui::geometry::Rect;
use bmux_tui::terminal::Terminal;
use bmux_tui::terminal_io::TerminalGuard;

fn terminal_area() -> io::Result<Rect> {
    let (width, height) = size()?;
    Ok(Rect::new(0, 0, width, height))
}

const CURSOR_BLINK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

fn markdown_activation_adapter_linkage() {
    let activate: fn(
        &bcode_markdown_render::MarkdownDestination,
    ) -> Result<
        markdown_activation::MarkdownActivation,
        markdown_activation::MarkdownActivationError,
    > = markdown_activation::activate_markdown_destination;
    let copy: fn(&bcode_markdown_render::MarkdownDestination) -> Result<bool, arboard::Error> =
        markdown_activation::copy_markdown_destination;
    let _ = (activate, copy);
}

/// Errors returned by the TUI.
#[derive(Debug, thiserror::Error)]
pub enum TuiError {
    /// Runtime execution failed and terminal restoration also failed.
    #[error("{error}; terminal cleanup failed: {cleanup_error}")]
    RuntimeCleanup {
        /// Original runtime error.
        #[source]
        error: Box<Self>,
        /// Failure restoring terminal protocol ownership.
        cleanup_error: Box<Self>,
    },
    /// Client error.
    #[error("client error: {0}")]
    Client(#[from] bcode_client::ClientError),
    /// Config error.
    #[error("config error: {0}")]
    Config(#[from] bcode_config::ConfigError),
    /// Settings error.
    #[error("settings error: {0}")]
    Settings(#[from] bcode_settings::SettingsError),
    /// JSON error.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    /// BMUX image compositor failure.
    #[error("image compositor error: {0}")]
    ImageCompositor(#[from] bmux_image::tui::TuiImageError),
    /// I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Task join error.
    #[error("task join error: {0}")]
    Join(#[from] tokio::task::JoinError),
    /// Plugin service error.
    #[error("plugin service error {code}: {message}")]
    PluginService { code: String, message: String },
    /// Session storage is unavailable for normal runtime access.
    #[error("session unavailable: {session_id}: {reason}")]
    SessionUnavailable {
        session_id: SessionId,
        reason: String,
    },
    /// Session search result could not become canonical navigation.
    #[error("session search navigation unavailable: {0}")]
    SessionSearchNavigation(String),
    /// Session selection was canceled.
    #[error("session selection canceled")]
    Canceled,
}

async fn run_setup_in_shell(
    terminal_shell: &mut TerminalShell,
    allow_discovery: bool,
    mut connect_provider: Option<&str>,
    launch: Option<TuiLaunchOptions>,
) -> Result<SetupResult, TuiError> {
    use bcode_settings::{SetupContinuation, SetupSectionId};
    let store = bcode_settings::SettingsStore::default();
    record_setup_detection(&store, allow_discovery)?;
    let mut result = SetupResult {
        permission_mode: launch.unwrap_or_default().permission_mode,
        ..SetupResult::default()
    };
    let mut focus = None;
    let mut message = None;
    loop {
        let config = setup_steps::load_config()?;
        let summary = bcode_settings::SetupConfigSummary::from_config(&config);
        let mut shell = onboarding::OnboardingShell::load(&store, &summary)?;
        if launch.is_none() {
            shell.offer_no_start();
        }
        shell.show_selection(&config);
        if let Some(focus) = focus {
            shell.focus_section(focus);
        }
        if let Some(message) = message.take() {
            shell.set_status_message(message);
        }
        let program = Box::pin(run_onboarding_runtime(
            &mut terminal_shell.terminal()?,
            store.clone(),
            shell,
            &config.tui,
            result,
            connect_provider.take(),
        ))
        .await;
        if program.is_err() {
            terminal_shell.block_handoff();
        }
        match program? {
            onboarding_program::SetupExit::Close => return Ok(result),
            onboarding_program::SetupExit::Launch(summary) => {
                if Box::pin(setup_steps::confirm_launch(
                    terminal_shell,
                    &summary,
                    result,
                ))
                .await?
                {
                    result.continuation = SetupContinuation::Launch;
                    return Ok(result);
                }
                focus = Some(SetupSectionId::Launch);
            }
            onboarding_program::SetupExit::Step(section) => {
                message = Box::pin(setup_steps::run(terminal_shell, section, &mut result)).await?;
                focus = Some(section);
            }
        }
    }
}

/// Keep what was detected for the readiness report and the recommendations.
fn record_setup_detection(
    store: &bcode_settings::SettingsStore,
    allow_discovery: bool,
) -> Result<(), TuiError> {
    let config = bcode_config::load_config()?;
    let discovery_enabled = config
        .onboarding
        .credential_discovery_enabled(!allow_discovery, &bcode_config::ProcessConfigEnvironment);
    let detection =
        bcode_settings::detect_setup_environment_with_policy(discovery_enabled, current_time_ms());
    store.save_setup_detection_snapshot(&detection)?;
    let auth_detection = bcode_settings::detect_auth_security_from_config(&config);
    let secure_import_plans =
        bcode_settings::secure_import_plans_from_detection(&detection.entries);
    let secure_story =
        bcode_settings::secure_credential_story_panel(&secure_import_plans, &auth_detection);
    let draft = store.onboarding_draft_setup()?;
    let questionnaire = bcode_settings::deterministic_onboarding_questionnaire(&draft, &detection);
    store.put_control_state(
        "onboarding.questionnaire",
        &serde_json::to_value(&questionnaire)?,
        current_time_ms(),
    )?;
    store.put_control_state(
        "onboarding.secure_credential_story",
        &serde_json::to_value(&secure_story)?,
        current_time_ms(),
    )?;
    let summary = bcode_settings::SetupConfigSummary::from_config(&config);
    let shell = onboarding::OnboardingShell::load(store, &summary)?;
    let recommendations = if discovery_enabled {
        store.setup_recommendations()?
    } else {
        Vec::new()
    };
    let readiness = bcode_settings::setup_readiness_report(shell.sections(), &recommendations);
    store.save_readiness_report(&readiness, current_time_ms())?;
    Ok(())
}

async fn run_onboarding_runtime<W: io::Write>(
    terminal: &mut Terminal<&mut W>,
    store: bcode_settings::SettingsStore,
    shell: onboarding::OnboardingShell,
    tui_config: &bcode_config::TuiConfig,
    result: SetupResult,
    connect_provider: Option<&str>,
) -> Result<onboarding_program::SetupExit, TuiError> {
    let theme = theme::resolve_configured_theme(tui_config, std::path::Path::new("."));
    let mut program = onboarding_program::OnboardingProgram::new(store, shell, &theme, result)?;
    if let Some(provider) = connect_provider {
        program.connect_provider(provider);
    }
    let presenter = onboarding_program::onboarding_presenter(terminal);
    let (runtime, handle) = bmux_tui_runtime::Runtime::new(
        program,
        presenter,
        bmux_tui_runtime::RuntimeConfig::default(),
    );
    if connect_provider.is_some() {
        // A form that opens later starts this polling itself.
        let _ = handle.try_send(onboarding_program::OnboardingMessage::AuthProgress);
    }
    let mut input = bmux_tui_runtime::TerminalInput::start::<onboarding_program::OnboardingProgram>(
        handle,
        onboarding_program::OnboardingMessage::InputFailed,
    );
    let result = Box::pin(runtime.run()).await;
    input.shutdown().await;
    match result {
        Ok(output) => Ok(output.program.into_exit()),
        Err(bmux_tui_runtime::RuntimeError::Program {
            error,
            cleanup_error,
            ..
        }) => Err(runtime_error_with_cleanup(error, cleanup_error)),
        Err(bmux_tui_runtime::RuntimeError::Presenter {
            error,
            cleanup_error,
            ..
        }) => Err(runtime_error_with_cleanup(error, cleanup_error)),
    }
}

/// Convert independent program/presenter errors without discarding terminal restoration failure.
fn runtime_error_with_cleanup<E: Into<TuiError>, C: Into<TuiError>>(
    error: E,
    cleanup_error: Option<C>,
) -> TuiError {
    root_program::runtime_finalization_error(error.into(), cleanup_error.map(Into::into), None)
}

fn terminal_finalization_result<T>(
    result: Result<T, TuiError>,
    cleanup: Result<(), TuiError>,
) -> Result<T, TuiError> {
    match (result, cleanup) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(cleanup_error)) => {
            Err(runtime_error_with_cleanup(error, Some(cleanup_error)))
        }
    }
}

fn current_time_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

/// Return statically bundled plugin registrations enabled through `bcode_bundled_plugins`.
#[must_use]
pub fn static_bundled_plugins() -> Vec<bcode_plugin::StaticBundledPlugin> {
    bcode_bundled_plugins::static_bundled_plugins()
}

/// Load a local plugin host for client-side services from installed plugins and
/// `static_plugins`. Every selected plugin receives explicit activation authority
/// from one owned shared runtime scope, released when the host is dropped.
fn load_local_plugin_host(
    selection: &bcode_plugin::PluginSelection,
    static_plugins: &[bcode_plugin::StaticBundledPlugin],
) -> Result<bcode_plugin::PluginHost, bcode_plugin::PluginLoadError> {
    bcode_plugin_config::load_plugin_host(
        selection,
        bcode_plugin::discover_plugins()?,
        static_plugins,
        std::collections::BTreeMap::new(),
    )
}

/// The local plugin runtime behind standalone plugin launchers (eval, metrics,
/// plugin surfaces): every installed plugin and `static_plugins`, each
/// with explicit activation authority from one owned shared runtime scope.
fn load_launcher_runtime(
    static_plugins: &[bcode_plugin::StaticBundledPlugin],
) -> Result<bcode_plugin::PluginRuntimeHost, TuiError> {
    bcode_plugin_config::load_plugin_runtime_host(
        &bcode_plugin::PluginSelection::all_enabled(),
        bcode_plugin::discover_plugins().map_err(|error| launcher_load_error(&error))?,
        static_plugins,
        std::collections::BTreeMap::new(),
    )
    .map_err(|error| launcher_load_error(&error))
}

fn launcher_load_error(error: &bcode_plugin::PluginLoadError) -> TuiError {
    TuiError::PluginService {
        code: "plugin_runtime_load_failed".to_owned(),
        message: error.to_string(),
    }
}

#[cfg(test)]
mod local_plugin_host_tests;

#[cfg(any(
    feature = "static-bundled-code-review-plugin",
    feature = "static-bundled-filesystem-plugin",
    feature = "static-bundled-plugins"
))]
fn bundled_interaction_adapters(
    platform_id: &str,
) -> Vec<bcode_plugin_sdk::interaction::PluginInteractionAdapterCapability> {
    bcode_bundled_plugins::interaction_adapters(platform_id)
}

#[cfg(not(any(
    feature = "static-bundled-code-review-plugin",
    feature = "static-bundled-filesystem-plugin",
    feature = "static-bundled-plugins"
)))]
const fn bundled_interaction_adapters(
    _platform_id: &str,
) -> Vec<bcode_plugin_sdk::interaction::PluginInteractionAdapterCapability> {
    Vec::new()
}

#[cfg(any(
    feature = "static-bundled-code-review-plugin",
    feature = "static-bundled-filesystem-plugin",
    feature = "static-bundled-plugins"
))]
fn bundled_interaction_adapter(
    producer_id: &str,
    schema: &str,
    schema_version: u32,
    platform_id: &str,
) -> Option<bcode_plugin_sdk::interaction::PluginInteractionAdapterCapability> {
    bcode_bundled_plugins::interaction_adapter(producer_id, schema, schema_version, platform_id)
}

/// Open a plugin-owned surface full screen on startup, without first running the main UI.
///
/// `eval-run-viewer` reads only the `run` option and `metrics-dashboard` only `metrics_path`;
/// `eval-run-picker` ignores all options.
///
/// # Errors
///
/// Returns I/O or plugin service errors, including a missing or relative `repo_path` and a
/// surface kind that no plugin, or more than one, declares.
#[allow(clippy::future_not_send)]
pub async fn run_plugin_surface(
    surface_kind: String,
    repo_path: Option<std::path::PathBuf>,
    options: std::collections::BTreeMap<String, String>,
) -> Result<(), TuiError> {
    let repo = resolved_surface_repo_path(&surface_kind, repo_path)?;
    if surface_kind == "eval-run-picker" {
        return run_eval_viewer_picker(repo).await;
    }
    if surface_kind == "eval-run-viewer" {
        return run_eval_viewer(repo, options.get("run").map(std::path::PathBuf::from)).await;
    }
    if surface_kind == "metrics-dashboard" {
        return run_metrics_dashboard(
            repo,
            options.get("metrics_path").map(std::path::PathBuf::from),
        )
        .await;
    }
    // Any other registered plugin surface runs through the generic standalone launcher.
    let mut shell = TerminalShell::enter()?;
    let result = Box::pin(shell.run_plugin_surface(surface_kind, Some(repo), options)).await;
    shell.finish_with_result(result)
}

/// Require an absolute startup-surface repository path.
///
/// Callers resolve "current directory" against their own working directory before reaching this
/// boundary. Accepting a relative path here would silently re-resolve it against whichever process
/// later consumes it, so an unresolved path is treated as a contract violation.
fn resolved_surface_repo_path(
    surface_kind: &str,
    repo_path: Option<std::path::PathBuf>,
) -> Result<std::path::PathBuf, TuiError> {
    match repo_path {
        Some(path) if path.is_absolute() => Ok(path),
        Some(path) => Err(TuiError::PluginService {
            code: "unresolved_surface_repo_path".to_owned(),
            message: format!(
                "plugin surface `{surface_kind}` requires an absolute repository path, but received `{}`",
                path.display()
            ),
        }),
        None => Err(TuiError::PluginService {
            code: "missing_surface_repo_path".to_owned(),
            message: format!("plugin surface `{surface_kind}` requires a repository path"),
        }),
    }
}

/// Launch-scoped defaults for the turns admitted by this TUI.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TuiLaunchOptions {
    /// Permission authorization behavior for admitted turns, until the session reports its own.
    pub permission_mode: bcode_session_models::TurnPermissionMode,
    /// Tool availability for admitted turns.
    pub tool_policy: bcode_session_models::TurnToolPolicy,
}

impl TuiLaunchOptions {
    /// Build portable execution options for one admitted turn.
    #[must_use]
    pub fn turn_execution_options(self) -> bcode_session_models::TurnExecutionOptions {
        bcode_session_models::TurnExecutionOptions {
            permission_mode: self.permission_mode,
            tools: self.tool_policy,
            ..bcode_session_models::TurnExecutionOptions::default()
        }
    }

    /// [`Self::turn_execution_options`] for a turn sent to a session running in
    /// `permission_mode` (the session's runtime mode, which `--yolo` only starts in bypass).
    #[must_use]
    pub fn session_turn_execution_options(
        self,
        permission_mode: bcode_session_models::TurnPermissionMode,
    ) -> bcode_session_models::TurnExecutionOptions {
        bcode_session_models::TurnExecutionOptions {
            permission_mode,
            ..self.turn_execution_options()
        }
    }
}

/// Run the terminal user interface.
///
/// # Errors
///
/// Returns I/O errors from terminal setup, event polling, drawing, or Bcode
/// client operations.
///
/// # Panics
///
/// Panics if a different build identity was already installed in this process.
#[allow(clippy::future_not_send)]
pub async fn run(
    session_id: Option<SessionId>,
    build_info: bcode_build_info::BuildInfo,
) -> Result<(), TuiError> {
    markdown_activation_adapter_linkage();
    Box::pin(run_with_static_bundled_and_options(
        session_id,
        &static_bundled_plugins(),
        build_info,
        TuiLaunchOptions::default(),
    ))
    .await
}

/// Run the terminal user interface with caller-provided static bundled plugins.
///
/// # Errors
///
/// Returns I/O errors from terminal setup, event polling, drawing, or Bcode
/// client/plugin operations.
///
/// # Panics
///
/// Panics if a different build identity was already installed in this process.
#[allow(clippy::future_not_send)]
pub async fn run_with_static_bundled(
    session_id: Option<SessionId>,
    static_plugins: &[bcode_plugin::StaticBundledPlugin],
    build_info: bcode_build_info::BuildInfo,
) -> Result<(), TuiError> {
    Box::pin(run_with_static_bundled_and_options(
        session_id,
        static_plugins,
        build_info,
        TuiLaunchOptions::default(),
    ))
    .await
}

/// Run the terminal user interface with static plugins and launch-scoped turn defaults.
///
/// # Errors
///
/// Returns I/O errors from terminal setup, event polling, drawing, or Bcode client/plugin
/// operations.
///
/// # Panics
///
/// Panics if a different build identity was already installed in this process.
#[allow(clippy::future_not_send)]
pub async fn run_with_static_bundled_and_options(
    session_id: Option<SessionId>,
    static_plugins: &[bcode_plugin::StaticBundledPlugin],
    build_info: bcode_build_info::BuildInfo,
    launch_options: TuiLaunchOptions,
) -> Result<(), TuiError> {
    set_build_info(build_info);
    let mut shell = TerminalShell::enter()?;
    let result = shell
        .run_chat(session_id, static_plugins, launch_options)
        .await;
    terminal_finalization_result(result, shell.finish())
}

/// Run the eval run picker TUI.
///
/// # Errors
///
/// Returns I/O or plugin service errors.
#[allow(clippy::future_not_send)]
pub async fn run_eval_viewer_picker(repo_path: std::path::PathBuf) -> Result<(), TuiError> {
    let stdout = io::stdout();
    let mut guard = TerminalGuard::enter(stdout)?;
    let result = {
        let mut terminal = Terminal::new(
            guard.writer_mut().ok_or_else(|| {
                std::io::Error::other("terminal guard writer unavailable after entering terminal")
            })?,
            terminal_area()?,
        );
        Box::pin(eval_launcher::run_picker(&mut terminal, repo_path)).await
    };
    terminal_finalization_result(result, guard.leave().map(|_| ()).map_err(Into::into))
}

/// Run the persisted metrics dashboard TUI.
///
/// When `metrics_path` is `None`, reads the `metrics` directory in the Bcode state directory.
///
/// # Errors
///
/// Returns I/O or plugin service errors.
#[allow(clippy::future_not_send)]
pub async fn run_metrics_dashboard(
    repo_path: std::path::PathBuf,
    metrics_path: Option<std::path::PathBuf>,
) -> Result<(), TuiError> {
    let stdout = io::stdout();
    let mut guard = TerminalGuard::enter(stdout)?;
    let result = {
        let mut terminal = Terminal::new(
            guard.writer_mut().ok_or_else(|| {
                std::io::Error::other("terminal guard writer unavailable after entering terminal")
            })?,
            terminal_area()?,
        );
        Box::pin(metrics_launcher::run_dashboard(
            &mut terminal,
            repo_path,
            metrics_path,
        ))
        .await
    };
    terminal_finalization_result(result, guard.leave().map(|_| ()).map_err(Into::into))
}

/// Run the eval run viewer TUI for an optional run path.
///
/// When `run` is `None`, the picker is opened instead.
///
/// # Errors
///
/// Returns I/O or plugin service errors.
#[allow(clippy::future_not_send)]
pub async fn run_eval_viewer(
    repo_path: std::path::PathBuf,
    run: Option<std::path::PathBuf>,
) -> Result<(), TuiError> {
    let stdout = io::stdout();
    let mut guard = TerminalGuard::enter(stdout)?;
    let result = {
        let mut terminal = Terminal::new(
            guard.writer_mut().ok_or_else(|| {
                std::io::Error::other("terminal guard writer unavailable after entering terminal")
            })?,
            terminal_area()?,
        );
        Box::pin(eval_launcher::run_viewer(&mut terminal, repo_path, run)).await
    };
    terminal_finalization_result(result, guard.leave().map(|_| ()).map_err(Into::into))
}

#[cfg(test)]
mod runtime_cleanup_error_tests {
    use super::{TuiError, runtime_error_with_cleanup, terminal_finalization_result};

    #[test]
    fn outer_terminal_finalization_preserves_both_failures() {
        let error = terminal_finalization_result::<()>(
            Err(TuiError::PluginService {
                code: "screen".into(),
                message: "screen failed".into(),
            }),
            Err(std::io::Error::other("outer restore failed").into()),
        )
        .unwrap_err();
        let diagnostic = error.to_string();
        assert!(diagnostic.contains("screen failed"));
        assert!(diagnostic.contains("outer restore failed"));
    }

    #[test]
    fn outer_terminal_finalization_reports_cleanup_after_success() {
        let result = terminal_finalization_result(
            Ok(42),
            Err(std::io::Error::other("outer restore failed").into()),
        );
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("outer restore failed")
        );
        assert_eq!(terminal_finalization_result(Ok(42), Ok(())).unwrap(), 42);
    }

    #[test]
    fn program_error_and_distinct_presenter_cleanup_error_both_survive_conversion() {
        let error = runtime_error_with_cleanup(
            TuiError::PluginService {
                code: "test_program".into(),
                message: "program failed".into(),
            },
            Some(std::io::Error::other("restore failed")),
        );
        let diagnostic = error.to_string();
        assert!(diagnostic.contains("plugin service error test_program: program failed"));
        assert!(diagnostic.contains("terminal cleanup also failed: I/O error: restore failed"));
        let TuiError::Io(carrier) = error else {
            panic!("combined diagnostic carrier")
        };
        let primary = std::error::Error::source(carrier.get_ref().unwrap()).unwrap();
        assert!(
            matches!(primary.downcast_ref::<TuiError>(), Some(TuiError::PluginService { code, .. }) if code == "test_program")
        );
    }

    #[test]
    fn presenter_failure_retains_additional_cleanup_failure() {
        let diagnostic = runtime_error_with_cleanup(
            std::io::Error::other("present failed"),
            Some(std::io::Error::other("restore failed")),
        )
        .to_string();
        assert!(diagnostic.contains("present failed"));
        assert!(diagnostic.contains("terminal cleanup also failed: I/O error: restore failed"));
    }

    #[test]
    fn absent_cleanup_preserves_original_program_and_presenter_error_types() {
        let program = runtime_error_with_cleanup(
            TuiError::PluginService {
                code: "test_program".into(),
                message: "program failed".into(),
            },
            None::<std::io::Error>,
        );
        assert!(matches!(program, TuiError::PluginService { code, .. } if code == "test_program"));
        let presenter = runtime_error_with_cleanup(
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "present failed"),
            None::<std::io::Error>,
        );
        assert!(
            matches!(presenter, TuiError::Io(error) if error.kind() == std::io::ErrorKind::BrokenPipe)
        );
    }
}
