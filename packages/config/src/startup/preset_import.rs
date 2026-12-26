//! Review an existing, already composed configuration without opening files, resolving
//! credentials or changing preferences. A preset is a target, not a copy of the profile.
use super::StartupSelection;
use crate::{BcodeConfig, ConfigEnvironmentSnapshot};
use std::collections::BTreeMap;

/// Which target in the current context should be reviewed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source<'a> {
    /// Effective declarative selection without environment overrides.
    Active,
    /// A named model profile (not an authentication profile).
    Profile(&'a str),
}

/// A review token contains only the normalized, non-secret references shown to the user.
/// Drop it to cancel. It cannot be constructed from untrusted serialized input.
#[derive(Debug, PartialEq, Eq)]
pub struct Review {
    name: String,
    profile: Option<String>,
    selection: StartupSelection,
}

/// Prepare one preview from a trusted configuration snapshot. Request settings, reasoning,
/// credentials and arbitrary provider settings are deliberately not part of a target.
///
/// # Errors
/// Rejects invalid preset names, a remembered startup choice as the active source, and
/// unresolved, unowned, pooled or unsupported selections rather than choosing one member,
/// copying secrets, or silently changing the account source.
pub fn preview(config: &BcodeConfig, source: Source<'_>, name: &str) -> Result<Review, String> {
    if name.is_empty()
        || name.len() > 1024
        || name.trim() != name
        || name.chars().any(char::is_control)
    {
        return Err("invalid preset name".into());
    }
    let (profile, target) = match source {
        Source::Active => {
            if config.startup_selection_applied {
                return Err("remembered choices are not configuration presets".into());
            }
            (
                None,
                config.resolved_model_selection_with_environment(&ConfigEnvironmentSnapshot::new(
                    BTreeMap::new(),
                    std::path::PathBuf::new(),
                )),
            )
        }
        Source::Profile(id) => (
            Some(id.to_owned()),
            config
                .resolved_model_profile(id)
                .ok_or("unknown model profile")?,
        ),
    };
    let provider = target.provider_plugin_id.ok_or("missing provider")?;
    let model_id = target.model_id.ok_or("missing model")?;
    if target.auth_pool.is_some() {
        return Err("account pools cannot be flattened to a preset".into());
    }
    match (&target.auth_profile, &target.external_auth_binding) {
        (Some(id), None)
            if config
                .auth
                .profiles
                .get(id)
                .and_then(|p| p.owner_plugin_id.as_ref())
                == Some(&provider) => {}
        (None, Some(_)) => {}
        _ => return Err("preset requires one explicit account belonging to the provider".into()),
    }
    let setting = |key: &str| target.settings.get(key).cloned();
    let selection = StartupSelection {
        provider_plugin_id: provider,
        model_id,
        base_url: setting("base_url"),
        dialect: setting("dialect"),
        auth_mode: setting("auth_mode"),
        catalog_provider_id: setting("catalog_provider_id"),
        auth_profile: target.auth_profile,
        external_auth_binding: target.external_auth_binding,
        environment_variable: None,
        environment_auth_provider: None,
        environment_method: None,
        environment_credential: None,
        context: config.active_context.clone(),
        settings: BTreeMap::new(),
    };
    super::validate(&selection).map_err(|_| "unsupported preset references")?;
    Ok(Review {
        name: name.to_owned(),
        profile,
        selection,
    })
}

impl Review {
    /// Destination name to display alongside the target before confirmation.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Show the entire target, including endpoint, account source and context.
    #[must_use]
    pub const fn selection(&self) -> &StartupSelection {
        &self.selection
    }

    /// After explicit approval, pass a freshly loaded snapshot and the latest presets
    /// inside the preference writer's locked update. Never switches the active selection.
    ///
    /// # Errors
    /// Fails without mutation on source drift or a destination name collision.
    pub fn confirm(
        self,
        current: &BcodeConfig,
        presets: &mut BTreeMap<String, StartupSelection>,
    ) -> Result<(), String> {
        let source = self
            .profile
            .as_deref()
            .map_or(Source::Active, Source::Profile);
        if preview(current, source, &self.name)? != self {
            return Err("preset target changed; review again".into());
        }
        match presets.entry(self.name) {
            std::collections::btree_map::Entry::Occupied(_) => Err("preset already exists".into()),
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(self.selection);
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> BcodeConfig {
        toml::from_str(
            r#"
[model]
profile = "fast"
[model.profiles.fast]
provider_plugin_id = "fixture"
model_id = "quick"
auth_profile = "mine"
[model.aliases.quick]
model_id = "actual"
[model.profiles.fast.settings]
base_url = "https://example.invalid/v1"
private = "do-not-copy"
[auth.profiles.mine]
backend = "sshenv"
owner_plugin_id = "fixture"
"#,
        )
        .unwrap()
    }

    #[test]
    fn reviewed_import_is_inert_collision_safe_and_does_not_copy_settings() {
        let config = fixture();
        let review = preview(&config, Source::Profile("fast"), "my preset").unwrap();
        let mut presets = BTreeMap::new();
        assert_eq!(review.selection().model_id, "actual");
        assert_eq!(review.selection().auth_profile.as_deref(), Some("mine"));
        assert!(!format!("{review:?}").contains("do-not-copy"));
        review.confirm(&config, &mut presets).unwrap();
        let before = presets.clone();
        let duplicate = preview(&config, Source::Active, "my preset").unwrap();
        assert!(duplicate.confirm(&config, &mut presets).is_err());
        assert_eq!(presets, before);
        assert_eq!(config, fixture());
    }

    #[test]
    fn drift_pool_and_unsafe_endpoint_fail_closed() {
        let mut config = fixture();
        let mut presets = BTreeMap::new();
        let review = preview(&config, Source::Active, "old").unwrap();
        config.model.aliases.get_mut("quick").unwrap().model_id = "other".into();
        assert!(review.confirm(&config, &mut presets).is_err());
        assert!(presets.is_empty());
        config.model.auth_pool = Some("pool".into());
        assert!(preview(&config, Source::Active, "pool").is_err());
        config.model.auth_pool = None;
        config
            .model
            .profiles
            .get_mut("fast")
            .unwrap()
            .settings
            .insert("base_url".into(), "https://secret@example.invalid/".into());
        assert!(preview(&config, Source::Active, "unsafe").is_err());
    }
}
