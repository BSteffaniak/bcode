//! Applying the setup plan when the configuration file is read-only.

use bcode_config::{ConfigError, SetupResult};
use bcode_provider_auth::enrollment::{EnrollmentDestination, new_profile_name, prepare, publish};
use bcode_provider_auth::{AuthProfileResolutionError, ResolvedAuthProfile};

const NEW_ACCOUNT_METHOD: &str = "api_key";

/// Register an account of `provider_id` when there is none yet, and remember its choice in state.
///
/// `account` and `model` are the draft's; `default` leaves them to the provider.
pub fn remember_provider(
    provider_id: &str,
    account: &str,
    model: Option<&str>,
    static_plugins: &[bcode_plugin::StaticBundledPlugin],
) -> Result<SetupResult, ConfigError> {
    let config = bcode_config::load_config()?;
    let defaults =
        bcode_plugin::static_bundled_default_plugin_ids(static_plugins).map_err(failed)?;
    let selection = bcode_config::plugin_selection_with_default_plugin_ids(&config, &defaults);
    let mut host = crate::load_local_plugin_host(&selection, static_plugins).map_err(failed)?;
    let result = remember_with_host(&host, &config, provider_id, account, model);
    host.deactivate_all().map_err(failed)?;
    result
}

fn remember_with_host(
    host: &bcode_plugin::PluginHost,
    config: &bcode_config::BcodeConfig,
    provider_id: &str,
    account: &str,
    model: Option<&str>,
) -> Result<SetupResult, ConfigError> {
    let provider = host.auth_provider(provider_id).ok_or_else(|| {
        failed(format!(
            "no enabled plugin provides sign-in for {provider_id}"
        ))
    })?;
    let runtime = bcode_config::try_load_runtime_auth_subscriptions()?;
    let named = (account != "default").then_some(account);
    let existing = bcode_provider_auth::resolve_auth_provider_profile(
        config,
        provider_id,
        &provider.plugin_id,
        named,
        &runtime,
    );
    let (resolved, new) = match existing {
        Ok(resolved) => (resolved, false),
        Err(AuthProfileResolutionError::MissingProfile { .. }) => {
            let prepared = prepare(
                config,
                &runtime,
                &provider.contribution,
                &provider.plugin_id,
                NEW_ACCOUNT_METHOD,
                EnrollmentDestination {
                    // `default` is no name of its own: every provider's draft has it.
                    profile: Some(named.map_or_else(
                        || new_profile_name(config, &runtime, provider_id),
                        str::to_owned,
                    )),
                    ..EnrollmentDestination::default()
                },
            )
            .map_err(failed)?;
            (prepared.resolved, prepared.publish_runtime)
        }
        Err(error) => return Err(failed(error)),
    };
    let choice = recommended(host, &provider.plugin_id, provider_id, &resolved, model)?;
    if new {
        publish(&resolved)?;
    }
    bcode_config::remember_selection(&choice)
}

fn recommended(
    host: &bcode_plugin::PluginHost,
    plugin_id: &str,
    provider_id: &str,
    account: &ResolvedAuthProfile,
    model: Option<&str>,
) -> Result<bcode_config::startup::StartupSelection, ConfigError> {
    let method_id = account.profile.scheme.as_deref();
    let response: bcode_model::StartupRecommendationResponse = host
        .invoke_endpoint::<bcode_model::contract::client::StartupRecommendationEndpoint>(
            plugin_id,
            &bcode_model::contract::client::StartupRecommendationRequest {
                request: bcode_model::StartupRecommendationRequest {
                    auth_provider_id: provider_id.to_owned(),
                    method_id: method_id.unwrap_or(NEW_ACCOUNT_METHOD).to_owned(),
                },
            },
        )
        .map_err(failed)?;
    let recommendation = response
        .recommendation
        .filter(|recommended| recommended.provider_plugin_id == plugin_id)
        .ok_or_else(|| failed(format!("no model is known for {provider_id}")))?;
    let mut choice = bcode_provider_auth::startup::recommended_choice(
        &recommendation,
        Some(account.profile_name.clone()),
    );
    if let Some(model) = model.filter(|model| *model != "default") {
        model.clone_into(&mut choice.model_id);
    }
    Ok(choice)
}

fn failed(error: impl std::fmt::Display) -> ConfigError {
    ConfigError::Composition {
        message: error.to_string(),
    }
}
