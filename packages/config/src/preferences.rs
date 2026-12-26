//! User preferences for which model a launch starts with.
//!
//! Only confirmed interactive choices may update history.
//! No project file or declarative configuration is a preference store.

mod resolution;
mod scope;
pub use resolution::{StartupSource, selected_startup};
pub(crate) use resolution::{apply, unusable_file};
mod store;
#[cfg(test)]
mod tests;

use crate::startup::{self, StartupSelection};
use crate::{ConfigEnvironment, ProcessConfigEnvironment};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub use scope::ProjectScope;

/// Which slot may supply a startup default. Missing slots never cascade.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartupMode {
    /// Use a pinned choice, independent of interactive history.
    Fixed,
    /// Use the most recent interactive success.
    Last,
    /// Use the narrowest matching project slot.
    PerProject,
    /// Require an interactive choice when configuration has no target.
    Ask,
}

/// A partial request constrains a single configured profile, never a search
/// through credentials, provider catalogs or environment defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Preference {
    /// Read the pre-policy startup.toml, only valid in the fixed slot.
    Legacy,
    /// Complete onboarding-compatible choice, including endpoint and source.
    Exact(Box<StartupSelection>),
    /// Exact account for a named preset. Older readers reject this variant rather
    /// than silently reverting to the preset's pool.
    Account {
        /// Preset supplying request settings and endpoint.
        model_profile: String,
        /// Provider owning the account.
        provider_plugin_id: String,
        /// Effective model at the time of the choice.
        model_id: String,
        /// Account to use without fallback.
        auth_profile: String,
    },
    /// Require exactly one matching complete model profile with a declared account or pool.
    Partial {
        /// Provider identity is always required.
        provider_plugin_id: String,
        /// Optional exact model ID.
        model_id: Option<String>,
        /// Optional exact account reference.
        auth_profile: Option<String>,
        /// Optional exact configured model profile name (including pools).
        model_profile: Option<String>,
        /// Never cross configuration contexts.
        context: Option<String>,
    },
}

impl From<StartupSelection> for Preference {
    fn from(value: StartupSelection) -> Self {
        Self::Exact(Box::new(value))
    }
}

/// All references are nonsecret. Presets and favorites are inert until selected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectionPreferences {
    /// Startup policy.
    pub mode: StartupMode,
    /// Scope to record on successful interactive changes in per-project mode.
    pub project_scope: ProjectScope,
    /// Pinned choice. Defaults to the separate legacy onboarding state.
    pub fixed: Option<Preference>,
    /// Most recent successful interactive choice.
    pub last: Option<Preference>,
    /// Choices keyed by [`ProjectScope::key`].
    pub projects: BTreeMap<String, Preference>,
    /// Ordered unique favorites.
    pub favorites: Vec<StartupSelection>,
    /// Named choices, not config overlays.
    pub presets: BTreeMap<String, StartupSelection>,
}

impl Default for SelectionPreferences {
    fn default() -> Self {
        Self {
            mode: StartupMode::Fixed,
            project_scope: ProjectScope::Directory,
            fixed: Some(Preference::Legacy),
            last: None,
            projects: BTreeMap::new(),
            favorites: Vec::new(),
            presets: BTreeMap::new(),
        }
    }
}

impl SelectionPreferences {
    /// Whether a choice holds provider settings, which older versions cannot read.
    fn has_settings(&self) -> bool {
        self.fixed
            .iter()
            .chain(&self.last)
            .chain(self.projects.values())
            .filter_map(|preference| match preference {
                Preference::Exact(choice) => Some(choice.as_ref()),
                _ => None,
            })
            .chain(&self.favorites)
            .chain(self.presets.values())
            .any(|choice| !choice.settings.is_empty())
    }
}

fn reference(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 1024
        && value.trim() == value
        && !value.chars().any(char::is_control)
}

impl Preference {
    fn valid(&self) -> bool {
        match self {
            Self::Legacy => false,
            Self::Exact(choice) => startup::validate(choice).is_ok(),
            Self::Account {
                model_profile,
                provider_plugin_id,
                model_id,
                auth_profile,
            } => [model_profile, provider_plugin_id, model_id, auth_profile]
                .into_iter()
                .all(|id| reference(id)),
            Self::Partial {
                provider_plugin_id,
                model_id,
                auth_profile,
                model_profile,
                context,
            } => {
                reference(provider_plugin_id)
                    && (model_id.is_some() || auth_profile.is_some() || model_profile.is_some())
                    && [model_id, auth_profile, model_profile, context]
                        .into_iter()
                        .flatten()
                        .all(|v| reference(v))
            }
        }
    }
}

impl SelectionPreferences {
    fn validate(&self) -> Result<(), String> {
        if self
            .fixed
            .as_ref()
            .is_some_and(|v| !matches!(v, Preference::Legacy) && !v.valid())
            || self
                .last
                .iter()
                .chain(self.projects.values())
                .any(|v| !v.valid())
            || self.projects.keys().any(|key| !scope::valid_key(key))
            || self.presets.keys().any(|key| !reference(key))
            || self
                .favorites
                .iter()
                .chain(self.presets.values())
                .any(|v| startup::validate(v).is_err())
            || self.favorites.len() > 256
            || self
                .favorites
                .iter()
                .enumerate()
                .any(|(i, v)| self.favorites[..i].contains(v))
        {
            return Err("invalid selection preference references".into());
        }
        Ok(())
    }

    /// Toggle an exact favorite, returning its new membership.
    pub fn toggle_favorite(&mut self, selection: StartupSelection) -> bool {
        if let Some(index) = self.favorites.iter().position(|v| v == &selection) {
            self.favorites.remove(index);
            false
        } else {
            self.favorites.push(selection);
            true
        }
    }

    /// Update history without changing the pinned default or startup policy.
    /// # Errors
    /// Returns an error for an invalid choice or unverifiable project boundary.
    pub fn remember(&mut self, cwd: &Path, choice: Preference) -> Result<(), String> {
        if !choice.valid() {
            return Err("invalid interactive choice".into());
        }
        if self.mode == StartupMode::PerProject {
            let key = self.project_scope.key(cwd)?;
            // A deliberate account pin must survive turns in the old session.
            if !matches!(self.projects.get(&key), Some(Preference::Account { .. })) {
                self.projects.insert(key, choice.clone());
            }
        }
        self.last = Some(choice);
        Ok(())
    }
}

/// State location under the selected user state root.
#[must_use]
pub fn path_with_environment(environment: &impl ConfigEnvironment) -> PathBuf {
    crate::default_state_dir_with_environment(environment).join("selection/preferences.json")
}

/// Read current policy without creating state.
/// # Errors
/// Returns an error for inaccessible, invalid or unsupported state.
pub fn load() -> Result<SelectionPreferences, String> {
    store::read(&path_with_environment(&ProcessConfigEnvironment))
}

/// Edit the latest preferences under the writer lock. Do not call recursively.
/// # Errors
/// Returns read, edit, validation, or publication failures.
pub fn update(
    edit: impl FnOnce(&mut SelectionPreferences) -> Result<(), String>,
) -> Result<(), String> {
    store::update(&path_with_environment(&ProcessConfigEnvironment), edit)
}

/// Call after interactive success, never on launch, preview or failure.
/// # Errors
/// Returns scope, validation or storage failures; the session need not be rolled back.
pub fn remember_interactive_success(
    cwd: &Path,
    selection: &StartupSelection,
) -> Result<(), String> {
    update(|prefs| prefs.remember(cwd, selection.clone().into()))
}
