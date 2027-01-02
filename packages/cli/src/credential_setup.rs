//! CLI presentation for provider-owned credential discovery and explicit import.

use super::{CliError, load_cli_plugin_host, registered_auth_provider, selected_auth_method};
use bcode_provider_auth::{enrollment, machine_sign_ins};
use bcode_provider_auth_models::{AuthCredentialSource, AuthMethodContribution};
use std::collections::BTreeMap;
use std::io::{IsTerminal as _, Read as _, Write as _};
use std::path::PathBuf;

pub fn validate_launch_selection() -> Result<(), CliError> {
    let config = bcode_config::load_config()?;
    let selection = config.resolved_model_selection();
    selection
        .validate_selection()
        .map_err(|error| CliError::InvalidArguments(error.to_string()))?;
    bcode_provider_auth::inspect_auth_selection(
        &bcode_provider_auth::ProviderRequestContextResolution {
            config: &config,
            selection,
        },
    )?;
    Ok(())
}

pub fn edit_setting(
    file: PathBuf,
    keys: &[String],
    value: Option<&str>,
    remove: bool,
) -> Result<(), CliError> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(CliError::InvalidArguments(
            "Settings editing requires an interactive review".to_owned(),
        ));
    }
    let value = match (remove, value) {
        (true, None) => None,
        (false, Some(value)) => {
            let parsed: toml::Value = toml::from_str(&format!("value = {value}"))
                .map_err(|_| CliError::InvalidArguments("Value must be valid TOML".to_owned()))?;
            Some(
                parsed
                    .get("value")
                    .cloned()
                    .ok_or_else(|| CliError::InvalidArguments("Missing value".to_owned()))?,
            )
        }
        _ => {
            return Err(CliError::InvalidArguments(
                "Specify --value or --remove".to_owned(),
            ));
        }
    };
    let edit = bcode_config::edit::plan_field_edit(file, keys, value)?;
    println!(
        "Configuration file: {}\nField: {}\nOperation: {}",
        edit.path().display(),
        keys.join(" / "),
        if remove {
            "Remove override"
        } else {
            "Set supplied value"
        }
    );
    println!(
        "Higher-priority configuration may override this file. Changes apply when configuration is next loaded."
    );
    print!("Type apply to confirm: ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if answer.trim() == "apply" {
        edit.apply()?;
        println!("Configuration updated.");
    }
    Ok(())
}

pub fn discover_for_onboarding(enabled: bool) -> Result<(), CliError> {
    if enabled {
        discover_auth_credentials()
    } else {
        println!("Automatic credential discovery is disabled.");
        Ok(())
    }
}

pub fn handle_command(command: super::AuthCommand) -> Result<(), CliError> {
    match command {
        super::AuthCommand::Discover => discover_auth_credentials(),
        super::AuthCommand::Import {
            selected: true,
            profile,
            vault,
            ..
        } => import_selected_environment_credential(profile.as_deref(), vault),
        super::AuthCommand::Import {
            provider: Some(provider),
            method,
            credential,
            stdin: true,
            undo,
            profile,
            vault,
            ..
        } => import_given_credential(
            &provider,
            &method,
            &credential,
            enrollment::EnrollmentDestination {
                profile,
                vault,
                recipient_key: None,
            },
            undo,
        ),
        super::AuthCommand::Import {
            provider: Some(provider),
            method,
            credential,
            source: Some(source),
            profile,
            vault,
            ..
        } => import_auth_credential(
            &provider,
            &method,
            &credential,
            source,
            profile.as_deref(),
            vault,
        ),
        _ => Err(CliError::InvalidArguments(
            "Expected credential discovery or import".to_owned(),
        )),
    }
}

fn authorized_home() -> Result<PathBuf, CliError> {
    std::env::home_dir().ok_or_else(|| {
        CliError::LoginProfile(
            "Home directory is unavailable; credential discovery is disabled.".to_owned(),
        )
    })
}

pub fn discover_auth_credentials() -> Result<(), CliError> {
    let config = bcode_config::load_config()?;
    if !config
        .onboarding
        .credential_discovery_enabled(false, &bcode_config::ProcessConfigEnvironment)
    {
        println!("Automatic credential discovery is disabled.");
        return Ok(());
    }
    let home = authorized_home()?;
    let mut host = load_cli_plugin_host()?;
    for provider in host.auth_provider_registry().providers() {
        for method in &provider.contribution.methods {
            let AuthMethodContribution::SecretFields { fields, .. } = method else {
                continue;
            };
            for field in fields {
                for (index, status) in bcode_provider_auth::discovery::discover(true, &home, field)
                {
                    if status == bcode_provider_auth::discovery::CredentialSourceStatus::Missing {
                        continue;
                    }
                    println!(
                        "{} / {} / {} / source {index}: {} — {status:?}",
                        provider.contribution.provider_id,
                        method.method_id(),
                        field.credential_id,
                        source_label(&field.discovery_sources[index])
                    );
                }
            }
        }
    }
    host.deactivate_all()?;
    println!(
        "Use bcode auth connect to use another agent's credentials in place, or bcode auth import PROVIDER --source INDEX to review a copy into sshenv. OAuth tokens are never copied."
    );
    Ok(())
}

fn source_label(source: &AuthCredentialSource) -> String {
    match source {
        AuthCredentialSource::Environment { name } => format!("environment {name}"),
        AuthCredentialSource::JsonFile {
            application,
            relative_path,
            ..
        } => format!("{application}: ~/{relative_path}"),
    }
}

pub fn import_auth_credential(
    provider_id: &str,
    method_id: &str,
    credential_id: &str,
    source: usize,
    profile: Option<&str>,
    vault: Option<PathBuf>,
) -> Result<(), CliError> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(CliError::LoginProfile(
            "Credential import requires an interactive review.".to_owned(),
        ));
    }
    let mut host = load_cli_plugin_host()?;
    let result = import_with_host(
        &host,
        provider_id,
        method_id,
        credential_id,
        &ImportSource::Discovery(source),
        profile,
        vault,
    );
    let cleanup = host.deactivate_all().map_err(CliError::from);
    result.and(cleanup).map(|_imported| ())
}

/// The longest key that is read from standard input.
const LONGEST_KEY: u64 = 65_536;

/// Save the key on standard input without questions, or remove it again with `undo`.
///
/// # Errors
///
/// * Standard input is a terminal, or has no key.
/// * The provider does not declare the credential, or its profile or vault is not usable.
fn import_given_credential(
    provider_id: &str,
    method_id: &str,
    credential_id: &str,
    destination: enrollment::EnrollmentDestination,
    undo: bool,
) -> Result<(), CliError> {
    if std::io::stdin().is_terminal() {
        return Err(CliError::LoginProfile(
            "--stdin reads the key from a pipe or a file, so that it is not shown.".to_owned(),
        ));
    }
    let mut key = zeroize::Zeroizing::new(String::new());
    std::io::stdin()
        .take(LONGEST_KEY)
        .read_to_string(&mut key)?;
    let key = key.trim();
    if key.is_empty() {
        return Err(CliError::LoginProfile(
            "There is no key on standard input.".to_owned(),
        ));
    }
    let mut host = load_cli_plugin_host()?;
    let given = Given {
        provider_id,
        method_id,
        credential_id,
        key,
    };
    let result = given.apply(&host, destination, undo);
    let cleanup = host.deactivate_all().map_err(CliError::from);
    let told = result?;
    cleanup?;
    println!("{told}");
    Ok(())
}

/// A key from standard input.
struct Given<'a> {
    provider_id: &'a str,
    method_id: &'a str,
    credential_id: &'a str,
    key: &'a str,
}

impl Given<'_> {
    fn apply(
        &self,
        host: &bcode_plugin::PluginHost,
        mut destination: enrollment::EnrollmentDestination,
        undo: bool,
    ) -> Result<String, CliError> {
        let failed = CliError::LoginProfile;
        let provider = registered_auth_provider(host, self.provider_id)?;
        let method = selected_auth_method(&provider, Some(self.method_id))?;
        let declared = matches!(method, AuthMethodContribution::SecretFields { fields, .. }
            if fields.iter().any(|field| field.credential_id == self.credential_id));
        if !declared {
            return Err(failed(
                "Credential is not declared by this provider.".to_owned(),
            ));
        }
        let config = bcode_config::load_config()?;
        let runtime = bcode_config::try_load_runtime_auth_subscriptions()?;
        let profile = destination.profile.take();
        destination.profile =
            super::registered_auth_profile_hint(&config, &runtime, &provider, profile.as_deref());
        if undo {
            let prepared = enrollment::prepare(
                &config,
                &runtime,
                &provider.contribution,
                &provider.plugin_id,
                self.method_id,
                destination,
            );
            let resolved = prepared
                .map_err(|error| failed(error.to_string()))?
                .resolved;
            let removed = machine_sign_ins::take_back(&resolved, method, self.key);
            return Ok(if removed.map_err(failed)? {
                format!("The key is removed from profile {}", resolved.profile_name)
            } else {
                format!("Profile {} does not have this key", resolved.profile_name)
            });
        }
        let plan = enrollment::plan(
            &config,
            &runtime,
            &provider.contribution,
            &provider.plugin_id,
            self.method_id,
            destination,
            enrollment::PoolEnrollment::Standalone,
            None,
        )
        .map_err(|error| failed(error.to_string()))?;
        let profile = &plan.prepared.resolved.profile_name;
        let saved = machine_sign_ins::save(&plan, method, self.key).map_err(failed)?;
        Ok(match saved {
            machine_sign_ins::Given::Saved => {
                let saved = format!("The key is saved in profile {profile}");
                match crate::harness::sign_ins::use_of_new(host, self.provider_id, profile) {
                    Some(use_of_it) => format!("{saved}. {use_of_it}"),
                    None => saved,
                }
            }
            machine_sign_ins::Given::Same => format!("Profile {profile} has this key already"),
            machine_sign_ins::Given::Other => {
                format!("Profile {profile} has another key, which stays")
            }
        })
    }
}

/// Copy the credential the remembered startup selection reads from a launch environment
/// variable into an owned sshenv profile, then switch that selection to the profile.
///
/// Work that outlives the launching shell, such as a workflow run, can then resolve the
/// credential again from the vault.
///
/// # Errors
///
/// * The selection does not read a credential from an environment variable, or the variable
///   is not set in this shell.
/// * The import is not interactive, or any import error of [`import_auth_credential`].
/// * The remembered selection cannot be rewritten after the copy.
pub fn import_selected_environment_credential(
    profile: Option<&str>,
    vault: Option<PathBuf>,
) -> Result<(), CliError> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(CliError::LoginProfile(
            "Credential import requires an interactive review.".to_owned(),
        ));
    }
    let config = bcode_config::load_config()?;
    let mut host = load_cli_plugin_host()?;
    let result = (|| {
        super::startup::register_enabled(&host)?;
        let source = bcode_provider_auth::startup::selected_environment_for_selection(
            &config,
            &config.resolved_model_selection(),
        )?
        .ok_or_else(|| {
            CliError::LoginProfile(
                "Your model selection does not read a credential from an environment variable; there is nothing to import."
                    .to_owned(),
            )
        })?;
        let imported = import_with_host(
            &host,
            &source.auth_provider_id,
            &source.method_id,
            &source.credential_id,
            &ImportSource::Environment(source.name.clone()),
            profile,
            vault,
        )?;
        let Some(profile) = imported else {
            return Ok(());
        };
        switch_startup_selection_to_profile(&profile)?;
        println!(
            "Your model selection now uses profile `{profile}` instead of `{}`; you no longer need to export it for Bcode.",
            source.name
        );
        Ok(())
    })();
    let cleanup = host.deactivate_all().map_err(CliError::from);
    result.and(cleanup)
}

/// Point the remembered startup selection at `profile` in place of its environment source.
fn switch_startup_selection_to_profile(profile: &str) -> Result<(), CliError> {
    let failed = || {
        CliError::LoginProfile(format!(
            "The credential was saved to profile `{profile}`, but your remembered model selection could not be switched to it; select the profile with `bcode model`."
        ))
    };
    let mut selection = bcode_config::startup::load()
        .map_err(|_| failed())?
        .ok_or_else(failed)?;
    selection.auth_profile = Some(profile.to_owned());
    selection.environment_variable = None;
    selection.environment_auth_provider = None;
    selection.environment_method = None;
    selection.environment_credential = None;
    bcode_config::startup::save(&selection).map_err(|_| failed())?;
    Ok(())
}

/// Where an imported credential is read from.
enum ImportSource {
    /// A provider-declared discovery source, by index.
    Discovery(usize),
    /// A launch environment variable the provider declares for the credential.
    Environment(String),
}

/// The credential `source` holds, read only after the person confirmed the import.
fn read_import_value(
    source: &ImportSource,
    field: &bcode_provider_auth_models::AuthSecretField,
) -> Result<zeroize::Zeroizing<String>, CliError> {
    match source {
        ImportSource::Discovery(index) => {
            bcode_provider_auth::discovery::read_selected(&authorized_home()?, field, *index)
                .map_err(|_| {
                    CliError::LoginProfile(
                        "Selected credential source is unavailable or incompatible.".to_owned(),
                    )
                })?
                .ok_or_else(|| {
                    CliError::LoginProfile("Selected credential is no longer present.".to_owned())
                })
        }
        ImportSource::Environment(name) => std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map(zeroize::Zeroizing::new)
            .ok_or_else(|| {
                CliError::LoginProfile(format!(
                    "{name} is not set in this shell; run the import from a shell where it is."
                ))
            }),
    }
}

/// Review and copy one credential; the destination profile's name, or `None` when the person
/// declined.
fn import_with_host(
    host: &bcode_plugin::PluginHost,
    provider_id: &str,
    method_id: &str,
    credential_id: &str,
    source: &ImportSource,
    profile: Option<&str>,
    vault: Option<PathBuf>,
) -> Result<Option<String>, CliError> {
    let provider = registered_auth_provider(host, provider_id)?;
    let method = selected_auth_method(&provider, Some(method_id))?;
    let AuthMethodContribution::SecretFields { fields, .. } = method else {
        return Err(CliError::LoginProfile(
            "Sign-in tokens cannot be copied. Use auth login for this method.".to_owned(),
        ));
    };
    let field = fields
        .iter()
        .find(|field| field.credential_id == credential_id)
        .ok_or_else(|| {
            CliError::LoginProfile("Credential is not declared by this provider.".to_owned())
        })?;
    let source_label = match source {
        ImportSource::Discovery(index) => {
            source_label(field.discovery_sources.get(*index).ok_or_else(|| {
                CliError::LoginProfile("Source is not declared by this provider.".to_owned())
            })?)
        }
        ImportSource::Environment(name) => {
            if !field.invocation_env.iter().any(|declared| declared == name) {
                return Err(CliError::LoginProfile(
                    "Environment variable is not declared by this provider.".to_owned(),
                ));
            }
            format!("environment variable {name}")
        }
    };
    let config = bcode_config::load_config()?;
    let runtime = bcode_config::try_load_runtime_auth_subscriptions()?;
    let plan = bcode_provider_auth::enrollment::plan(
        &config,
        &runtime,
        &provider.contribution,
        &provider.plugin_id,
        method_id,
        bcode_provider_auth::enrollment::EnrollmentDestination {
            profile: super::registered_auth_profile_hint(&config, &runtime, &provider, profile),
            vault,
            recipient_key: None,
        },
        bcode_provider_auth::enrollment::PoolEnrollment::Standalone,
        None,
    )
    .map_err(|error| CliError::LoginProfile(error.to_string()))?;
    let resolved = &plan.prepared.resolved;
    let lifecycle = bcode_provider_auth::lifecycle::AuthVaultLifecycle::new(
        resolved,
        provider_id,
        &provider.plugin_id,
        method,
    )
    .map_err(|_| {
        CliError::LoginProfile(
            "Destination profile ownership or method is inconsistent.".to_owned(),
        )
    })?;
    println!("Copy from: {source_label}");
    println!(
        "Provider: {provider_id}\nProfile: {}\nVault: {}",
        resolved.profile_name,
        resolved
            .profile
            .settings
            .get("vault")
            .map_or("(unresolved)", String::as_str)
    );
    println!("The source will not be modified. No remote verification is performed.");
    print!("Type import to confirm: ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if answer.trim() != "import" {
        return Ok(None);
    }
    let value = read_import_value(source, field)?;
    lifecycle
        .import_new(BTreeMap::from([(
            credential_id.to_owned(),
            value.to_string(),
        )]))
        .map_err(|_| {
            CliError::LoginProfile(
                "Import could not be completed safely; inspect the destination before retrying."
                    .to_owned(),
            )
        })?;
    bcode_provider_auth::enrollment::complete(&plan).map_err(|_| {
        CliError::LoginProfile(
            "Credential copied, but authentication metadata publication failed. Inspect authentication state before retrying; do not repeat import merely to repair metadata.".to_owned(),
        )
    })?;
    println!(
        "Credential copied into the owned sshenv profile. Connection has not been remotely verified."
    );
    Ok(Some(resolved.profile_name.clone()))
}
