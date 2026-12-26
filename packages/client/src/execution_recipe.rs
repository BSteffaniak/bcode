//! Credential-free execution recipes: how a caller that has no runtime context of its own (such as
//! a workflow step) acts with the model selection of the client that asked for the work.
//!
//! A recipe names the configuration sources this client loaded (verified by digest when it is
//! replayed) and the model profile, auth profile and auth pool it selected. The application
//! rebuilds the provider context, credentials included, from those references for each turn, so
//! the recipe survives daemon restarts and never carries a credential.

use bcode_session_models::{
    SubmissionExecutionDescriptor, SubmissionRecoveryRecipe, TurnReasoningOptions,
};
use thiserror::Error;

/// Why this client's selection cannot be expressed as a recipe.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ExecutionRecipeError {
    /// The selected credential is read from a launch environment variable, which only the
    /// launching shell has.
    #[error(
        "the selected model reads its credential from `{variable}` in this shell, which work that outlives this process cannot reuse; save it to your vault with `bcode auth import --selected`"
    )]
    EnvironmentCredential {
        /// The launch environment variable.
        variable: String,
        /// The owning authentication provider.
        auth_provider_id: String,
        /// The provider-local authentication method.
        method_id: String,
        /// The canonical credential field.
        credential_id: String,
    },
    /// An account chosen for a session or default with account routing.
    #[error(
        "the selected model uses an account chosen with account routing, which delegated work cannot reuse yet; select an auth profile or pool for the model instead"
    )]
    AccountSelection,
    /// An approved external connection, such as another coding agent's sign-in.
    #[error(
        "the selected model uses an external connection, which delegated work cannot reuse yet; select an auth profile or pool for the model instead"
    )]
    ExternalConnection,
    /// The configuration was not loaded from durable files that can be read again.
    #[error("the client configuration cannot be read again later: {0}")]
    ConfigurationSource(String),
    /// The selected provider policy cannot be reproduced from the configuration alone.
    #[error("the selected model's credentials cannot be reproduced from configuration: {0}")]
    ProviderPolicy(&'static str),
    /// No model is selected.
    #[error("no model is selected; choose one with `bcode model` before starting delegated work")]
    NoModel,
    /// The client configuration or selection could not be loaded.
    #[error("{0}")]
    Client(String),
}

/// The selection a recipe is captured from.
pub struct RecipeSelection<'a> {
    /// The selected provider plugin.
    pub provider_plugin_id: Option<&'a str>,
    /// The selected model.
    pub model_id: Option<&'a str>,
    /// Reasoning requested with the selection.
    pub reasoning: Option<TurnReasoningOptions>,
    /// The resolved provider context of the selection.
    pub provider_context: &'a bcode_model::ProviderRequestContext,
}

/// Capture `selection` under `config`, loaded from `launch`, as a recipe.
///
/// # Errors
///
/// * [`ExecutionRecipeError::AccountSelection`] or [`ExecutionRecipeError::ExternalConnection`]
///   when the selection uses credentials a recipe cannot name.
/// * [`ExecutionRecipeError::ConfigurationSource`] when the configuration has no durable
///   source that reproduces it.
/// * [`ExecutionRecipeError::ProviderPolicy`] when the selection's credentials are not
///   reproducible from the configuration's profile and pool names alone.
/// * [`ExecutionRecipeError::NoModel`] when no provider or model is selected.
pub fn capture(
    selection: &RecipeSelection<'_>,
    config: &bcode_config::BcodeConfig,
    launch: Option<&bcode_config::ConfigLaunchContext>,
) -> Result<SubmissionExecutionDescriptor, ExecutionRecipeError> {
    let context = selection.provider_context;
    if context.account_reference.is_some() {
        return Err(ExecutionRecipeError::AccountSelection);
    }
    if context.external_auth_binding.is_some() {
        return Err(ExecutionRecipeError::ExternalConnection);
    }
    let (Some(provider), Some(model)) = (selection.provider_plugin_id, selection.model_id) else {
        return Err(ExecutionRecipeError::NoModel);
    };
    let reference = bcode_config::recovery::capture(config, launch)
        .map_err(|error| ExecutionRecipeError::ConfigurationSource(error.to_string()))?;
    bcode_provider_auth::recovery::capture_policy(config, context)
        .map_err(ExecutionRecipeError::ProviderPolicy)?;
    let names = bcode_provider_auth::recovery::recipe_names(config, context);
    let (config_source, startup_selection) =
        bcode_session_models::SubmissionConfigSource::from_reference(&reference)
            .map_err(|error| ExecutionRecipeError::ConfigurationSource(error.to_string()))?;
    Ok(SubmissionExecutionDescriptor {
        version: 2,
        provider: provider.to_owned(),
        model: model.to_owned(),
        reasoning: selection.reasoning.clone(),
        model_profile: names.model_profile.clone(),
        auth_profile: names.auth_profile.clone(),
        config_identity: reference.execution_digest,
        account_reference: None,
        startup_selection,
        recovery_recipe: Some(Box::new(SubmissionRecoveryRecipe {
            version: 1,
            config_source,
            model_profile: names.model_profile,
            auth_profile: names.auth_profile,
            auth_pool: names.auth_pool,
        })),
    })
}

/// Capture this process's current client selection as a recipe.
///
/// Callers must have registered the enabled authentication providers, as for any daemon
/// client, when the selection is a remembered startup choice.
///
/// # Errors
///
/// * [`ExecutionRecipeError::EnvironmentCredential`] when the selection reads its credential
///   from a launch environment variable.
/// * [`ExecutionRecipeError::Client`] when the configuration or selection cannot be loaded.
/// * Any error of [`capture`].
pub fn current() -> Result<SubmissionExecutionDescriptor, ExecutionRecipeError> {
    let (config, launch) = crate::load_current_client_config()
        .map_err(|error| ExecutionRecipeError::Client(error.to_string()))?;
    let resolved = config.resolved_model_selection();
    if let Some(source) =
        bcode_provider_auth::startup::selected_environment_for_selection(&config, &resolved)
            .map_err(|error| ExecutionRecipeError::Client(error.to_string()))?
    {
        return Err(ExecutionRecipeError::EnvironmentCredential {
            variable: source.name,
            auth_provider_id: source.auth_provider_id,
            method_id: source.method_id,
            credential_id: source.credential_id,
        });
    }
    let context = crate::configured_runtime_context(&config, crate::current_working_directory())
        .map_err(|error| ExecutionRecipeError::Client(error.to_string()))?;
    capture(
        &RecipeSelection {
            provider_plugin_id: context.selected_provider_plugin_id.as_deref(),
            model_id: context.selected_model_id.as_deref(),
            reasoning: Some(TurnReasoningOptions {
                effort: resolved.reasoning.effort,
                summary: resolved.reasoning.summary,
            }),
            provider_context: &context.provider_context,
        },
        &config,
        Some(&launch),
    )
}

/// [`current`], first offering to save an environment-variable credential to the vault.
///
/// Saving also switches the remembered selection to the saved profile. The import runs as `bcode auth import --selected` through this executable, with its own
/// review and confirmation. Without a terminal, or when the offer is declined, this returns the
/// same error as [`current`].
///
/// # Errors
///
/// * Any error of [`current`] that remains after the offer.
pub fn current_offering_to_save() -> Result<SubmissionExecutionDescriptor, ExecutionRecipeError> {
    let error = match current() {
        Ok(recipe) => return Ok(recipe),
        Err(error) => error,
    };
    if offer_to_save_environment_credential(&error) {
        current()
    } else {
        Err(error)
    }
}

fn offer_to_save_environment_credential(error: &ExecutionRecipeError) -> bool {
    use std::io::{BufRead as _, IsTerminal as _, Write as _};
    let ExecutionRecipeError::EnvironmentCredential { variable, .. } = error else {
        return false;
    };
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return false;
    }
    let Ok(executable) = std::env::current_exe() else {
        return false;
    };
    let mut stderr = std::io::stderr();
    let _ = write!(
        stderr,
        "Your model reads its key from {variable} in this shell, so work that outlives this \
         shell cannot use it.\nSave it to your vault and switch your model selection to the \
         saved profile? [Y/n] "
    );
    let _ = stderr.flush();
    let mut answer = String::new();
    if std::io::stdin().lock().read_line(&mut answer).is_err() {
        return false;
    }
    if matches!(answer.trim().to_ascii_lowercase().as_str(), "n" | "no") {
        return false;
    }
    std::process::Command::new(executable)
        .args(["auth", "import", "--selected"])
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(test)]
mod tests {
    use bcode_config::startup::StartupSelection;

    /// The portable type has every field of the remembered choice.
    #[test]
    fn a_reference_with_every_field_of_a_remembered_choice_is_portable() {
        let text = |value: &str| Some(value.to_owned());
        let reference = bcode_config::recovery::ConfigRecoveryReference {
            schema_version: 1,
            sources: bcode_config::recovery::ConfigRecoverySources {
                cwd: std::env::temp_dir(),
                startup_selection: Some(StartupSelection {
                    provider_plugin_id: "provider".to_owned(),
                    model_id: "model".to_owned(),
                    base_url: text("https://api.example.com"),
                    dialect: text("dialect"),
                    auth_mode: text("mode"),
                    catalog_provider_id: text("catalog"),
                    auth_profile: text("account"),
                    external_auth_binding: text("binding"),
                    environment_variable: text("KEY"),
                    environment_auth_provider: text("auth"),
                    environment_method: text("method"),
                    environment_credential: text("credential"),
                    context: text("context"),
                    settings: [("region".to_owned(), "eu-west-1".to_owned())].into(),
                }),
                ..Default::default()
            },
            execution_digest: "a".repeat(64),
            source_presence: Vec::new(),
        };
        let (config_source, startup_selection) =
            bcode_session_models::SubmissionConfigSource::from_reference(&reference).unwrap();
        assert!(startup_selection.is_some());
        let descriptor = super::SubmissionExecutionDescriptor {
            version: 2,
            provider: "provider".to_owned(),
            model: "model".to_owned(),
            reasoning: None,
            model_profile: None,
            auth_profile: None,
            config_identity: "a".repeat(64),
            account_reference: None,
            startup_selection,
            recovery_recipe: Some(Box::new(super::SubmissionRecoveryRecipe {
                version: 1,
                config_source,
                model_profile: None,
                auth_profile: None,
                auth_pool: None,
            })),
        };
        assert_eq!(descriptor.config_reference().unwrap(), Some(reference));
    }
}
