//! Apply preferences only at the initiating load boundary, never during wire decode.
use super::{Preference, SelectionPreferences, StartupMode, path_with_environment, scope, store};
use crate::startup::{self, StartupSelection, StartupStateError};
use crate::{BcodeConfig, ConfigEnvironment, ConfigLoadOverrides, ProcessConfigEnvironment};

/// Local outcome; an unavailable preference is not permission to choose a different route.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum StartupSource {
    /// No applicable choice, or a transported snapshot without local provenance.
    #[default]
    Unset,
    /// Explicit layers or an effective configuration/environment selection won.
    Configured,
    /// Compatibility fallback for existing onboarding state.
    Legacy,
    /// Pinned user preference.
    Fixed,
    /// Most recent successful interactive choice.
    Last,
    /// Matching project key, not a raw path.
    Project(String),
    /// Interactive selection requested.
    Ask,
    /// Unreadable, invalid, stale or ambiguous preference. No fallback attempted.
    Unavailable,
}

impl StartupSource {
    /// Describe the initiating selection without exposing account or project identifiers.
    /// # Errors
    /// Returns actionable guidance if an implicit model launch must stop.
    pub const fn launch_description(&self) -> Result<&'static str, &'static str> {
        match self {
            Self::Unset => Ok("No startup preference applied"),
            Self::Configured => Ok("Startup model: configuration or environment"),
            Self::Legacy => Ok("Startup model: saved onboarding choice"),
            Self::Fixed => Ok("Startup model: fixed preference"),
            Self::Last => Ok("Startup model: last successful interactive use"),
            Self::Project(_) => Ok("Startup model: project preference"),
            Self::Ask => Err(
                "Startup preference is Ask. Choose a model explicitly with --profile <name> before starting chat.",
            ),
            Self::Unavailable => Err(
                "Startup preference unavailable. Repair the saved selection or specify --profile <name>. No fallback was selected.",
            ),
        }
    }
}

impl SelectionPreferences {
    fn slot(
        &self,
        environment: &impl ConfigEnvironment,
    ) -> Result<(StartupSource, &Preference), StartupSource> {
        match self.mode {
            StartupMode::Ask => Err(StartupSource::Ask),
            StartupMode::Fixed => match &self.fixed {
                Some(choice @ Preference::Legacy) => Ok((StartupSource::Legacy, choice)),
                Some(choice) => Ok((StartupSource::Fixed, choice)),
                None => Err(StartupSource::Unset),
            },
            StartupMode::Last => self
                .last
                .as_ref()
                .map(|v| (StartupSource::Last, v))
                .ok_or(StartupSource::Unset),
            StartupMode::PerProject => scope::matching_keys(&environment.current_dir())
                .map_err(|_| StartupSource::Unavailable)?
                .into_iter()
                .find_map(|key| {
                    self.projects
                        .get(&key)
                        .map(|choice| (StartupSource::Project(key), choice))
                })
                .ok_or(StartupSource::Unset),
        }
    }
}

fn exact(
    choice: &Preference,
    environment: &impl ConfigEnvironment,
) -> Result<Option<StartupSelection>, StartupStateError> {
    match choice {
        Preference::Legacy => startup::load_from(&startup::path_with_environment(environment)),
        Preference::Exact(value) => Ok(Some((**value).clone())),
        Preference::Partial { .. } | Preference::Account { .. } => {
            Err(StartupStateError::InvalidState)
        }
    }
}

/// Recheck the same policy slot for provider-owned authentication. A profile-only
/// selection uses normal configured authentication and has no onboarding source.
/// # Errors
/// Returns an error for damaged or changed state, never a different fallback.
pub fn selected_startup(
    config: &BcodeConfig,
) -> Result<Option<StartupSelection>, StartupStateError> {
    recheck(config, &ProcessConfigEnvironment)
}

pub(super) fn recheck(
    config: &BcodeConfig,
    environment: &impl ConfigEnvironment,
) -> Result<Option<StartupSelection>, StartupStateError> {
    if !config.startup_selection_applied {
        return Ok(None);
    }
    let prefs = store::read(&path_with_environment(environment))
        .map_err(|_| StartupStateError::InvalidState)?;
    let (source, choice) = prefs
        .slot(environment)
        .map_err(|_| StartupStateError::InvalidState)?;
    if source != config.startup_source {
        return Err(StartupStateError::InvalidState);
    }
    let selection = exact(choice, environment)?;
    if selection.as_ref() != config.startup_snapshot.as_deref() {
        return Err(StartupStateError::InvalidState);
    }
    Ok(selection)
}

/// The file that makes the startup choice [`StartupSource::Unavailable`], unless the preference in
/// it only names something that is gone.
pub fn unusable_file(environment: &impl ConfigEnvironment) -> Option<std::path::PathBuf> {
    let preferences = path_with_environment(environment);
    let Ok(stored) = store::read(&preferences) else {
        return Some(preferences);
    };
    matches!(
        stored.slot(environment),
        Ok((StartupSource::Legacy, Preference::Legacy))
    )
    .then(|| startup::path_with_environment(environment))
}

fn resolve_profile(config: &BcodeConfig, preference: &Preference) -> Option<String> {
    let Preference::Partial {
        provider_plugin_id,
        model_id,
        auth_profile,
        model_profile,
        context,
    } = preference
    else {
        return None;
    };
    if context != &config.active_context {
        return None;
    }
    let mut matches = config.model.profiles.keys().filter(|name| {
        if model_profile
            .as_ref()
            .is_some_and(|requested| requested != *name)
        {
            return false;
        }
        let Some(target) = config.resolved_model_profile(name) else {
            return false;
        };
        target.provider_plugin_id.as_ref() == Some(provider_plugin_id)
            && target.model_id.as_deref().is_some_and(super::reference)
            && (model_id.is_none() || target.model_id == *model_id)
            && (auth_profile.is_none() || target.auth_profile == *auth_profile)
    });
    // Count every matching profile before checking readiness. A stale account
    // must not silently disambiguate a request in favor of another account.
    let name = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let target = config.resolved_model_profile(name)?;
    let account_exists = |id: &str| {
        config
            .auth
            .profiles
            .get(id)
            .is_some_and(|account| super::reference(id) && super::reference(&account.backend))
    };
    match (target.auth_profile, target.auth_pool) {
        (Some(id), None) if account_exists(&id) => Some(name.clone()),
        (None, Some(id)) => {
            let pool = config.auth.pools.get(&id)?;
            // A named pool is itself a choice. Never turn a single-account
            // constraint into consent for a pool or accept an unrelated pool.
            (auth_profile.is_none()
                && super::reference(&id)
                && pool
                    .provider_plugin_id
                    .as_ref()
                    .is_none_or(|owner| owner == provider_plugin_id)
                && !pool.profiles.is_empty()
                && pool.profiles.iter().all(|member| account_exists(member)))
            .then(|| name.clone())
        }
        _ => None,
    }
}

impl Preference {
    /// Choose a declared provider-owned account for a named model preset.
    /// # Errors
    /// Returns an error for scoped, missing, incomplete or incompatible choices.
    pub fn account(config: &BcodeConfig, profile: &str, account: &str) -> Result<Self, String> {
        const ERROR: &str = "Choose a complete model profile and an account owned by its provider outside an active context.";
        let target = config.resolved_model_profile(profile).ok_or(ERROR)?;
        let choice = Self::Account {
            model_profile: profile.into(),
            provider_plugin_id: target.provider_plugin_id.ok_or(ERROR)?,
            model_id: target.model_id.ok_or(ERROR)?,
            auth_profile: account.into(),
        };
        choice.account_target(config).ok_or(ERROR)?;
        Ok(choice)
    }

    fn account_target(&self, config: &BcodeConfig) -> Option<()> {
        let Self::Account {
            model_profile,
            provider_plugin_id,
            auth_profile,
            ..
        } = self
        else {
            return None;
        };
        let profile = config.model.profiles.get(model_profile)?;
        let account = config.auth.profiles.get(auth_profile)?;
        (self.valid()
            && config.active_context.is_none()
            && profile.provider_plugin_id == *provider_plugin_id
            && account.owner_plugin_id.as_ref() == Some(provider_plugin_id)
            && super::reference(&account.backend))
        .then_some(())
    }

    fn apply_account(
        &self,
        config: &mut BcodeConfig,
        environment: &impl ConfigEnvironment,
    ) -> Option<()> {
        let Self::Account {
            model_profile,
            provider_plugin_id,
            model_id,
            auth_profile,
        } = self
        else {
            return None;
        };
        self.account_target(config)?;
        // Change the invocation snapshot, never the declarative profile on disk.
        let mut candidate = config.clone();
        let profile = candidate.model.profiles.get_mut(model_profile)?;
        profile.auth_pool = None;
        profile.auth_profile = Some(auth_profile.clone());
        candidate.model.profile = Some(model_profile.clone());
        // As `--account` does, so that both have the same provenance and replay.
        candidate.model.auth_profile = Some(auth_profile.clone());
        let effective = candidate.resolved_model_selection_with_environment(environment);
        if effective.provider_plugin_id.as_ref() != Some(provider_plugin_id)
            || effective.model_id.as_ref() != Some(model_id)
            || effective.auth_profile.as_ref() != Some(auth_profile)
            || effective.auth_pool.is_some()
            || effective.external_auth_binding.is_some()
        {
            return None;
        }
        *config = candidate;
        Some(())
    }
}

/// Whether no layer but the file that `BCODE_CONFIG` names is given. That file is the user's
/// configuration, so a choice may apply when it selects nothing itself.
fn only_environment_file(overrides: &ConfigLoadOverrides) -> bool {
    let mut others = overrides.clone();
    others.env_config_path = None;
    others.is_empty()
}

fn decide(
    config: &mut BcodeConfig,
    overrides: &ConfigLoadOverrides,
    environment: &impl ConfigEnvironment,
) -> Result<(StartupSource, Option<StartupSelection>), StartupSource> {
    if !only_environment_file(overrides)
        || config.active_context.is_some()
        || config.execution.default_selection.is_some()
        || startup::has_selection(config, environment)
    {
        return Err(StartupSource::Configured);
    }
    let prefs =
        store::read(&path_with_environment(environment)).map_err(|_| StartupSource::Unavailable)?;
    let (source, choice) = prefs.slot(environment)?;
    if let Preference::Account {
        provider_plugin_id, ..
    } = choice
    {
        if crate::model_id_and_source_from_config_environment(environment, provider_plugin_id)
            .is_some()
        {
            return Err(StartupSource::Configured);
        }
        choice
            .apply_account(config, environment)
            .ok_or(StartupSource::Unavailable)?;
        return Ok((source, None));
    }
    if let Preference::Partial {
        provider_plugin_id, ..
    } = choice
    {
        if crate::model_id_and_source_from_config_environment(environment, provider_plugin_id)
            .is_some()
        {
            return Err(StartupSource::Configured);
        }
        let name = resolve_profile(config, choice).ok_or(StartupSource::Unavailable)?;
        config.model.profile = Some(name);
        return Ok((source, None));
    }
    let selection = exact(choice, environment)
        .map_err(|_| StartupSource::Unavailable)?
        .ok_or(StartupSource::Unset)?;
    if crate::model_id_and_source_from_config_environment(
        environment,
        &selection.provider_plugin_id,
    )
    .is_some()
    {
        return Err(StartupSource::Configured);
    }
    if !startup::apply_fallback(config, &selection, environment) {
        return Err(StartupSource::Unavailable);
    }
    Ok((source, Some(selection)))
}

pub fn apply(
    config: &mut BcodeConfig,
    overrides: &ConfigLoadOverrides,
    environment: &impl ConfigEnvironment,
) -> Option<StartupSelection> {
    let (source, selection) =
        decide(config, overrides, environment).unwrap_or_else(|source| (source, None));
    config.startup_source = source;
    config.startup_snapshot = selection.clone().map(Box::new);
    selection
}
