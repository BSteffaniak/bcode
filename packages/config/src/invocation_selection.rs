//! Invocation-only overrides, carried by the CLI inline layer, not declarative config.
use crate::{
    BcodeConfig, ConfigEnvironment, ConfigEnvironmentSnapshot, ConfigError, ConfigLoadOverrides,
};
use serde::{Deserialize, Serialize};
use toml::Value;

/// The model and the account that one launch chose (`--model`, `--account`), by name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Invocation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) auth_profile: Option<String>,
}

fn invalid(message: &str) -> ConfigError {
    ConfigError::Composition {
        message: message.to_owned(),
    }
}

/// Patch the local context definition first: the transported snapshot must still agree
/// with its context, including account qualification. Never interpret a file as CLI input.
pub fn apply(
    value: &mut Value,
    overrides: &ConfigLoadOverrides,
) -> Result<Option<Invocation>, ConfigError> {
    let Some(raw) = overrides
        .cli_config_toml
        .as_deref()
        .filter(|raw| raw.contains("invocation_selection"))
    else {
        return Ok(None);
    };
    let overlay: Value = toml::from_str(raw).map_err(|_| invalid("invalid invocation overlay"))?;
    let Some(selection) = overlay.get("invocation_selection") else {
        return Ok(None);
    };
    let selection: Invocation = selection
        .clone()
        .try_into()
        .map_err(|_| invalid("invalid invocation selection"))?;
    let root = value
        .as_table_mut()
        .ok_or_else(|| invalid("invalid configuration"))?;
    root.remove("invocation_selection");
    if let Some(execution) = root.get_mut("execution").and_then(Value::as_table_mut) {
        execution.remove("default_selection");
    }
    if let Some(context) = root
        .get("active_context")
        .and_then(Value::as_str)
        .map(str::to_owned)
    {
        let definition = root
            .get_mut("contexts")
            .and_then(|v| v.get_mut("entries"))
            .and_then(|v| v.get_mut(context.as_str()))
            .and_then(Value::as_table_mut)
            .ok_or_else(|| invalid("missing active context"))?;
        selection.patch(definition)?;
        crate::contexts::resolve(value)?;
    } else {
        selection.patch(root)?;
    }
    Ok(Some(selection))
}

impl Invocation {
    fn patch(&self, root: &mut toml::Table) -> Result<(), ConfigError> {
        let model = root
            .entry("model")
            .or_insert_with(|| Value::Table(toml::Table::new()))
            .as_table_mut()
            .ok_or_else(|| invalid("invalid model configuration"))?;
        if let Some(name) = model
            .get("profile")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            let profile = model
                .get_mut("profiles")
                .and_then(|v| v.get_mut(name.as_str()))
                .and_then(Value::as_table_mut)
                .ok_or_else(|| invalid("unknown model profile for invocation selection"))?;
            self.set_fields(profile)?;
        }
        self.set_fields(model)
    }

    fn set_fields(&self, table: &mut toml::Table) -> Result<(), ConfigError> {
        for (key, value) in [
            ("model_id", &self.model_id),
            ("auth_profile", &self.auth_profile),
        ] {
            if let Some(id) = value {
                if id.is_empty() || id.trim() != id || id.chars().any(char::is_control) {
                    return Err(invalid(
                        "expected a nonempty identifier without surrounding whitespace or controls",
                    ));
                }
                table.insert(key.to_owned(), Value::String(id.clone()));
            }
        }
        if self.auth_profile.is_some() {
            table.remove("auth_pool");
            table.remove("external_auth_binding");
        }
        Ok(())
    }

    pub(super) fn validate(
        &self,
        config: &BcodeConfig,
        environment: &impl ConfigEnvironment,
    ) -> Result<(), ConfigError> {
        let effective = config.resolved_model_selection_with_environment(environment);
        let intended =
            config.resolved_model_selection_with_environment(&ConfigEnvironmentSnapshot::new(
                std::collections::BTreeMap::new(),
                std::path::PathBuf::new(),
            ));
        let provider = effective.provider_plugin_id.as_deref().ok_or_else(|| {
            invalid("select a provider or model profile before overriding the model or account")
        })?;
        effective.validate_selection().map_err(|_| {
            invalid("model override requires a complete provider and model selection")
        })?;
        if intended.provider_plugin_id != effective.provider_plugin_id
            || (self.model_id.is_some() && intended.model_id != effective.model_id)
        {
            return Err(invalid(
                "environment conflicts with explicit model selection",
            ));
        }
        if self.model_id.is_some() {
            let declared = config
                .model
                .profile
                .as_ref()
                .and_then(|name| config.model.profiles.get(name))
                .map(|profile| profile.provider_plugin_id.as_str())
                .or(config.model.provider_plugin_id.as_deref());
            if declared.is_some_and(|id| id != provider) {
                return Err(invalid(
                    "select the destination provider profile before using a cross-provider alias",
                ));
            }
        }
        if self.auth_profile.is_some() {
            let owner = intended
                .auth_profile
                .as_ref()
                .and_then(|id| config.auth.profiles.get(id))
                .and_then(|profile| profile.owner_plugin_id.as_deref());
            if owner != Some(provider) || intended.auth_profile != effective.auth_profile {
                return Err(invalid(
                    "account must belong to the selected provider and not conflict with environment overrides",
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_cannot_request_an_override_and_incompatible_accounts_are_rejected() {
        let raw = r#"
[model]
provider_plugin_id = "test.provider"
model_id = "original"
[auth.profiles.wrong]
backend = "sshenv"
owner_plugin_id = "other.provider"
[invocation_selection]
model_id = "ignored"
"#;
        let env = ConfigEnvironmentSnapshot::isolated(tempfile::tempdir().unwrap().path());
        let mut layers = ConfigLoadOverrides {
            env_config_toml: Some(raw.to_owned()),
            ..ConfigLoadOverrides::default()
        };
        let load = |layers: &ConfigLoadOverrides| {
            crate::load_config_from_paths_with_overrides_and_environment(&[], layers, &env)
        };
        assert_eq!(
            load(&layers).unwrap().model.model_id.as_deref(),
            Some("original")
        );
        for id in ["wrong", "unknown", " "] {
            layers.cli_config_toml =
                Some(format!("[invocation_selection]\nauth_profile = \"{id}\""));
            assert!(load(&layers).is_err());
        }
        layers.cli_config_toml = Some("[invocation_selection]\nmodel_id = \"new\"".into());
        assert_eq!(
            load(&layers).unwrap().model.model_id.as_deref(),
            Some("new")
        );
    }
}
