//! Runtime-owned first-run onboarding screen.

use std::io::Write;

use bmux_keyboard::KeyCode;
use bmux_tui::damage::Damage;
use bmux_tui::event::Event;
use bmux_tui::terminal::Terminal;
use bmux_tui_runtime::{Invalidation, Lifecycle, PresentReport, Program, RuntimeEvent, Update};

use super::setup_steps::{LaunchSummary, SetupResult, failure_reason, launch_summary};
use super::{TuiError, current_time_ms, onboarding, onboarding_render};
use bcode_settings::SetupSectionId;

/// Why the setup screen gave up the terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupExit {
    /// The user left the setup.
    Close,
    /// Run the step that has its own screen, then come back.
    Step(SetupSectionId),
    /// The setup was checked; confirm it and start.
    Launch(LaunchSummary),
}

/// Runtime-owned onboarding messages.
pub enum OnboardingMessage {
    /// Poll background authentication progress without blocking input.
    AuthProgress,
    LaunchValidated {
        generation: u64,
        result: Result<LaunchSummary, String>,
    },
    ModelsDiscovered {
        generation: u64,
        result: Result<Box<super::setup_settings_form::SetupSettingsForm>, String>,
    },
    InputFailed(std::io::Error),
}

/// Serialized onboarding state owned by the BMUX runtime.
pub struct OnboardingProgram {
    keymap: super::keymap::BmuxKeyMap,
    store: bcode_settings::SettingsStore,
    shell: onboarding::OnboardingShell,
    health: bcode_settings::SettingsDbHealth,
    theme: super::theme::PresentedTheme,
    /// Where the steps were painted last, for the pointer.
    steps: onboarding_render::StepArea,
    choices: SetupResult,
    values: onboarding_render::StepValues,
    exit: SetupExit,
    launch_generation: u64,
    model_discovery_requested: bool,
    launch_pending: bool,
    connection_form: Option<super::setup_connection_form::ConnectionForm>,
    settings_form: Option<super::setup_settings_form::SetupSettingsForm>,
}

impl OnboardingProgram {
    /// Create onboarding state with the choices made so far.
    pub fn new(
        store: bcode_settings::SettingsStore,
        shell: onboarding::OnboardingShell,
        theme: &super::theme::PresentedTheme,
        choices: SetupResult,
    ) -> Result<Self, TuiError> {
        let health = store.health();
        let config = super::setup_steps::load_config()?;
        Ok(Self {
            keymap: super::keymap::BmuxKeyMap::from_config(&config.tui),
            store,
            shell,
            health,
            theme: *theme,
            steps: onboarding_render::StepArea::default(),
            values: onboarding_render::step_values(&config, choices),
            choices,
            exit: SetupExit::Close,
            launch_generation: 0,
            launch_pending: false,
            model_discovery_requested: false,
            connection_form: None,
            settings_form: None,
        })
    }

    /// Why the screen ended.
    #[must_use]
    pub fn into_exit(self) -> SetupExit {
        self.exit
    }

    /// Open the connection form at `provider`.
    pub fn connect_provider(&mut self, provider: &str) {
        let mut form = super::setup_connection_form::ConnectionForm::new();
        form.choose_provider(provider);
        self.connection_form = Some(form);
    }

    /// Show what the configuration says now, after a form changed it.
    fn refresh_values(&mut self) {
        match super::setup_steps::load_config() {
            Ok(config) => {
                self.values = onboarding_render::step_values(&config, self.choices);
                self.shell.show_selection(&config);
            }
            Err(error) => self.shell.set_status_message(failure_reason(&error)),
        }
    }

    /// Return to the steps after the connection form, and go on with the model.
    fn finish_connection(&mut self, connected: Option<String>) {
        self.connection_form = None;
        self.refresh_values();
        if let Some(profile) = connected {
            self.shell
                .set_status_message(format!("Account {profile} is connected. Choose a model."));
            self.shell.focus_section(SetupSectionId::Models);
        }
    }

    fn auth_progress_command() -> bmux_tui_runtime::Command<OnboardingMessage> {
        bmux_tui_runtime::Command::concurrent(async {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            Some(OnboardingMessage::AuthProgress)
        })
    }

    fn open_settings(&mut self, key: KeyCode) {
        let path = bcode_config::default_config_dir().join("bcode.toml");
        self.settings_form = match key {
            KeyCode::Char('A') => bcode_config::load_config().ok().map(|config| {
                super::setup_settings_form::SetupSettingsForm::accounts(&path, config.clone())
                    .with_selection_snapshot(config)
            }),
            KeyCode::Char('N') => {
                Some(super::setup_settings_form::SetupSettingsForm::create_context(&path))
            }
            KeyCode::Char('o') => {
                if let Ok(config) = bcode_config::load_config() {
                    Some(super::setup_settings_form::SetupSettingsForm::contexts(
                        &path, &config,
                    ))
                } else {
                    self.shell.set_status_message(
                        "Cannot load context definitions. Review Settings.".to_owned(),
                    );
                    None
                }
            }
            _ => Some(super::setup_settings_form::SetupSettingsForm::new(
                &path,
                "model/profile",
            )),
        };
    }

    fn complete_model_discovery(
        &mut self,
        generation: u64,
        result: Result<Box<super::setup_settings_form::SetupSettingsForm>, String>,
    ) -> Update<OnboardingMessage> {
        if generation == self.launch_generation && self.model_discovery_requested {
            self.model_discovery_requested = false;
            match result {
                Ok(form) => self.settings_form = Some(*form),
                Err(message) => self.shell.set_status_message(message),
            }
        }
        Update {
            invalidation: Invalidation::Redraw,
            ..Update::none()
        }
    }

    fn pending_commands(
        &self,
        previous: u64,
        had_connection: bool,
    ) -> Vec<bmux_tui_runtime::Command<OnboardingMessage>> {
        if self.model_discovery_requested && previous != self.launch_generation {
            let generation = self.launch_generation;
            vec![bmux_tui_runtime::Command::concurrent(async move {
                Some(OnboardingMessage::ModelsDiscovered {
                    generation,
                    result: discover_setup_models().await.map(Box::new),
                })
            })]
        } else if self.launch_pending && previous != self.launch_generation {
            vec![launch_validation_command(self.launch_generation)]
        } else if !had_connection && self.connection_form.is_some() {
            vec![Self::auth_progress_command()]
        } else {
            Vec::new()
        }
    }

    fn start_model_discovery(&mut self, code: KeyCode) -> bool {
        self.model_discovery_requested = false;
        self.launch_generation = self.launch_generation.wrapping_add(1);
        if code != KeyCode::Char('M') {
            return false;
        }
        self.model_discovery_requested = true;
        self.shell.set_status_message(
            "Discovering models for the context's account… Cancel stops discovery.".to_owned(),
        );
        true
    }

    fn update_form(&mut self, terminal_event: Option<&Event>) -> Option<Update<OnboardingMessage>> {
        if let Some(terminal_event) = terminal_event
            && !matches!(terminal_event, Event::Resize(_))
            && let Some(form) = &mut self.connection_form
        {
            if form.handle_event_with_keymap(terminal_event, &self.keymap) {
                let connected = form.completion().map(|(_, profile)| profile);
                self.finish_connection(connected);
            }
            return Some(Update {
                invalidation: Invalidation::Redraw,
                ..Update::none()
            });
        }
        if let Some(terminal_event) = terminal_event
            && !matches!(terminal_event, Event::Resize(_))
            && let Some(form) = &mut self.settings_form
        {
            use super::setup_settings_form::SettingsFormOutcome;
            let mut lifecycle = Lifecycle::Continue;
            match form.handle_event_with_keymap(terminal_event, &self.keymap) {
                SettingsFormOutcome::Continue => {}
                SettingsFormOutcome::Close => {
                    self.settings_form = None;
                    self.refresh_values();
                }
                SettingsFormOutcome::AnotherModel => {
                    self.settings_form = None;
                    match self.run_step(SetupSectionId::Models) {
                        Ok(next) => lifecycle = next,
                        Err(error) => self.shell.set_status_message(failure_reason(&error)),
                    }
                }
            }
            return Some(Update {
                lifecycle,
                invalidation: Invalidation::Redraw,
                ..Update::none()
            });
        }
        None
    }

    /// The key of the focused step for Enter; any other key stands for itself.
    fn selected_section_key(&self, code: KeyCode) -> KeyCode {
        if code != KeyCode::Enter {
            return code;
        }
        match self.shell.focused_section() {
            SetupSectionId::Providers => KeyCode::Char('p'),
            SetupSectionId::Models => KeyCode::Char('m'),
            SetupSectionId::Permissions => KeyCode::Char('r'),
            SetupSectionId::Theme => KeyCode::Char('t'),
            SetupSectionId::Imports => KeyCode::Char('i'),
            _ => KeyCode::Char('l'),
        }
    }

    /// Offer the model profiles of the configuration, or else every model. The form leads to every
    /// model too. A selected profile wins over that choice, and then the refusal says where it is.
    fn choose_model(&mut self) -> Result<Lifecycle, TuiError> {
        if let Ok(config) = bcode_config::load_config()
            && !config.model.profiles.is_empty()
        {
            self.shell.focus_section(SetupSectionId::Models);
            self.settings_form = Some(super::setup_settings_form::SetupSettingsForm::models(
                &bcode_config::default_config_dir().join("bcode.toml"),
                &config,
            ));
            return Ok(Lifecycle::Continue);
        }
        self.run_step(SetupSectionId::Models)
    }

    fn run_step(&mut self, section: SetupSectionId) -> Result<Lifecycle, TuiError> {
        self.shell.focus_section(section);
        self.shell.persist_focus(&self.store, current_time_ms())?;
        self.exit = SetupExit::Step(section);
        Ok(Lifecycle::Exit)
    }

    fn handle_key(&mut self, code: KeyCode) -> Result<Lifecycle, TuiError> {
        if self.launch_pending {
            if code != KeyCode::Escape {
                return Ok(Lifecycle::Continue);
            }
            self.launch_pending = false;
            self.launch_generation = self.launch_generation.wrapping_add(1);
            self.shell
                .set_status_message("The check was stopped. Nothing was started.".to_owned());
            return Ok(Lifecycle::Continue);
        }
        if self.start_model_discovery(code) {
            return Ok(Lifecycle::Continue);
        }
        match self.selected_section_key(code) {
            code @ KeyCode::Char('A' | 'N' | 'o' | 'x') => self.open_settings(code),
            KeyCode::Char('p') => {
                self.shell.focus_section(SetupSectionId::Providers);
                self.connection_form = Some(super::setup_connection_form::ConnectionForm::new());
            }
            KeyCode::Char('m') => return self.choose_model(),
            KeyCode::Char('r') if !self.shell.offers(SetupSectionId::Permissions) => {}
            KeyCode::Char('l') if !self.shell.offers(SetupSectionId::Launch) => {}
            KeyCode::Char('r') => return self.run_step(SetupSectionId::Permissions),
            KeyCode::Char('t') => return self.run_step(SetupSectionId::Theme),
            KeyCode::Char('i') => return self.run_step(SetupSectionId::Imports),
            KeyCode::Char('l') => {
                self.shell.focus_section(SetupSectionId::Launch);
                return Ok(self.finish_launch_selection(inspect_launch_selection()));
            }
            KeyCode::Char('s') if self.shell.focused_section() != SetupSectionId::Launch => {
                self.shell
                    .skip_focused_section(&self.store, current_time_ms())?;
                self.shell.focus_next();
            }
            KeyCode::Escape | KeyCode::Char('q') => return Ok(Lifecycle::Exit),
            KeyCode::Right | KeyCode::Down | KeyCode::Char('j') => self.shell.focus_next(),
            KeyCode::Left | KeyCode::Up | KeyCode::Char('k') => self.shell.focus_previous(),
            _ => {}
        }
        Ok(Lifecycle::Continue)
    }

    fn complete_launch_validation(
        &mut self,
        generation: u64,
        result: Result<LaunchSummary, String>,
    ) -> Update<OnboardingMessage> {
        if !self.launch_pending || generation != self.launch_generation {
            return Update::none();
        }
        self.launch_pending = false;
        let lifecycle = match result {
            Ok(summary) => {
                self.exit = SetupExit::Launch(summary);
                Lifecycle::Exit
            }
            Err(reason) => {
                self.shell
                    .set_status_message(format!("Not ready: {reason} Choose Start to try again."));
                Lifecycle::Continue
            }
        };
        Update {
            invalidation: Invalidation::Redraw,
            lifecycle,
            ..Update::none()
        }
    }

    fn finish_launch_selection(&mut self, selection: Result<LaunchSelection, String>) -> Lifecycle {
        if let Err(message) = selection {
            self.shell.set_status_message(message);
            return Lifecycle::Continue;
        }
        self.launch_pending = true;
        self.launch_generation = self.launch_generation.wrapping_add(1);
        self.shell.set_status_message(
            "Checking the provider and the model… Cancel stops this.".to_owned(),
        );
        Lifecycle::Continue
    }
}

async fn discover_setup_models() -> Result<super::setup_settings_form::SetupSettingsForm, String> {
    let (snapshot, discovery, client) = tokio::task::spawn_blocking(|| {
        let snapshot = bcode_config::load_config().map_err(|_| "Cannot load configuration".to_owned())?;
        let discovery = bcode_config::contexts::prepare_model_discovery(&snapshot, None)
            .map_err(|_| "Select a context and account before discovering models. Ambiguous accounts are not chosen automatically.".to_owned())?;
        let selection = discovery.config.resolved_model_selection();
        let auth = bcode_provider_auth::try_resolve_provider_request_context(bcode_provider_auth::ProviderRequestContextResolution {
            config: &discovery.config, selection,
        }).map_err(|_| "Account is unavailable".to_owned())?;
        let runtime = bcode_ipc::ClientRuntimeContext {
            effective_config_toml: Some(Box::new(bcode_config::encode_effective_config(&discovery.config).map_err(|_| "Cannot encode discovery context".to_owned())?)),
            selected_provider_plugin_id: Some(discovery.provider_plugin_id.clone()), provider_context: auth,
            ..Default::default()
        };
        let client = bcode_client::BcodeClient::new(bcode_ipc::default_endpoint())
            .with_daemon_availability(bcode_client::DaemonAvailability::AutoStart)
            .with_runtime_context(Some(runtime));
        Ok::<_, String>((snapshot, discovery, client))
    }).await.map_err(|_| "Could not prepare model discovery".to_owned())??;
    let models = client
        .session_model_list(Some(discovery.provider_plugin_id.clone()))
        .await
        .map_err(|_| "Model discovery failed. Check Connections and retry.".to_owned())?;
    let current = tokio::task::spawn_blocking(bcode_config::load_config)
        .await
        .map_err(|_| "Cannot recheck discovery configuration".to_owned())?
        .map_err(|_| "Configuration changed or became unavailable during discovery".to_owned())?;
    if current != snapshot {
        return Err(
            "Configuration changed during discovery. Review the context and retry.".to_owned(),
        );
    }
    Ok(
        super::setup_settings_form::SetupSettingsForm::discovered_models(
            &bcode_config::default_config_dir().join("bcode.toml"),
            Some(discovery.context),
            discovery.provider_plugin_id,
            discovery.account,
            models,
        )
        .with_selection_snapshot(snapshot),
    )
}

fn launch_validation_command(generation: u64) -> bmux_tui_runtime::Command<OnboardingMessage> {
    bmux_tui_runtime::Command::concurrent(async move {
        let result = validate_launch_provider().await;
        Some(OnboardingMessage::LaunchValidated { generation, result })
    })
}

/// What a start would use now.
#[derive(Debug, Clone, PartialEq)]
struct LaunchSelection {
    config: bcode_config::BcodeConfig,
    selection: bcode_config::ResolvedModelSelection,
}

async fn validate_launch_provider() -> Result<LaunchSummary, String> {
    let inspect = || async {
        tokio::task::spawn_blocking(inspect_launch_selection)
            .await
            .map_err(|error| failure_reason(&error))?
    };
    let launch = inspect().await?;
    if !launch.is_native() {
        check_provider(&launch.selection).await?;
    }
    if inspect().await? != launch {
        return Err("The model or account changed during the check.".to_owned());
    }
    tokio::task::spawn_blocking(move || launch_summary(&launch.config, &launch.selection))
        .await
        .map_err(|error| failure_reason(&error))?
        .map_err(|error| failure_reason(&error))
}

/// Ask the provider whether its configuration is complete and whether it lists the model.
async fn check_provider(selection: &bcode_config::ResolvedModelSelection) -> Result<(), String> {
    let (Some(provider), Some(model)) = (
        selection.provider_plugin_id.clone(),
        selection.model_id.as_deref(),
    ) else {
        return Err("Choose a provider and a model.".to_owned());
    };
    let client = tokio::task::spawn_blocking(bcode_client::BcodeClient::default_endpoint)
        .await
        .map_err(|error| failure_reason(&error))?;
    let validation = client
        .validate_provider_config(provider.clone())
        .await
        .map_err(|error| failure_reason(&error))?;
    if !validation.valid {
        return Err(validation.message.as_ref().map_or_else(
            || "The provider refuses this configuration without a reason.".to_owned(),
            |message| failure_reason(message),
        ));
    }
    if client
        .model_available_for_setup(provider, model)
        .await
        .map_err(|error| failure_reason(&error))?
    {
        Ok(())
    } else {
        Err(format!(
            "The provider does not list the model {model}. Choose another one."
        ))
    }
}

impl LaunchSelection {
    /// Whether a native tool runs the model, which checks its own account when it starts.
    const fn is_native(&self) -> bool {
        matches!(
            &self.config.execution.default_selection,
            Some(bcode_config::ExecutionPreference {
                route: bcode_model::execution::ExecutionRoute::ManagedHarness { .. },
                ..
            })
        )
    }
}

fn inspect_launch_selection() -> Result<LaunchSelection, String> {
    let config = bcode_config::load_config().map_err(|error| failure_reason(&error))?;
    let mut selection = config.resolved_model_selection();
    if let Some(preference) = &config.execution.default_selection
        && let bcode_model::execution::ExecutionRoute::ModelProvider { provider_plugin_id } =
            &preference.route
    {
        selection.provider_plugin_id = Some(provider_plugin_id.clone());
        selection.model_id = Some(preference.model_id.clone());
    }
    let launch = LaunchSelection { config, selection };
    if launch.is_native() {
        return Ok(launch);
    }
    if launch.selection.provider_plugin_id.is_none() || launch.selection.model_id.is_none() {
        return Err("Connect an account and choose a model before the start.".to_owned());
    }
    launch
        .selection
        .validate_selection()
        .map_err(|error| error.to_string())?;
    bcode_provider_auth::inspect_auth_selection(
        &bcode_provider_auth::ProviderRequestContextResolution {
            config: &launch.config,
            selection: launch.selection.clone(),
        },
    )
    .map_err(|error| format!("The account cannot be used: {}", failure_reason(&error)))?;
    Ok(launch)
}

impl Program for OnboardingProgram {
    type Message = OnboardingMessage;
    type Error = TuiError;

    fn update(
        &mut self,
        event: RuntimeEvent<Self::Message>,
    ) -> Result<Update<Self::Message>, Self::Error> {
        if let RuntimeEvent::Message(OnboardingMessage::ModelsDiscovered { generation, result }) =
            event
        {
            return Ok(self.complete_model_discovery(generation, result));
        }
        if let RuntimeEvent::Message(OnboardingMessage::LaunchValidated { generation, result }) =
            event
        {
            return Ok(self.complete_launch_validation(generation, result));
        }
        let previous_launch_generation = self.launch_generation;
        if matches!(
            event,
            RuntimeEvent::Message(OnboardingMessage::AuthProgress)
        ) {
            let connected = self
                .connection_form
                .as_mut()
                .and_then(super::setup_connection_form::ConnectionForm::completion);
            if let Some((_, profile)) = connected {
                self.finish_connection(Some(profile));
            }
            return Ok(Update {
                invalidation: Invalidation::Redraw,
                commands: if self.connection_form.is_some() {
                    vec![Self::auth_progress_command()]
                } else {
                    Vec::new()
                },
                ..Update::none()
            });
        }
        let had_connection = self.connection_form.is_some();
        let terminal_event = if let RuntimeEvent::Terminal(ref event) = event {
            Some(event)
        } else {
            None
        };
        if let Some(update) = self.update_form(terminal_event) {
            return Ok(update);
        }
        let mut lifecycle = Lifecycle::Continue;
        let invalidation = match event {
            RuntimeEvent::Terminal(Event::Resize(_)) => {
                // The next frame measures the steps again.
                self.steps = onboarding_render::StepArea::default();
                Invalidation::Redraw
            }
            RuntimeEvent::Terminal(Event::Key(key)) => {
                let code = match self.keymap.action("onboarding", key) {
                    Some("tui.control.submit") => Some(KeyCode::Enter),
                    Some("tui.control.cancel") => Some(KeyCode::Escape),
                    Some("tui.control.down" | "tui.control.right") => Some(KeyCode::Down),
                    Some("tui.control.up" | "tui.control.left") => Some(KeyCode::Up),
                    Some(id) => onboarding_native_action(id),
                    None => None,
                };
                if let Some(code) = code {
                    lifecycle = self.handle_key(code)?;
                }
                Invalidation::Redraw
            }
            RuntimeEvent::Terminal(Event::Mouse(mouse)) => {
                if matches!(
                    mouse.kind,
                    bmux_tui::event::MouseEventKind::Up(bmux_tui::event::MouseButton::Left)
                ) && let Some(index) = self.steps.step_at(mouse.position)
                {
                    self.shell.focus_section_index(index);
                }
                Invalidation::Redraw
            }
            RuntimeEvent::Terminal(
                Event::Paste(_) | Event::Focus(_) | Event::Tick | Event::User(_),
            )
            | RuntimeEvent::Timer(_)
            | RuntimeEvent::Message(
                OnboardingMessage::ModelsDiscovered { .. }
                | OnboardingMessage::LaunchValidated { .. },
            ) => Invalidation::None,
            RuntimeEvent::Message(OnboardingMessage::AuthProgress) => Invalidation::Redraw,
            RuntimeEvent::Message(OnboardingMessage::InputFailed(error)) => {
                return Err(error.into());
            }
        };
        self.health = self.store.health();
        Ok(Update {
            commands: self.pending_commands(previous_launch_generation, had_connection),
            invalidation,
            lifecycle,
            ..Update::none()
        })
    }
}

fn onboarding_native_action(id: &str) -> Option<KeyCode> {
    let character = match id {
        "tui.onboarding.provider" => 'p',
        "tui.onboarding.model" => 'm',
        "tui.onboarding.permissions" => 'r',
        "tui.onboarding.theme" => 't',
        "tui.onboarding.import" => 'i',
        "tui.onboarding.apply" => 'x',
        "tui.onboarding.skip" => 's',
        "tui.onboarding.launch" => 'l',
        "tui.onboarding.accounts" => 'A',
        "tui.onboarding.newContext" => 'N',
        "tui.onboarding.contexts" => 'o',
        "tui.onboarding.discover" => 'M',
        _ => return None,
    };
    Some(KeyCode::Char(character))
}

/// Onboarding frame callback, independent of each invocation's borrow lifetimes.
pub type OnboardingFrame<W> = for<'program, 'terminal> fn(
    &'program mut OnboardingProgram,
    &'terminal mut Terminal<W>,
) -> Result<PresentReport, std::io::Error>;

/// Compose onboarding's frame policy with BMUX's standard terminal lifecycle.
#[must_use]
pub fn onboarding_presenter<W: Write>(
    terminal: &mut Terminal<W>,
) -> bmux_tui_runtime::terminal_presenter::BorrowedTerminalPresenter<'_, W, OnboardingFrame<W>> {
    bmux_tui_runtime::terminal_presenter::BorrowedTerminalPresenter::new(
        terminal,
        present_onboarding_frame::<W> as OnboardingFrame<W>,
    )
}

fn present_onboarding_frame<W: Write>(
    program: &mut OnboardingProgram,
    terminal: &mut Terminal<W>,
) -> Result<PresentReport, std::io::Error> {
    let stats = terminal.draw_damage(Damage::Full, |frame| {
        if let Some(form) = &mut program.connection_form {
            form.render_with_keymap(frame, &program.theme, &program.keymap);
            return;
        }
        if let Some(form) = &mut program.settings_form {
            form.render_with_keymap(frame, &program.theme, &program.keymap);
            return;
        }
        program.steps = onboarding_render::render_onboarding(
            &program.shell,
            &program.values,
            frame,
            &program.health,
            &program.theme,
            &program.keymap,
        );
    })?;
    Ok(PresentReport {
        changed_cells: stats.changed_cells,
        full_repaint: stats.full_repaint,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_tui::geometry::{Rect, Size};

    fn program(directory: &std::path::Path) -> OnboardingProgram {
        let theme =
            crate::theme::resolve_configured_theme(&bcode_config::TuiConfig::default(), directory);
        OnboardingProgram::new(
            bcode_settings::SettingsStore::from_settings_db_path(directory.join("settings.db")),
            onboarding::OnboardingShell::from_reconciliation(
                &[],
                &bcode_settings::SetupConfigSummary::default().reconciliation_input(),
            ),
            &theme,
            SetupResult::default(),
        )
        .unwrap()
    }

    fn selection() -> LaunchSelection {
        LaunchSelection {
            config: bcode_config::BcodeConfig::default(),
            selection: bcode_config::ResolvedModelSelection::default(),
        }
    }

    fn summary() -> LaunchSummary {
        LaunchSummary {
            provider: "Example".to_owned(),
            account: "work".to_owned(),
            model: "example-model".to_owned(),
        }
    }

    #[tokio::test]
    async fn borrowed_presenter_preserves_onboarding_frame_and_restores_before_reuse() {
        fn assert_send<T: Send>(_: &T) {}
        let temp = tempfile::tempdir().unwrap();
        let mut expected = Vec::new();
        let mut expected_terminal = Terminal::new(&mut expected, Rect::new(0, 0, 40, 8));
        let expected_report =
            present_onboarding_frame(&mut program(temp.path()), &mut expected_terminal).unwrap();
        expected_terminal.restore_pointer().unwrap();

        let mut actual = Vec::new();
        let mut terminal = Terminal::new(&mut actual, Rect::new(0, 0, 1, 1));
        {
            use bmux_tui_runtime::Presenter as _;
            let mut presenter = onboarding_presenter(&mut terminal);
            presenter.resize(Size::new(40, 8));
            let report = presenter.present(&mut program(temp.path())).unwrap();
            assert_eq!(report.changed_cells, expected_report.changed_cells);
            assert_eq!(report.full_repaint, expected_report.full_repaint);
            let restoration = presenter.restore();
            assert_send(&restoration);
            restoration.await.unwrap();
        }
        assert_eq!(actual, expected);
    }

    #[test]
    fn a_provider_named_at_the_start_opens_its_connection_form() {
        let temp = tempfile::tempdir().unwrap();
        let mut program = program(temp.path());
        assert!(program.connection_form.is_none());
        program.connect_provider("example");
        assert!(program.connection_form.is_some());
    }

    #[test]
    fn every_step_opens_its_own_operation() {
        let temp = tempfile::tempdir().unwrap();
        for (section, key) in [
            (SetupSectionId::Models, 'm'),
            (SetupSectionId::Permissions, 'r'),
            (SetupSectionId::Theme, 't'),
            (SetupSectionId::Imports, 'i'),
        ] {
            for key in [KeyCode::Enter, KeyCode::Char(key)] {
                let mut program = program(temp.path());
                if key == KeyCode::Enter {
                    program.shell.focus_section(section);
                }
                assert_eq!(program.handle_key(key).unwrap(), Lifecycle::Exit);
                assert_eq!(program.into_exit(), SetupExit::Step(section));
            }
        }
        for key in [KeyCode::Enter, KeyCode::Char('p')] {
            let mut program = program(temp.path());
            program.shell.focus_section(SetupSectionId::Providers);
            assert_eq!(program.handle_key(key).unwrap(), Lifecycle::Continue);
            assert!(program.connection_form.is_some());
        }
        let mut program = program(temp.path());
        assert_eq!(
            program.handle_key(KeyCode::Escape).unwrap(),
            Lifecycle::Exit
        );
        assert_eq!(program.into_exit(), SetupExit::Close);
    }

    #[test]
    fn another_model_leads_from_the_profiles_to_all_models() {
        let temp = tempfile::tempdir().unwrap();
        let mut program = program(temp.path());
        let config = toml::from_str(
            "[model.profiles.work]\nprovider_plugin_id = 'example'\nmodel_id = 'a'\n",
        )
        .unwrap();
        program.settings_form = Some(crate::setup_settings_form::SetupSettingsForm::models(
            &temp.path().join("bcode.toml"),
            &config,
        ));
        let update = program
            .update(RuntimeEvent::Terminal(Event::Key(
                bmux_keyboard::KeyStroke::simple(KeyCode::Enter),
            )))
            .unwrap();
        assert_eq!(update.lifecycle, Lifecycle::Exit);
        assert_eq!(program.into_exit(), SetupExit::Step(SetupSectionId::Models));
    }

    #[test]
    fn a_setup_inside_a_conversation_offers_no_start() {
        let temp = tempfile::tempdir().unwrap();
        let mut program = program(temp.path());
        program.shell.focus_section(SetupSectionId::Launch);
        program.shell.offer_no_start();
        assert_eq!(program.shell.focused_section(), SetupSectionId::Providers);
        for key in ['r', 'l'] {
            assert_eq!(
                program.handle_key(KeyCode::Char(key)).unwrap(),
                Lifecycle::Continue
            );
            assert!(!program.launch_pending);
        }
        let screen = onboarding_render::rendered(&program.shell, 80, 24);
        assert!(screen.contains("Import sessions"), "{screen}");
        assert!(!screen.contains("Permissions"), "{screen}");
        assert!(!screen.contains("Start"), "{screen}");
    }

    #[test]
    fn a_failed_check_shows_its_reason_and_can_be_retried() {
        let temp = tempfile::tempdir().unwrap();
        let mut program = program(temp.path());
        assert_eq!(
            program.finish_launch_selection(Err("No model was chosen".to_owned())),
            Lifecycle::Continue
        );
        assert_eq!(program.shell.status_message(), Some("No model was chosen"));
        assert!(!program.launch_pending);

        program.finish_launch_selection(Ok(selection()));
        let failed = program.launch_generation;
        let update =
            program.complete_launch_validation(failed, Err("The key has expired.".to_owned()));
        assert_eq!(update.lifecycle, Lifecycle::Continue);
        let shown = program.shell.status_message().unwrap();
        assert!(shown.contains("The key has expired."), "{shown}");
        assert!(shown.contains("try again"), "{shown}");
        // A late answer of the failed check starts nothing.
        let late = program.complete_launch_validation(failed, Ok(summary()));
        assert_eq!(late.lifecycle, Lifecycle::Continue);

        program.finish_launch_selection(Ok(selection()));
        let update = program.complete_launch_validation(program.launch_generation, Ok(summary()));
        assert_eq!(update.lifecycle, Lifecycle::Exit);
        assert_eq!(program.into_exit(), SetupExit::Launch(summary()));
    }

    #[test]
    fn a_cancelled_check_starts_nothing_and_says_so() {
        let temp = tempfile::tempdir().unwrap();
        let mut program = program(temp.path());
        program.finish_launch_selection(Ok(selection()));
        let cancelled = program.launch_generation;
        assert_eq!(
            program.handle_key(KeyCode::Escape).unwrap(),
            Lifecycle::Continue
        );
        assert!(
            program
                .shell
                .status_message()
                .is_some_and(|message| message.contains("stopped"))
        );
        let late = program.complete_launch_validation(cancelled, Ok(summary()));
        assert_eq!(late.lifecycle, Lifecycle::Continue);
        assert_eq!(program.into_exit(), SetupExit::Close);
    }
}
