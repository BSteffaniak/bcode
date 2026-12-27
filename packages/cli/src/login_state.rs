//! Remembering a login's choice in state when the configuration file is read-only.

use super::CliError;
use bcode_config::startup::StartupSelection;

/// A completed login, whose account is registered.
pub struct Login<'a> {
    pub provider_id: &'a str,
    pub method_id: &'a str,
    pub account: &'a str,
    pub model: Option<&'a str>,
    pub base_url: Option<&'a str>,
}

/// Remember the login's account and model as the choice that new sessions start with.
///
/// # Errors
/// Returns an error when the plugins cannot be loaded, no model is known for the provider, or
/// [`bcode_config::remember_selection`] refuses or cannot save the choice.
pub fn remember(login: &Login<'_>) -> Result<bcode_config::SetupResult, CliError> {
    let mut host = super::load_cli_plugin_host()?;
    let result = remember_with_host(&host, login);
    let cleanup = host.deactivate_all().map_err(CliError::from);
    result.and_then(|result| cleanup.map(|()| result))
}

/// Remember a login of `bcode auth login` when nothing selects a model yet, as the first launch
/// does. Returns what to tell the user, which is nothing for a provider without models.
///
/// # Errors
/// Returns an error when the configuration or the state cannot be read, or the choice cannot be
/// saved.
pub fn select_when_unselected(
    host: &bcode_plugin::PluginHost,
    login: &Login<'_>,
) -> Result<Vec<String>, CliError> {
    use bcode_config::startup::SelectionOrigin;
    let config = bcode_config::load_config()?;
    if model_choices(host, &config, login).is_empty() {
        return Ok(Vec::new());
    }
    let origin =
        bcode_config::startup::selection_origin(&config, &bcode_config::ProcessConfigEnvironment);
    if origin != SelectionOrigin::Nothing {
        return Ok(vec![origin.describe(&config)]);
    }
    let Some(saved) = remember_with_host(host, login)?.saved_in_state else {
        return Ok(Vec::new());
    };
    Ok(vec![
        format!(
            "Selected {} in {}. {}",
            saved.in_effect,
            saved.choice_path.display(),
            saved.effect()
        ),
        "Run `bcode auth status` for the lines that declare it in your configuration.".to_owned(),
    ])
}

fn model_choices(
    host: &bcode_plugin::PluginHost,
    config: &bcode_config::BcodeConfig,
    login: &Login<'_>,
) -> Vec<StartupSelection> {
    super::startup::model_choices(
        host,
        config,
        login.provider_id,
        login.method_id,
        Some(login.account.to_owned()),
        None,
    )
}

fn remember_with_host(
    host: &bcode_plugin::PluginHost,
    login: &Login<'_>,
) -> Result<bcode_config::SetupResult, CliError> {
    let config = bcode_config::load_config()?;
    let choices = model_choices(host, &config, login);
    let previous = bcode_config::startup::load_to_replace()?;
    let selection = choose(choices, previous, login).ok_or_else(|| {
        CliError::LoginProfile(format!(
            "This Bcode knows no model for {}, so none was selected. Declare the model in your configuration.",
            login.provider_id
        ))
    })?;
    Ok(bcode_config::remember_selection(&selection)?)
}

/// The provider's recommended model, unless the login names one or repeats the `previous` choice.
fn choose(
    choices: Vec<StartupSelection>,
    previous: Option<StartupSelection>,
    login: &Login<'_>,
) -> Option<StartupSelection> {
    let recommended = choices.first()?.clone();
    let previous = previous.filter(|previous| {
        previous.provider_plugin_id == recommended.provider_plugin_id
            && previous.auth_profile == recommended.auth_profile
            && previous.context == recommended.context
    });
    let mut selection = match (login.model, previous) {
        (Some(model), _) => StartupSelection {
            model_id: model.to_owned(),
            ..recommended
        },
        (None, Some(previous)) if previous.auth_mode == recommended.auth_mode => previous,
        (None, Some(previous)) => choices
            .into_iter()
            .find(|choice| choice.model_id == previous.model_id)
            .unwrap_or(recommended),
        (None, None) => recommended,
    };
    if let Some(base_url) = login.base_url
        && selection.base_url.as_deref() != Some(base_url)
    {
        selection.base_url = Some(base_url.to_owned());
        // The recommended dialect belongs to the recommended address.
        selection.dialect = None;
    }
    Some(selection)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOGIN: Login<'_> = Login {
        provider_id: "openai",
        method_id: "api_key",
        account: "openai",
        model: None,
        base_url: None,
    };

    fn choice(model: &str, mode: &str) -> StartupSelection {
        StartupSelection {
            auth_profile: Some("openai".to_owned()),
            auth_mode: Some(mode.to_owned()),
            base_url: Some("https://api.example.com/v1".to_owned()),
            dialect: Some("responses_api".to_owned()),
            ..StartupSelection::new("example.provider", model)
        }
    }

    /// Sign in with an API key and remember the choice, as `bcode login PROVIDER` does.
    #[cfg(unix)]
    async fn sign_in(
        host: &bcode_plugin::PluginHost,
        provider_id: &str,
        key: &str,
        model: Option<&str>,
    ) -> bcode_config::SavedInState {
        let result = crate::enroll_auth_provider_with_host(
            host,
            provider_id,
            crate::AuthProviderLoginOptions {
                explicit_profile: None,
                explicit_vault: None,
                recipient_key: None,
                no_device_seal: false,
                pool: None,
                standalone: false,
                account_action: None,
                requested_method: Some("api_key"),
                verify: false,
                prompting: crate::AuthLoginPrompting::Explicit,
            },
            std::collections::BTreeMap::from([("api_key".to_owned(), key.to_owned())]),
            false,
        )
        .await
        .unwrap();
        let account = &result.resolved.profile_name;
        // The command changes the configuration first, which is where it notices.
        let written = bcode_config::set_openai_compatible_sshenv_auth_mode(
            provider_id,
            account.clone(),
            bcode_config::default_auth_vault_path(),
            model.map(str::to_owned),
            bcode_config::AuthMode::ApiKey,
            None,
        );
        assert!(
            matches!(written, Err(bcode_config::ConfigError::ReadOnly { .. })),
            "{written:?}"
        );
        remember_with_host(
            host,
            &Login {
                provider_id,
                method_id: "api_key",
                account,
                model,
                base_url: None,
            },
        )
        .unwrap()
        .saved_in_state
        .unwrap()
    }

    #[cfg(unix)]
    fn request() -> bcode_model::ProviderRequestContext {
        let config = bcode_config::load_config().unwrap();
        let selection = config.resolved_model_selection();
        bcode_provider_auth::try_resolve_provider_request_context(
            bcode_provider_auth::ProviderRequestContextResolution {
                config: &config,
                selection,
            },
        )
        .unwrap()
    }

    /// The account, model and API key that the next request uses.
    #[cfg(unix)]
    fn next_request() -> (String, String, Option<String>) {
        let selection = bcode_config::load_config()
            .unwrap()
            .resolved_model_selection();
        let request = request();
        let key = request
            .auth
            .and_then(|auth| auth.credentials.get("api_key").map(|key| key.value.clone()));
        (
            request.auth_profile.unwrap(),
            selection.model_id.unwrap(),
            key,
        )
    }

    #[cfg(unix)]
    #[test]
    fn a_login_with_a_read_only_configuration_is_used_by_the_next_request() {
        const NAME: &str = "login_state::tests::a_login_with_a_read_only_configuration_is_used_by_the_next_request";
        const CHILD: &str = "BCODE_LOGIN_STATE_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(check_read_only_login());
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture"])
            .env(CHILD, "1")
            .env("HOME", root.path())
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("BCODE_STATE_DIR", root.path().join("state"))
            .env_remove("BCODE_CONFIG")
            .env_remove("BCODE_AUTH_SUBSCRIPTIONS")
            .env_remove("BCODE_AUTH_PROFILE")
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[cfg(unix)]
    fn write_read_only(file: &std::path::Path, text: &str) {
        let _ = std::fs::remove_file(file);
        std::fs::write(file, text).unwrap();
        let mut mode = std::fs::metadata(file).unwrap().permissions();
        mode.set_readonly(true);
        std::fs::set_permissions(file, mode).unwrap();
    }

    /// `bcode auth login` selects its account when nothing else is selected.
    #[cfg(unix)]
    async fn selects_only_when_nothing_is_selected(
        host: &bcode_plugin::PluginHost,
        generated: &std::path::Path,
    ) {
        let configured = std::fs::read_to_string(generated).unwrap();
        let state = bcode_config::startup::path();
        let login = |provider_id| Login {
            provider_id,
            method_id: "api_key",
            account: provider_id,
            model: None,
            base_url: None,
        };
        for provider in ["openai", "xai"] {
            sign_in(host, provider, "first-key", None).await;
        }
        std::fs::remove_file(&state).unwrap();
        write_read_only(
            generated,
            &format!(
                "{configured}[model]\nprovider_plugin_id = 'example.provider'\nmodel_id = 'declared'\n"
            ),
        );
        let kept = select_when_unselected(host, &login("openai"))
            .unwrap()
            .join("\n");
        assert!(kept.contains("example.provider / declared"), "{kept}");
        assert!(!state.exists());
        write_read_only(generated, &configured);
        let chosen = select_when_unselected(host, &login("openai"))
            .unwrap()
            .join("\n");
        assert!(chosen.contains("New sessions use it."), "{chosen}");
        assert_eq!(next_request().0, "openai");
        select_when_unselected(host, &login("xai")).unwrap();
        assert_eq!(next_request().0, "openai", "an earlier choice stays");
    }

    #[cfg(unix)]
    async fn check_read_only_login() {
        const CONFIGURED: &str = "# from Nix\n[plugins]\nenabled = ['bcode.openai-compatible']\n";
        let directory = bcode_config::default_config_dir();
        std::fs::create_dir_all(&directory).unwrap();
        let generated = directory.join("generated.toml");
        write_read_only(&generated, CONFIGURED);
        let file = directory.join("bcode.toml");
        std::os::unix::fs::symlink(&generated, &file).unwrap();
        let plugin = bcode_plugin::StaticBundledPlugin::from_definition(
            include_str!("../../../plugins/openai-compatible-provider-plugin/bcode-plugin.toml"),
            bcode_openai_compatible_provider_plugin::plugin_definition,
        );
        let config = bcode_config::load_config().unwrap();
        let mut host = crate::cli_plugin_host(&config, Vec::new(), &[plugin]).unwrap();

        selects_only_when_nothing_is_selected(&host, &generated).await;

        for provider in ["openai", "xai"] {
            let saved = sign_in(&host, provider, "first-key", None).await;
            let messages = saved.messages().join("\n");
            assert!(messages.contains("New sessions use it."), "{messages}");
            assert!(!messages.contains("first-key"), "{messages}");
            assert!(
                messages.contains(&format!("[auth.profiles.{provider}]")),
                "{messages}"
            );
            let (account, _, key) = next_request();
            assert_eq!(account, provider);
            assert_eq!(key.as_deref(), Some("first-key"));

            let active = crate::active_account(&bcode_config::load_config().unwrap())
                .unwrap()
                .unwrap();
            assert_eq!(active.name, provider);
            assert_eq!(active.profile.unwrap().backend, "sshenv");
            assert!(active.place.unwrap().contains("subscriptions.json"));

            // The lines that the command shows give the same request without any state.
            let remembered = request();
            let registry = bcode_config::runtime_auth_subscriptions_path();
            let states = [bcode_config::startup::path(), registry];
            let contents = states.each_ref().map(|path| std::fs::read(path).unwrap());
            for path in &states {
                std::fs::remove_file(path).unwrap();
            }
            write_read_only(&generated, &format!("{CONFIGURED}{}", saved.declaration));
            let declared = request();
            assert_eq!(declared.settings, remembered.settings);
            assert_eq!(declared.auth_profile, remembered.auth_profile);
            let (declared, remembered) = (declared.auth.unwrap(), remembered.auth.unwrap());
            assert_eq!(declared.credentials, remembered.credentials);
            assert_eq!(declared.scheme, remembered.scheme);
            let active = crate::active_account(&bcode_config::load_config().unwrap())
                .unwrap()
                .unwrap();
            assert_eq!(active.place, None);
            write_read_only(&generated, CONFIGURED);
            for (path, content) in states.iter().zip(contents) {
                std::fs::write(path, content).unwrap();
            }
        }

        // Signing in again changes the credentials and keeps the account and its model.
        sign_in(&host, "xai", "first-key", Some("grok-mine")).await;
        sign_in(&host, "xai", "second-key", None).await;
        assert_eq!(
            next_request(),
            (
                "xai".to_owned(),
                "grok-mine".to_owned(),
                Some("second-key".to_owned())
            )
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), CONFIGURED);
        assert!(file.is_symlink());
        let state = std::fs::read_to_string(bcode_config::startup::path()).unwrap();
        assert!(!state.contains("second-key"), "{state}");

        // Without its credentials the account stays selected, and a login repairs it.
        std::fs::remove_file(bcode_config::default_auth_vault_path()).unwrap();
        assert_eq!(next_request().2, None);
        sign_in(&host, "xai", "third-key", None).await;
        assert_eq!(next_request().2.as_deref(), Some("third-key"));
        host.deactivate_all().unwrap();
    }

    #[test]
    fn a_login_takes_the_recommended_model_or_the_one_it_names() {
        let choices = vec![choice("first", "api_key"), choice("second", "api_key")];
        assert_eq!(choose(Vec::new(), None, &LOGIN), None);
        assert_eq!(
            choose(choices.clone(), None, &LOGIN),
            Some(choice("first", "api_key"))
        );
        let named = Login {
            model: Some("mine"),
            ..LOGIN
        };
        assert_eq!(
            choose(choices, Some(choice("second", "api_key")), &named),
            Some(choice("mine", "api_key"))
        );
    }

    #[test]
    fn a_repeated_login_keeps_the_remembered_model() {
        let choices = vec![choice("first", "api_key"), choice("second", "api_key")];
        let chosen = |previous| choose(choices.clone(), Some(previous), &LOGIN).unwrap();
        assert_eq!(chosen(choice("mine", "api_key")), choice("mine", "api_key"));
        // Another method has other models.
        assert_eq!(
            chosen(choice("second", "chatgpt")),
            choice("second", "api_key")
        );
        assert_eq!(
            chosen(choice("mine", "chatgpt")),
            choice("first", "api_key")
        );
        let other = StartupSelection {
            auth_profile: Some("work".to_owned()),
            ..choice("second", "api_key")
        };
        assert_eq!(chosen(other), choice("first", "api_key"));
    }

    #[test]
    fn another_address_does_not_keep_the_recommended_dialect() {
        let proxy = Login {
            base_url: Some("https://proxy.example.com/v1"),
            ..LOGIN
        };
        let selection = choose(vec![choice("first", "api_key")], None, &proxy).unwrap();
        assert_eq!(selection.base_url.as_deref(), proxy.base_url);
        assert_eq!(selection.dialect, None);
    }
}
