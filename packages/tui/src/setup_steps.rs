//! The steps of the first setup that run on their own screen, and what they save.
//!
//! Each step uses the operation that the running application uses for the same choice. It
//! returns what to say on the setup screen, or `None` when the user went back.

use bcode_config::startup::{self, SelectionOrigin, StartupSelection};
use bcode_model::execution::ExecutionRoute;
use bcode_session_models::TurnPermissionMode;
use bcode_settings::{SetupContinuation, SetupSectionId};

use crate::model_switcher::{Choice, inventory};
use crate::quick_onboarding::{QuickConnectionChoice, QuickOnboardingInput, run_choice_in_shell};
use crate::terminal_shell::{TerminalRecoveryAction, TerminalShell};
use crate::{SwitcherExit, TuiError};

/// How the setup ended.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SetupResult {
    /// What to do next.
    pub continuation: SetupContinuation,
    /// Permission mode of the conversation that the setup starts: the one of the launch, until
    /// the user chooses another.
    pub permission_mode: TurnPermissionMode,
}

impl SetupResult {
    /// `launch` with the choices of this setup.
    #[must_use]
    pub const fn launch_options(self, launch: crate::TuiLaunchOptions) -> crate::TuiLaunchOptions {
        crate::TuiLaunchOptions {
            permission_mode: self.permission_mode,
            ..launch
        }
    }
}

/// The reason of a failure, fit to be shown: without anything that looks like a credential.
#[must_use]
pub fn failure_reason(error: &dyn std::fmt::Display) -> String {
    bcode_settings::redact_credentials(&error.to_string())
}

/// The configuration with the theme that the user saved, which every screen of the setup shows.
///
/// A saved theme that cannot be read does not close the setup: the configured one is shown.
pub fn load_config() -> Result<bcode_config::BcodeConfig, TuiError> {
    let mut config = bcode_config::load_config()?;
    match bcode_config::load_tui_theme_selection() {
        Ok(Some(theme)) => config.tui.theme.name = theme,
        Ok(None) => {}
        Err(_) => tracing::warn!("could not read the saved theme; using the configured one"),
    }
    Ok(config)
}

/// The names of the connected accounts, never their credentials.
pub fn accounts(config: &bcode_config::BcodeConfig) -> std::collections::BTreeSet<String> {
    config
        .auth
        .profiles
        .keys()
        .cloned()
        .chain(
            bcode_config::load_runtime_auth_subscriptions()
                .profiles
                .into_keys(),
        )
        .collect()
}

fn failed(message: impl Into<String>) -> TuiError {
    TuiError::Io(std::io::Error::other(message.into()))
}

/// Run the step of `section`. After a failure the user reads the reason, and then tries again
/// or skips the step.
pub async fn run(
    shell: &mut TerminalShell,
    section: SetupSectionId,
    result: &mut SetupResult,
) -> Result<Option<String>, TuiError> {
    loop {
        let step = match section {
            SetupSectionId::Models => Box::pin(choose_model(shell)).await,
            SetupSectionId::Permissions => Box::pin(choose_permissions(shell, result)).await,
            SetupSectionId::Theme => Box::pin(choose_theme(shell)).await,
            SetupSectionId::Imports => Box::pin(import_sessions(shell)).await,
            _ => return Ok(None),
        };
        let error = match step {
            Ok(said) => return Ok(said),
            Err(error) if shell.can_continue() => error,
            // The terminal itself failed, so that nothing can be shown.
            Err(error) => return Err(error),
        };
        let action = shell
            .show_error(&format!(
                "This step did not succeed.\n\n{}\n\nWhat you set up before is kept. Try again, or go back and skip it.",
                failure_reason(&error)
            ))
            .await?;
        if action != TerminalRecoveryAction::Retry {
            return Ok(Some(format!("Not done: {}", failure_reason(&error))));
        }
    }
}

async fn choose_model(shell: &mut TerminalShell) -> Result<Option<String>, TuiError> {
    loop {
        let config = bcode_config::load_config()?;
        let selection = config.resolved_model_selection();
        let current = config.execution.default_selection.as_ref().map_or_else(
            || inventory::CurrentChoice {
                route: selection
                    .provider_plugin_id
                    .clone()
                    .map(|provider_plugin_id| ExecutionRoute::ModelProvider { provider_plugin_id }),
                model_id: selection.model_id.clone(),
                // The account that was just connected is offered first.
                account_reference: selection.auth_profile.clone().or_else(|| {
                    let mut accounts = accounts(&config);
                    accounts.pop_first().filter(|_| accounts.is_empty())
                }),
            },
            |preference| inventory::CurrentChoice {
                route: Some(preference.route.clone()),
                model_id: Some(preference.model_id.clone()),
                account_reference: preference.account_reference.clone(),
            },
        );
        match Box::pin(crate::run_model_switcher_in_shell(shell, current, None)).await? {
            SwitcherExit::Close => return Ok(None),
            SwitcherExit::Setup => {
                Box::pin(crate::native_setup::run_tools(shell)).await?;
            }
            SwitcherExit::Chose(choice) => {
                let name = choice.entry.title().to_owned();
                let effort = choice.effort.is_some();
                let saved = Box::pin(shell.wait("Saving the model", async move {
                    tokio::task::spawn_blocking(move || save_model(&choice)).await?
                }))
                .await?;
                return Ok(saved.map(|()| {
                    if effort {
                        format!(
                            "{name} is your model now. Reasoning effort belongs to a conversation: set it there with /model."
                        )
                    } else {
                        format!("{name} is your model now.")
                    }
                }));
            }
        }
        if shell.stop_requested() {
            return Ok(None);
        }
    }
}

/// Remember `choice` for every start, and check that a start would really use it.
fn save_model(choice: &Choice) -> Result<(), TuiError> {
    let model = &choice.entry.model;
    if let ExecutionRoute::ManagedHarness { .. } = &model.route {
        let preference = bcode_config::ExecutionPreference {
            model_id: model.model.model_id.clone(),
            route: model.route.clone(),
            account_reference: model.account_reference.clone(),
        };
        bcode_config::edit::plan_current_execution_preference(Some(&preference))?.apply()?;
        return Ok(());
    }
    let previous = bcode_config::startup::load().map_err(|error| failed(error.to_string()))?;
    let config = bcode_config::load_config()?;
    let selection = startup_selection(choice, &config, previous.as_ref())?;
    // A remembered native tool would win over the provider that is chosen now. Planned before
    // anything is saved, because the configuration may not allow it.
    let forget_tool = config
        .execution
        .default_selection
        .is_some()
        .then(|| bcode_config::edit::plan_current_execution_preference(None))
        .transpose()?;
    let mut remember_tool = forget_tool
        .as_ref()
        .and_then(bcode_config::edit::PolicyConfigEdit::undo);
    bcode_config::startup::save(&selection).map_err(|error| failed(error.to_string()))?;
    let forgotten = forget_tool.map_or(Ok(()), |edit| edit.apply().map(drop));
    if forgotten.is_err() {
        // The edit can fail after it replaced the file.
        remember_tool = remember_tool.filter(bcode_config::edit::ConfigEdit::is_current);
    }
    let used = forgotten
        .map_err(TuiError::from)
        .and_then(|()| check_used(&selection));
    used.map_err(|reason| {
        let choice = previous
            .map_or_else(bcode_config::startup::clear, |previous| {
                bcode_config::startup::save(&previous)
            })
            .err()
            .map(|error| error.to_string());
        let tool = remember_tool
            .and_then(|undo| undo.apply().err())
            .map(|error| error.to_string());
        with_failed_undo(reason, [choice, tool])
    })
}

/// `reason`, followed by what could not be put back.
fn with_failed_undo(reason: TuiError, failures: [Option<String>; 2]) -> TuiError {
    let failures = failures.into_iter().flatten().collect::<Vec<_>>();
    if failures.is_empty() {
        return reason;
    }
    failed(format!(
        "{reason}\n\nYour previous choice could not be restored completely: {}",
        failures.join(" ")
    ))
}

/// Check that a start uses the saved `selection`, or tell what it uses instead.
///
/// A selection without an account leaves the account to the configuration.
fn check_used(selection: &StartupSelection) -> Result<(), TuiError> {
    let config = bcode_config::load_config()?;
    let effective = config.resolved_model_selection();
    let names_account =
        selection.auth_profile.is_some() || selection.external_auth_binding.is_some();
    if effective.provider_plugin_id.as_ref() == Some(&selection.provider_plugin_id)
        && effective.model_id.as_ref() == Some(&selection.model_id)
        && (!names_account
            || (effective.auth_profile == selection.auth_profile
                && effective.external_auth_binding == selection.external_auth_binding))
    {
        return Ok(());
    }
    let origin = match startup::selection_origin(&config, &bcode_config::ProcessConfigEnvironment) {
        // The startup preference named this file, but not this choice.
        SelectionOrigin::Remembered => SelectionOrigin::Preference,
        origin => origin,
    };
    Err(failed(format!(
        "Your choice was not kept. {}",
        origin.effect(&startup::selected(&config))
    )))
}

/// The remembered form of a provider model.
///
/// Another model for the access that is remembered already changes nothing else: the key
/// reference, the endpoint and the settings belong to the access. A new account or approved
/// connection brings the settings that its provider declares for it.
fn startup_selection(
    choice: &Choice,
    config: &bcode_config::BcodeConfig,
    previous: Option<&StartupSelection>,
) -> Result<StartupSelection, TuiError> {
    let ExecutionRoute::ModelProvider { provider_plugin_id } = &choice.entry.model.route else {
        return Err(failed("This model does not come from a provider."));
    };
    let mut selection = StartupSelection {
        context: config.active_context.clone(),
        ..StartupSelection::new(provider_plugin_id, &choice.entry.model.model.model_id)
    };
    match &choice.entry.access {
        inventory::Access::Direct => {}
        inventory::Access::Account { account_reference } => {
            selection.auth_profile = Some(account_reference.clone());
        }
        inventory::Access::Connection { binding_id, .. } => {
            selection.external_auth_binding = Some(binding_id.clone());
        }
        inventory::Access::Connect(_) | inventory::Access::Setup { .. } => {
            return Err(failed("Connect this source before you choose its model."));
        }
    }
    if let Some(previous) = previous
        && previous.provider_plugin_id == selection.provider_plugin_id
        && previous.auth_profile == selection.auth_profile
        && previous.external_auth_binding == selection.external_auth_binding
        && previous.context == selection.context
    {
        return Ok(StartupSelection {
            model_id: selection.model_id,
            ..previous.clone()
        });
    }
    let mut host = local_host(config)?;
    let method = match &choice.entry.access {
        inventory::Access::Account { account_reference } => Some(account_method(
            &host,
            config,
            provider_plugin_id,
            account_reference,
        )?),
        inventory::Access::Connection { target, .. } => {
            Some((target.provider_id.clone(), target.method_id.clone()))
        }
        _ => None,
    };
    if let Some((auth_provider_id, method_id)) = method {
        let choices = host
            .invoke_endpoint::<bcode_model::contract::client::StartupModelChoicesEndpoint>(
                provider_plugin_id,
                &bcode_model::contract::client::StartupModelChoicesRequest {
                    request: bcode_model::StartupRecommendationRequest {
                        auth_provider_id,
                        method_id,
                    },
                },
            )
            .map_err(|error| failed(error.to_string()))?
            .choices;
        let settings = choices
            .iter()
            .find(|offered| offered.model_id == selection.model_id)
            .or_else(|| choices.first())
            .map(|offered| offered.settings.clone())
            .ok_or_else(|| failed("The provider offers no model for this account."))?;
        selection.base_url = settings.get("base_url").cloned();
        selection.dialect = settings.get("dialect").cloned();
        selection.auth_mode = settings.get("auth_mode").cloned();
        selection.catalog_provider_id = settings.get("catalog_provider_id").cloned();
    }
    host.deactivate_all()
        .map_err(|error| failed(error.to_string()))?;
    Ok(selection)
}

fn local_host(config: &bcode_config::BcodeConfig) -> Result<bcode_plugin::PluginHost, TuiError> {
    let plugins =
        bcode_config::plugin_selection_with_default_plugin_ids(config, std::iter::empty::<&str>());
    crate::load_local_plugin_host(&plugins, &crate::static_bundled_plugins())
        .map_err(|error| failed(error.to_string()))
}

/// The authentication provider and method that the account `profile` was signed in with.
fn account_method(
    host: &bcode_plugin::PluginHost,
    config: &bcode_config::BcodeConfig,
    provider_plugin_id: &str,
    profile: &str,
) -> Result<(String, String), TuiError> {
    let runtime = bcode_config::try_load_runtime_auth_subscriptions()?;
    host.auth_provider_registry()
        .providers()
        .into_iter()
        .filter(|provider| provider.plugin_id == provider_plugin_id)
        .find_map(|provider| {
            let resolved = bcode_provider_auth::resolve_auth_provider_profile(
                config,
                &provider.contribution.provider_id,
                &provider.plugin_id,
                Some(profile),
                &runtime,
            )
            .ok()?;
            Some((resolved.provider_id, resolved.profile.scheme?))
        })
        .ok_or_else(|| failed(format!("The account {profile} is not signed in any more.")))
}

/// The name of a permission mode, as the setup shows it.
pub const fn permission_label(mode: TurnPermissionMode) -> &'static str {
    match mode {
        TurnPermissionMode::Enforce => "Follow the permission rules",
        TurnPermissionMode::AlwaysAsk => "Ask before every action",
        TurnPermissionMode::Bypass => "Skip the questions",
    }
}

async fn choose_permissions(
    shell: &mut TerminalShell,
    result: &mut SetupResult,
) -> Result<Option<String>, TuiError> {
    const MODES: [(TurnPermissionMode, &str); 3] = [
        (
            TurnPermissionMode::Enforce,
            "Bcode asks before actions that no rule allows. This is the default.",
        ),
        (
            TurnPermissionMode::AlwaysAsk,
            "Bcode asks before every action that needs permission, also if a rule allows it.",
        ),
        (
            TurnPermissionMode::Bypass,
            "Bcode runs commands and changes files without asking, like `bcode --yolo`.",
        ),
    ];
    let chosen = run_choice_in_shell(
        shell,
        "Permissions",
        QuickOnboardingInput {
            choices: MODES
                .iter()
                .map(|(mode, detail)| QuickConnectionChoice {
                    label: permission_label(*mode).to_owned(),
                    detail: (*detail).to_owned(),
                })
                .collect(),
            recovery: Some(
                "For the conversation that this setup starts. /yolo changes it later.".to_owned(),
            ),
        },
    )
    .await?;
    let Some((mode, _)) = chosen.and_then(|index| MODES.get(index)) else {
        return Ok(None);
    };
    result.permission_mode = *mode;
    Ok(Some(format!("Permissions: {}.", permission_label(*mode))))
}

async fn choose_theme(shell: &mut TerminalShell) -> Result<Option<String>, TuiError> {
    let config = load_config()?;
    let roots = crate::theme::discovery::default_theme_roots(
        &bcode_config::default_config_dir(),
        std::path::Path::new("."),
        &config.tui.theme.paths,
    );
    let discovered = crate::theme::discovery::discover_themes(&roots)
        .map_err(|error| failed(error.to_string()))?;
    let mut themes = bcode_tui_theme::picker::theme_catalog_view(
        &discovered.catalog,
        &discovered.sources,
        &discovered.diagnostics,
        &config.tui.theme.name,
        |path| path.display().to_string(),
    )
    .entries;
    themes.sort_by_key(|theme| !theme.selected);
    let chosen = run_choice_in_shell(
        shell,
        "Theme",
        QuickOnboardingInput {
            choices: themes
                .iter()
                .map(|theme| QuickConnectionChoice {
                    label: if theme.selected {
                        format!("{} (current)", theme.display_name)
                    } else {
                        theme.display_name.clone()
                    },
                    detail: "Saved for every start. /theme changes it later.".to_owned(),
                })
                .collect(),
            recovery: None,
        },
    )
    .await?;
    let Some(theme) = chosen.and_then(|index| themes.get(index)) else {
        return Ok(None);
    };
    bcode_config::set_tui_theme_selection(&theme.id)?;
    Ok(Some(format!("Theme: {}.", theme.display_name)))
}

async fn import_sessions(shell: &mut TerminalShell) -> Result<Option<String>, TuiError> {
    let client = bcode_client::BcodeClient::default_endpoint();
    let mut imported = 0_usize;
    let mut said = None;
    loop {
        let Some(list) = Box::pin(shell.wait("Searching for sessions of other agents", async {
            Ok(crate::session_rescan::rescan(&client).await?)
        }))
        .await?
        else {
            return Ok(said);
        };
        if shell.stop_requested() {
            return Ok(said);
        }
        let sessions = crate::session_rescan::importable(&list).collect::<Vec<_>>();
        let mut choices = sessions
            .iter()
            .filter_map(|session| {
                let import = session.import.as_ref()?;
                Some(QuickConnectionChoice {
                    label: format!(
                        "{} — {}",
                        session.name.as_deref().unwrap_or("Untitled session"),
                        import.source_display_name
                    ),
                    detail: "Copies this session into Bcode. The original does not change."
                        .to_owned(),
                })
            })
            .collect::<Vec<_>>();
        choices.push(QuickConnectionChoice {
            label: "Search again".to_owned(),
            detail: String::new(),
        });
        let found = crate::session_rescan::summary(&list);
        let chosen = run_choice_in_shell(
            shell,
            "Import sessions",
            QuickOnboardingInput {
                choices,
                recovery: Some(
                    said.as_ref()
                        .map_or_else(|| found.clone(), |said: &String| format!("{said}\n{found}")),
                ),
            },
        )
        .await?;
        let Some(index) = chosen else {
            return Ok(said.or(Some(found)));
        };
        let Some(import) = sessions
            .get(index)
            .and_then(|session| session.import.as_ref())
        else {
            continue;
        };
        let result = Box::pin(shell.wait("Importing the session", async {
            Ok(client
                .import_external_session(&import.source_id, &import.external_session_id)
                .await?)
        }))
        .await?;
        if let Some((_, warnings)) = result {
            imported += 1;
            said = Some(format!(
                "{imported} imported{}. /sessions opens {}.",
                if warnings.is_empty() {
                    ""
                } else {
                    ", the last one not completely"
                },
                if imported == 1 { "it" } else { "them" }
            ));
        }
    }
}

/// What a start uses, as far as it was checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchSummary {
    /// Provider, or the native tool that runs the model.
    pub provider: String,
    /// Account, or where the credentials come from.
    pub account: String,
    /// Model.
    pub model: String,
}

/// Describe the current selection without a request to the provider.
pub fn launch_summary(
    config: &bcode_config::BcodeConfig,
    selection: &bcode_config::ResolvedModelSelection,
) -> Result<LaunchSummary, TuiError> {
    if let Some(preference) = &config.execution.default_selection
        && let ExecutionRoute::ManagedHarness { plugin_id, .. } = &preference.route
    {
        return Ok(LaunchSummary {
            provider: bcode_session_view::external_projection::harness_display_label(plugin_id),
            account: preference
                .account_reference
                .clone()
                .unwrap_or_else(|| "its own sign-in".to_owned()),
            model: preference.model_id.clone(),
        });
    }
    let plugin = selection.provider_plugin_id.clone().unwrap_or_default();
    let mut host = local_host(config)?;
    let account_provider = selection
        .auth_profile
        .as_deref()
        .and_then(|profile| account_method(&host, config, &plugin, profile).ok())
        .map(|(provider_id, _)| provider_id);
    let provider = host
        .auth_provider_registry()
        .providers()
        .into_iter()
        .filter(|provider| provider.plugin_id == plugin)
        .find(|provider| {
            account_provider
                .as_ref()
                .is_none_or(|id| *id == provider.contribution.provider_id)
        })
        .map_or_else(
            || plugin.clone(),
            |provider| provider.contribution.display_name.clone(),
        );
    host.deactivate_all()
        .map_err(|error| failed(error.to_string()))?;
    let account = selection
        .auth_profile
        .clone()
        .or_else(|| {
            selection
                .auth_pool
                .as_ref()
                .map(|pool| format!("account pool {pool}"))
        })
        .or_else(|| {
            selection
                .external_auth_binding
                .as_ref()
                .map(|_| "credentials of another agent".to_owned())
        })
        .unwrap_or_else(|| "the provider's own default".to_owned());
    Ok(LaunchSummary {
        provider,
        account,
        model: selection.model_id.clone().unwrap_or_default(),
    })
}

/// Show what was checked, and ask for the start.
pub async fn confirm_launch(
    shell: &mut TerminalShell,
    summary: &LaunchSummary,
    result: SetupResult,
) -> Result<bool, TuiError> {
    let chosen = run_choice_in_shell(
        shell,
        "Ready",
        QuickOnboardingInput {
            choices: vec![QuickConnectionChoice {
                label: "Start the first conversation".to_owned(),
                detail: String::new(),
            }],
            recovery: Some(format!(
                "Provider: {}\nAccount: {}\nModel: {}\nPermissions: {}\nThe setup is valid and the model is listed. Your first message is the first request.",
                summary.provider,
                summary.account,
                summary.model,
                permission_label(result.permission_mode)
            )),
        },
    )
    .await?;
    Ok(chosen.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_switcher::inventory::{Access, Entry, Readiness, SourceKey};
    use bcode_model::execution::{
        ExecutionBillingRoute, ExecutionModel, ExecutionModelProvenance, ExecutionModelReadiness,
    };

    const PROVIDER: &str = "example.provider";

    /// Run `check` in a process of its own, whose configuration and state are empty.
    fn isolated(test: &str, check: fn()) {
        isolated_with(test, &[], check);
    }

    fn isolated_with(test: &str, environment: &[(&str, &str)], check: fn()) {
        if std::env::var_os("BCODE_SETUP_STEPS_TEST_CHILD").is_some() {
            std::fs::create_dir_all(bcode_config::default_config_dir()).unwrap();
            check();
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("setup_steps::tests::{test}"),
                "--nocapture",
            ])
            .current_dir(root.path())
            .env("BCODE_SETUP_STEPS_TEST_CHILD", "1")
            .env_remove("BCODE_CONFIG")
            .env("HOME", root.path())
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("BCODE_STATE_DIR", root.path().join("state"))
            .env_remove("BCODE_AUTH_SUBSCRIPTIONS")
            .envs(environment.iter().copied())
            .status()
            .unwrap();
        assert!(status.success());
    }

    fn config_path() -> std::path::PathBuf {
        bcode_config::default_config_dir().join("bcode.toml")
    }

    /// Remember a native tool in the configuration, as its model does.
    fn remember_tool() -> bcode_config::ExecutionPreference {
        let tool = bcode_config::ExecutionPreference {
            model_id: "tool-model".to_owned(),
            route: ExecutionRoute::ManagedHarness {
                plugin_id: "example.tool".to_owned(),
                instance_id: "example".to_owned(),
            },
            account_reference: None,
        };
        bcode_config::edit::plan_current_execution_preference(Some(&tool))
            .unwrap()
            .apply()
            .unwrap();
        tool
    }

    fn choice(model: &str, account: Option<&str>) -> Choice {
        let model = ExecutionModel {
            model: serde_json::from_value(serde_json::json!({
                "model_id": model,
                "display_name": model,
            }))
            .unwrap(),
            route: ExecutionRoute::ModelProvider {
                provider_plugin_id: PROVIDER.to_owned(),
            },
            account_reference: account.map(str::to_owned),
            billing_route: ExecutionBillingRoute::ProviderApi,
            native_model_id: model.to_owned(),
            confirmed_model_id: None,
            provenance: ExecutionModelProvenance::ProviderCatalog,
            readiness: ExecutionModelReadiness::Unknown,
        };
        let access = account.map_or(Access::Direct, |account| Access::Account {
            account_reference: account.to_owned(),
        });
        Choice {
            entry: Entry::new(SourceKey::Connect, model, access, Readiness::Available),
            effort: None,
        }
    }

    fn remembered(model: &str) -> StartupSelection {
        StartupSelection {
            base_url: Some("https://models.example/v1".to_owned()),
            dialect: Some("responses_api".to_owned()),
            auth_mode: Some("api_key".to_owned()),
            catalog_provider_id: Some("example".to_owned()),
            ..StartupSelection::new(PROVIDER, model)
        }
    }

    #[test]
    fn another_model_keeps_the_key_and_the_endpoint() {
        isolated("another_model_keeps_the_key_and_the_endpoint", || {
            let from_environment = StartupSelection {
                environment_variable: Some("EXAMPLE_API_KEY".to_owned()),
                environment_auth_provider: Some("example".to_owned()),
                environment_method: Some("api_key".to_owned()),
                environment_credential: Some("api_key".to_owned()),
                ..remembered("first")
            };
            let account = StartupSelection {
                auth_profile: Some("work".to_owned()),
                settings: [("region".to_owned(), "example-1".to_owned())].into(),
                ..remembered("first")
            };
            for (previous, name) in [(from_environment, None), (account, Some("work"))] {
                bcode_config::startup::save(&previous).unwrap();
                for model in ["second", "second", "first"] {
                    save_model(&choice(model, name)).unwrap();
                    let expected = StartupSelection {
                        model_id: model.to_owned(),
                        ..previous.clone()
                    };
                    assert_eq!(bcode_config::startup::load().unwrap(), Some(expected));
                }
            }
        });
    }

    #[test]
    fn a_model_that_a_read_only_configuration_refuses_changes_nothing() {
        isolated(
            "a_model_that_a_read_only_configuration_refuses_changes_nothing",
            || {
                let previous = remembered("first");
                bcode_config::startup::save(&previous).unwrap();
                std::fs::write(config_path(), "").unwrap();
                remember_tool();
                let writable = std::fs::metadata(config_path()).unwrap().permissions();
                let mut read_only = writable.clone();
                read_only.set_readonly(true);
                std::fs::set_permissions(config_path(), read_only).unwrap();

                save_model(&choice("second", None)).unwrap_err();
                assert_eq!(bcode_config::startup::load().unwrap(), Some(previous));

                std::fs::set_permissions(config_path(), writable).unwrap();
                save_model(&choice("second", None)).unwrap();
                let config = bcode_config::load_config().unwrap();
                assert_eq!(config.execution.default_selection, None);
                assert_eq!(
                    config.resolved_model_selection().model_id.as_deref(),
                    Some("second")
                );
            },
        );
    }

    #[test]
    fn the_same_model_of_another_account_is_no_success() {
        isolated("the_same_model_of_another_account_is_no_success", || {
            let previous = StartupSelection {
                auth_profile: Some("home".to_owned()),
                ..remembered("first")
            };
            bcode_config::startup::save(&previous).unwrap();
            std::fs::write(
                config_path(),
                format!(
                    "[model]\nprovider_plugin_id = '{PROVIDER}'\nmodel_id = 'second'\nauth_profile = 'work'\n"
                ),
            )
            .unwrap();
            let tool = remember_tool();
            let text =
                std::fs::read_to_string(config_path()).unwrap() + "# Set by hand, for a reason.\n";
            std::fs::write(config_path(), &text).unwrap();
            let error = save_model(&choice("second", Some("home"))).unwrap_err();
            let error = error.to_string();
            assert!(error.contains("your configuration wins"), "{error}");
            let place = format!("Change `[model]` in {}", config_path().display());
            assert!(error.contains(&place), "{error}");
            let config = bcode_config::load_config().unwrap();
            assert_eq!(config.execution.default_selection, Some(tool));
            assert_eq!(std::fs::read_to_string(config_path()).unwrap(), text);
            assert_eq!(bcode_config::startup::load().unwrap(), Some(previous));
        });
    }

    #[test]
    fn profiles_of_which_none_is_selected_leave_the_choice_of_another_model() {
        isolated(
            "profiles_of_which_none_is_selected_leave_the_choice_of_another_model",
            || {
                let profile = "[model.profiles.work]\nprovider_plugin_id = 'example.other'\nmodel_id = 'declared'\n";
                std::fs::write(config_path(), profile).unwrap();
                save_model(&choice("second", None)).unwrap();
                let selection = bcode_config::load_config()
                    .unwrap()
                    .resolved_model_selection();
                assert_eq!(selection.model_id.as_deref(), Some("second"));
                assert_eq!(selection.provider_plugin_id.as_deref(), Some(PROVIDER));
            },
        );
    }

    #[test]
    fn a_refusal_names_the_project_file_that_wins() {
        isolated("a_refusal_names_the_project_file_that_wins", || {
            let project = std::env::current_dir().unwrap().join(".bcode/bcode.toml");
            std::fs::create_dir_all(project.parent().unwrap()).unwrap();
            std::fs::create_dir_all(".git").unwrap();
            std::fs::write(
                &project,
                "[model]\nprovider_plugin_id = 'example.other'\nmodel_id = 'declared'\n",
            )
            .unwrap();
            std::fs::write(config_path(), "[model.settings]\nregion = 'example-1'\n").unwrap();
            let refused = |file: &std::path::Path| {
                let error = save_model(&choice("second", None)).unwrap_err().to_string();
                let place = format!("Change `[model]` in {}.", file.display());
                assert!(error.contains(&place), "{error}");
            };
            refused(&project);
            // Settings alone select nothing, wherever they are.
            std::fs::rename(&project, config_path()).unwrap();
            std::fs::write(&project, "[model.settings]\nregion = 'example-1'\n").unwrap();
            refused(&config_path());
        });
    }

    #[test]
    fn a_refusal_names_the_context_that_wins() {
        isolated("a_refusal_names_the_context_that_wins", || {
            let context = "[contexts]\nactive = 'work'\n[contexts.entries.work]\nlabel = 'Work'\n";
            let selected = "[contexts.entries.work.model]\nmodel_id = 'declared'\n\
                            provider_plugin_id = 'example.other'\n";
            let global = "[model]\nmodel_id = 'global'\n";
            let place = format!(
                "Change `[contexts.entries.work.model]` in {}.",
                config_path().display()
            );
            std::fs::write(config_path(), format!("{global}{context}{selected}")).unwrap();
            let error = save_model(&choice("second", None)).unwrap_err().to_string();
            assert!(error.contains(&place), "{error}");
            // Without a selection the context is still the place for one.
            std::fs::write(config_path(), context).unwrap();
            let effect = SelectionOrigin::Configuration.effect("nothing");
            assert!(effect.contains(&place), "{effect}");
        });
    }

    #[test]
    fn a_refusal_names_the_startup_preference_that_wins() {
        isolated("a_refusal_names_the_startup_preference_that_wins", || {
            bcode_config::preferences::update(|preferences| {
                preferences.mode = bcode_config::preferences::StartupMode::Last;
                preferences.last = Some(remembered("first").into());
                Ok(())
            })
            .unwrap();
            let error = save_model(&choice("second", None)).unwrap_err().to_string();
            assert!(error.contains("/model-defaults"), "{error}");
            assert!(error.contains("selection/preferences.json"), "{error}");
            assert!(!error.contains("your configuration"), "{error}");
            assert_eq!(bcode_config::startup::load().unwrap(), None);
        });
    }

    #[test]
    fn a_refusal_names_the_environment_variable_that_wins() {
        isolated_with(
            "a_refusal_names_the_environment_variable_that_wins",
            &[("BCODE_MODEL_PROVIDER", "bcode.bedrock")],
            || {
                let error = save_model(&choice("second", None)).unwrap_err().to_string();
                assert!(error.contains("variable BCODE_MODEL_PROVIDER"), "{error}");
                assert!(error.contains("bcode.bedrock"), "{error}");
            },
        );
    }

    #[test]
    fn what_could_not_be_restored_never_hides_the_reason() {
        let said = |failures| with_failed_undo(failed("the reason"), failures).to_string();
        let one = || Some("one".to_owned());
        let two = || Some("two".to_owned());
        assert_eq!(said([None, None]), failed("the reason").to_string());
        for failures in [[one(), None], [None, two()], [one(), two()]] {
            let error = said(failures.clone());
            assert!(error.contains("the reason"), "{error}");
            for failure in failures.into_iter().flatten() {
                assert!(error.contains(&failure), "{error}");
            }
        }
    }

    #[test]
    fn a_damaged_saved_theme_leaves_the_configured_one() {
        isolated("a_damaged_saved_theme_leaves_the_configured_one", || {
            let state = bcode_config::default_tui_state_path();
            std::fs::create_dir_all(state.parent().unwrap()).unwrap();
            std::fs::write(&state, "no = [toml").unwrap();
            bcode_config::load_tui_theme_selection().unwrap_err();
            std::fs::write(config_path(), "[tui.theme]\nname = 'amber'\n").unwrap();
            assert_eq!(load_config().unwrap().tui.theme.name, "amber");
        });
    }
}
