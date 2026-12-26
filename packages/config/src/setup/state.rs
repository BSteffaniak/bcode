//! Where a setup command saves its choice when the user's configuration file is read-only.

use super::SetupResult;
use crate::startup::{self, SelectionOrigin, StartupSelection};
use crate::{BcodeConfig, ConfigError, ProcessConfigEnvironment, RuntimeAuthProfile};
use std::path::PathBuf;

/// A choice that a setup command saved in state, since the configuration file is read-only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedInState {
    /// The read-only configuration file.
    pub config_path: PathBuf,
    /// `startup.toml`, which holds the choice.
    pub choice_path: PathBuf,
    /// Where the account is: the runtime account registry, or `None` for an account that the
    /// configuration declares.
    pub account_path: Option<PathBuf>,
    /// What new sessions start with now; [`SelectionOrigin::Remembered`] is the saved choice.
    pub origin: SelectionOrigin,
    /// The selection in effect, in words.
    pub in_effect: String,
    /// The `bcode.toml` lines that declare the choice.
    pub declaration: String,
    /// Whether the choice has settings that older versions refuse to read.
    pub needs_new_version: bool,
}

impl SavedInState {
    /// Tell the user where the choice is, whether it is in effect, and how to declare it.
    #[must_use]
    pub fn messages(&self) -> Vec<String> {
        let mut messages = vec![format!(
            "{} is read-only and was not changed.",
            self.config_path.display()
        )];
        if let Some(path) = &self.account_path {
            messages.push(format!("Account saved in {}", path.display()));
        }
        messages.push(format!("Choice saved in {}", self.choice_path.display()));
        messages.push(self.effect());
        if self.needs_new_version {
            messages.push(format!(
                "An older Bcode cannot read this choice. Delete {} before you go back to one.",
                self.choice_path.display()
            ));
        }
        messages.push(format!(
            "To make it declarative, {} your configuration:",
            if self.origin == SelectionOrigin::Configuration {
                "replace the model selection by these lines in"
            } else {
                "add these lines to"
            }
        ));
        messages.extend(self.declaration.lines().map(str::to_owned));
        messages
    }

    /// Whether new sessions use the choice, and otherwise what they use instead.
    #[must_use]
    pub fn effect(&self) -> String {
        let instead = |what: &str| {
            format!(
                "It is not in effect: {what} wins and selects {}.",
                self.in_effect
            )
        };
        match &self.origin {
            SelectionOrigin::Remembered => "New sessions use it.".to_owned(),
            SelectionOrigin::Configuration => instead("your configuration"),
            SelectionOrigin::Environment {
                variable: Some(variable),
            } => instead(&format!("the environment variable {variable}")),
            SelectionOrigin::Environment { variable: None } => {
                instead("the environment or a command-line option")
            }
            SelectionOrigin::Unusable { path } => format!(
                "It is not in effect. {}",
                startup::unusable(path, "it is damaged or from another version of Bcode")
            ),
            SelectionOrigin::Preference | SelectionOrigin::Nothing => {
                "It is not in effect: your startup preference decides. Change it with /model-defaults."
                    .to_owned()
            }
        }
    }
}

/// Remember `selection` in `startup.toml`, for a setup command whose file is read-only.
///
/// The selected account must be in the runtime account registry or in the configuration already.
/// Configuration that selects a model still wins; the result says so.
///
/// # Errors
///
/// * The configuration selects a context. Its accounts must be declared, so nothing is saved.
/// * The account is unknown or belongs to another provider plugin.
/// * The selection has a value that state must not hold, for example an address with a password.
/// * The configuration or the state cannot be read, or the state cannot be written.
pub fn remember_selection(selection: &StartupSelection) -> Result<SetupResult, ConfigError> {
    remember(selection, None)
}

pub(super) fn remember_with_account(
    selection: &StartupSelection,
    account: RuntimeAuthProfile,
) -> Result<SetupResult, ConfigError> {
    remember(selection, Some(account))
}

fn remember(
    selection: &StartupSelection,
    account: Option<RuntimeAuthProfile>,
) -> Result<SetupResult, ConfigError> {
    let config_path = crate::writable_config_path();
    let config = crate::load_config()?;
    if let Some(context) = &config.active_context {
        let lines =
            startup::declaration(selection, account.as_ref(), Some(context))?.unwrap_or_default();
        return Err(refused(format!(
            "{} is read-only, and the context '{context}' is selected. A context uses only accounts that the configuration declares, so nothing was saved. Add these lines to your configuration:\n{lines}",
            config_path.display()
        )));
    }
    startup::validate(selection).map_err(|_| {
        refused(
            "The choice was not saved: its model, address or settings cannot be kept in Bcode's state. Declare them in your configuration."
                .to_owned(),
        )
    })?;
    // Fail on damaged state before the account is saved.
    startup::load_to_replace()?;
    let account = save_account(&config, selection, account)?;
    let choice_path = startup::save(selection).map_err(|error| refused(error.to_string()))?;
    let config = crate::load_config()?;
    let mut origin = startup::selection_origin(&config, &ProcessConfigEnvironment);
    if origin == SelectionOrigin::Remembered
        && config.startup_snapshot.as_deref() != Some(selection)
    {
        origin = SelectionOrigin::Preference;
    }
    Ok(SetupResult {
        path: choice_path.clone(),
        selection_notes: Vec::new(),
        saved_in_state: Some(SavedInState {
            config_path,
            choice_path,
            account_path: account
                .is_some()
                .then(crate::runtime_auth_subscriptions_path),
            in_effect: startup::selected(&config),
            origin,
            declaration: startup::declaration(selection, account.as_ref(), None)?
                .unwrap_or_default(),
            needs_new_version: !selection.settings.is_empty(),
        }),
    })
}

/// Make sure that the selected account exists. Returns it unless the configuration declares it.
fn save_account(
    config: &BcodeConfig,
    selection: &StartupSelection,
    account: Option<RuntimeAuthProfile>,
) -> Result<Option<RuntimeAuthProfile>, ConfigError> {
    let Some(name) = &selection.auth_profile else {
        return Ok(None);
    };
    let plugin = &selection.provider_plugin_id;
    let foreign = || {
        refused(format!(
            "Account '{name}' belongs to another provider than {plugin}; nothing was saved. Choose another name."
        ))
    };
    if let Some(declared) = config.auth.profiles.get(name) {
        return match &declared.owner_plugin_id {
            Some(owner) if owner != plugin => Err(foreign()),
            _ => Ok(None),
        };
    }
    let path = crate::runtime_auth_subscriptions_path();
    let _lock = crate::lock_auth_subscriptions(&path)?;
    let mut registry = crate::read_auth_subscriptions_for_update(&path)?;
    let existing = registry.profiles.get(name);
    if existing.is_some_and(|existing| &existing.owner_plugin_id != plugin) {
        return Err(foreign());
    }
    let Some(account) = account else {
        return existing.cloned().map(Some).ok_or_else(|| {
            refused(format!(
                "Account '{name}' is not registered; nothing was selected. Sign in again."
            ))
        });
    };
    if existing != Some(&account) {
        registry.profiles.insert(name.clone(), account.clone());
        crate::write_runtime_auth_subscriptions(&path, &registry)?;
    }
    Ok(Some(account))
}

const fn refused(message: String) -> ConfigError {
    ConfigError::Composition { message }
}
