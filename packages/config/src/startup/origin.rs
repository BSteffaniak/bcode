//! Where the model selection in effect comes from, and how to declare a remembered one.

use super::StartupSelection;
use crate::edit::ConfigDocument;
use crate::preferences::StartupSource;
use crate::{
    BcodeConfig, ConfigEnvironment, ConfigEnvironmentSnapshot, ConfigError, ModelSelectionSource,
    ProcessConfigEnvironment, RuntimeAuthProfile,
};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// What selects the model and account that a new session starts with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionOrigin {
    /// Nothing selects one.
    Nothing,
    /// The choice that Bcode remembers in `startup.toml`.
    Remembered,
    /// Configuration files.
    Configuration,
    /// An environment variable, or a command-line option.
    Environment {
        /// The variable, when one is known to decide.
        variable: Option<String>,
    },
    /// The startup preference of `/model-defaults`, which can also ask or name something that is
    /// gone.
    Preference,
    /// Nothing, because this file with the remembered choice or preference cannot be used.
    Unusable {
        /// `startup.toml` or the preferences file.
        path: PathBuf,
    },
}

/// Tell what selects the model in `config`, which [`crate::load_config`] has loaded.
#[must_use]
pub fn selection_origin(
    config: &BcodeConfig,
    environment: &impl ConfigEnvironment,
) -> SelectionOrigin {
    match &config.startup_source {
        StartupSource::Legacy => SelectionOrigin::Remembered,
        StartupSource::Fixed
        | StartupSource::Last
        | StartupSource::Project(_)
        | StartupSource::Ask => SelectionOrigin::Preference,
        StartupSource::Unavailable => crate::preferences::unusable_file(environment)
            .map_or(SelectionOrigin::Preference, |path| {
                SelectionOrigin::Unusable { path }
            }),
        StartupSource::Unset => SelectionOrigin::Nothing,
        StartupSource::Configured => {
            let selection = config.resolved_model_selection_with_environment(environment);
            if let Some(ModelSelectionSource::Environment { variable }) = selection.provider_source
            {
                return SelectionOrigin::Environment {
                    variable: Some(variable),
                };
            }
            let none = ConfigEnvironmentSnapshot::new(BTreeMap::new(), PathBuf::from("."));
            if config.active_context.is_some()
                || config.execution.default_selection.is_some()
                || super::has_selection(config, &none)
            {
                SelectionOrigin::Configuration
            } else {
                SelectionOrigin::Environment {
                    variable: super::selecting_variable(environment).map(str::to_owned),
                }
            }
        }
    }
}

impl SelectionOrigin {
    /// Whether new sessions use the choice in `startup.toml`, and otherwise what they use instead:
    /// `in_effect`, the selection in words.
    #[must_use]
    pub fn effect(&self, in_effect: &str) -> String {
        let instead =
            |what: &str| format!("It is not in effect: {what} wins and selects {in_effect}.");
        match self {
            Self::Remembered => "New sessions use it.".to_owned(),
            Self::Configuration => {
                let (table, path) = deciding_table();
                format!(
                    "{} Change `[{table}]` in {}.",
                    instead("your configuration"),
                    path.display()
                )
            }
            Self::Environment {
                variable: Some(variable),
            } => instead(&format!("the environment variable {variable}")),
            Self::Environment { variable: None } => {
                instead("the environment or a command-line option")
            }
            Self::Unusable { path } => format!(
                "It is not in effect. {}",
                super::unusable(path, "it is damaged or from another version of Bcode")
            ),
            Self::Preference | Self::Nothing => format!(
                "It is not in effect: your startup preference in {} decides. Change it there, or with /model-defaults in a conversation.",
                crate::preferences::path_with_environment(&ProcessConfigEnvironment).display()
            ),
        }
    }

    /// One sentence about the selection in effect for the settings screen and `bcode auth status`.
    #[must_use]
    pub fn describe(&self, config: &BcodeConfig) -> String {
        let place = match self {
            Self::Nothing => return "No model is selected.".to_owned(),
            Self::Unusable { path } => {
                return super::unusable(path, "it is damaged or from another version of Bcode");
            }
            Self::Remembered => format!(
                "saved by Bcode in {}, not in your configuration",
                super::path().display()
            ),
            Self::Configuration => "from your configuration".to_owned(),
            Self::Environment {
                variable: Some(variable),
            } => format!("from the environment variable {variable}"),
            Self::Environment { variable: None } => {
                "from the environment or a command-line option".to_owned()
            }
            Self::Preference => "from your startup preference, see /model-defaults".to_owned(),
        };
        format!("Selected: {} ({place}).", selected(config))
    }
}

/// The table and the file of this process's configuration that select the model.
fn deciding_table() -> (String, PathBuf) {
    let loaded = crate::recovery::load_current_config_with_recovery_context().ok();
    let (context, sources) = loaded.map_or_default(|(config, launch)| {
        (
            config.active_context,
            launch.recovery_sources.unwrap_or_default(),
        )
    });
    // The last file wins, and an exclusive file is the only one.
    let paths = sources.exclusive_config_path.map_or_else(
        || {
            sources
                .base_config_path
                .into_iter()
                .chain(sources.discovered_paths)
                .chain(sources.env_config_path)
                .chain(sources.cli_config_path)
                .collect::<Vec<_>>()
        },
        |exclusive| vec![exclusive],
    );
    let files = paths
        .into_iter()
        .rev()
        .filter_map(|path| {
            let text = std::fs::read_to_string(&path).ok()?;
            Some((toml::from_str::<toml::Value>(&text).ok()?, path))
        })
        .collect::<Vec<_>>();
    let model = context.as_deref().map_or_else(
        || vec!["model"],
        |context| vec!["contexts", "entries", context, "model"],
    );
    let tables = [
        vec!["execution", "default_selection"],
        model.clone(),
        vec!["model"],
    ];
    let search = |selecting: &[&str]| {
        tables.iter().find_map(|table| {
            files.iter().find_map(|(root, path)| {
                let found = table.iter().try_fold(root, |value, key| value.get(key))?;
                selecting
                    .iter()
                    .any(|key| found.get(key).is_some())
                    .then(|| (table, path.clone()))
            })
        })
    };
    let (table, path) = search(&["profile", "provider_plugin_id", "model_id", "route"])
        .or_else(|| {
            search(&[
                "auth_profile",
                "auth_pool",
                "external_auth_binding",
                "settings",
            ])
        })
        .unwrap_or_else(|| (&model, crate::writable_config_path()));
    let table = table
        .iter()
        .map(|key| toml_edit::Key::new(*key).display_repr().into_owned())
        .collect::<Vec<_>>();
    (table.join("."), path)
}

/// Tell where the selection in effect comes from, for the setup screen and `bcode auth status`.
///
/// The first line is [`SelectionOrigin::describe`]. The lines that declare a remembered choice in
/// `bcode.toml` follow it.
///
/// # Errors
/// Returns an error when the runtime account registry cannot be read, or when a value cannot be
/// written as TOML.
pub fn explain(
    config: &BcodeConfig,
    environment: &impl ConfigEnvironment,
) -> Result<Vec<String>, ConfigError> {
    let origin = selection_origin(config, environment);
    let mut lines = vec![origin.describe(config)];
    let Some(selection) = config
        .startup_snapshot
        .as_deref()
        .filter(|_| origin == SelectionOrigin::Remembered)
    else {
        return Ok(lines);
    };
    let runtime = crate::try_load_runtime_auth_subscriptions()?;
    let account = selection
        .auth_profile
        .as_ref()
        .filter(|name| !config.auth.profiles.contains_key(*name))
        .and_then(|name| runtime.profiles.get(name));
    if let Some(declaration) = declaration(selection, account, None)? {
        lines.push("To make it declarative, add these lines to your configuration:".to_owned());
        lines.extend(declaration.lines().map(str::to_owned));
    }
    Ok(lines)
}

/// Provider, model and account in effect, for a sentence.
#[must_use]
pub fn selected(config: &BcodeConfig) -> String {
    let selection = config.resolved_model_selection();
    let mut text = selection
        .provider_plugin_id
        .unwrap_or_else(|| "no provider".to_owned());
    if let Some(model) = selection.model_id {
        text.push_str(" / ");
        text.push_str(&model);
    }
    if let Some(account) = selection.auth_profile {
        text.push_str(", account '");
        text.push_str(&account);
        text.push('\'');
    }
    text
}

/// The `bcode.toml` lines that select the same as `selection`, for `context` when there is one.
///
/// `account` declares the selected account; leave it out when the configuration has it already.
/// Returns `None` for a choice that reads its credential from an environment variable, which
/// configuration selects by the variable itself.
///
/// # Errors
/// Returns an error when a value cannot be written as TOML.
pub fn declaration(
    selection: &StartupSelection,
    account: Option<&RuntimeAuthProfile>,
    context: Option<&str>,
) -> Result<Option<String>, ConfigError> {
    if selection.environment_variable.is_some() {
        return Ok(None);
    }
    let mut lines = ConfigDocument::empty();
    let mut set = |keys: &[&str], value: &str| {
        let mut scoped = context.map_or_else(Vec::new, |name| vec!["contexts", "entries", name]);
        scoped.extend(keys);
        lines.set_str(&scoped, value)
    };
    set(
        &["model", "provider_plugin_id"],
        &selection.provider_plugin_id,
    )?;
    set(&["model", "model_id"], &selection.model_id)?;
    for (key, value) in [
        ("auth_profile", &selection.auth_profile),
        ("external_auth_binding", &selection.external_auth_binding),
    ] {
        if let Some(value) = value {
            set(&["model", key], value)?;
        }
    }
    for (key, value) in [
        ("base_url", &selection.base_url),
        ("dialect", &selection.dialect),
        ("auth_mode", &selection.auth_mode),
        ("catalog_provider_id", &selection.catalog_provider_id),
    ] {
        if let Some(value) = value {
            set(&["model", "settings", key], value)?;
        }
    }
    for (key, value) in &selection.settings {
        set(&["model", "settings", key], value)?;
    }
    if let (Some(name), Some(account)) = (&selection.auth_profile, account) {
        let table = ["auth", "profiles", name.as_str()];
        for (key, value) in [
            ("backend", &account.backend),
            ("provider_id", &account.provider_id),
            ("owner_plugin_id", &account.owner_plugin_id),
            ("scheme", &account.scheme),
        ] {
            set(&[&table[..], &[key]].concat(), value)?;
        }
        for (credential, mapping) in &account.map {
            for (key, value) in [("env", &mapping.env), ("key", &mapping.key)] {
                if let Some(value) = value {
                    set(&[&table[..], &["map", credential, key]].concat(), value)?;
                }
            }
        }
        let vault = account.vault.display().to_string();
        for (key, value) in [
            ("profile", Some(&account.storage_profile)),
            ("vault", Some(&vault)),
            ("device_seal", account.device_seal.as_ref()),
        ] {
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                set(&[&table[..], &["settings", key]].concat(), value)?;
            }
        }
    }
    Ok(Some(lines.render()))
}
