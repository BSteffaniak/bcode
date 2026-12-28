//! Settings of the plugin. They hold no secrets, and none are taken from the environment.
use crate::server::{Launch, OpenCodeError};
use crate::{AUTH_PROVIDER_ID, PLUGIN_ID};
use bcode_harness_models::{HarnessAuthCustody, HarnessInstance};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Limit of the start of a server and of one request.
const TIMEOUT: Duration = Duration::from_secs(30);
/// Limit of an operation that starts a server, with everything it asks that server. The host allows
/// 30 seconds, so that it still learns how the operation ended.
const OPERATION_TIMEOUT: Duration = Duration::from_secs(25);

/// Plugin settings under `plugins.config."bcode.opencode-harness"`.
#[derive(Debug, Default, Deserialize)]
pub struct Config {
    /// Settings per configured instance.
    #[serde(default)]
    pub instances: BTreeMap<String, InstanceConfig>,
    /// Where the host lets this plugin keep files that it can make again.
    #[serde(skip)]
    pub state_root: Option<PathBuf>,
}

/// Settings of one instance. Program and data directory must be those of the instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceConfig {
    /// Absolute path of the program.
    pub executable: String,
    /// `OpenCode`'s data directory, which keeps its accounts and conversations.
    pub data_dir: String,
    /// Agent of new conversations. Without it, `OpenCode`'s own default is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Keep accounts and conversations in a database of Bcode's own, which the user's `OpenCode`
    /// does not open.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub own_database: bool,
    /// Load the `OpenCode` configuration of a project, with its plugins, MCP servers and formatters.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub project_config: bool,
}

impl InstanceConfig {
    /// Check these settings against the instance that they belong to.
    ///
    /// # Errors
    /// * `Configuration` if they name another program or data directory.
    pub fn validate_for(&self, instance: &HarnessInstance) -> Result<(), OpenCodeError> {
        let own = (&self.executable, &self.data_dir);
        if own == (&instance.executable, &instance.config_namespace) {
            Ok(())
        } else {
            Err(OpenCodeError::Configuration)
        }
    }
}

impl Config {
    /// Read the settings that the host resolved.
    ///
    /// # Errors
    /// * `Configuration` if they do not have this shape.
    pub fn from_context(
        context: &bcode_plugin_sdk::ProductInvocationContext,
    ) -> Result<Self, OpenCodeError> {
        let mut config = context
            .config
            .typed_or_default::<Self>()
            .map_err(|_| OpenCodeError::Configuration)?;
        config.state_root.clone_from(&context.config.state_root);
        Ok(config)
    }

    /// Check the settings of `instance`, if there are any.
    ///
    /// # Errors
    /// See [`InstanceConfig::validate_for`].
    pub fn validate_instance(&self, instance: &HarnessInstance) -> Result<(), OpenCodeError> {
        self.instances
            .get(&instance.instance_id)
            .map_or(Ok(()), |settings| settings.validate_for(instance))
    }

    /// The configured agent of `instance`.
    #[must_use]
    pub fn agent(&self, instance: &HarnessInstance) -> Option<&str> {
        self.instances.get(&instance.instance_id)?.agent.as_deref()
    }

    /// How to start `OpenCode` for one operation of `instance` in `working_directory`.
    ///
    /// # Errors
    /// * `Configuration` for another plugin or sign-in, or paths that `OpenCode` cannot use.
    pub fn launch(
        &self,
        instance: &HarnessInstance,
        working_directory: &str,
    ) -> Result<Launch, OpenCodeError> {
        let mut launch = launch(instance, working_directory)?;
        launch.state_root.clone_from(&self.state_root);
        if let Some(settings) = self.instances.get(&instance.instance_id) {
            launch.own_database = settings.own_database;
            launch.project_config = settings.project_config;
        }
        Ok(launch)
    }
}

/// How to start `OpenCode` for `instance` in `working_directory`, without optional settings.
///
/// # Errors
/// * `Configuration` for another plugin or sign-in, or paths that `OpenCode` cannot use.
fn launch(instance: &HarnessInstance, working_directory: &str) -> Result<Launch, OpenCodeError> {
    let auth = &instance.auth;
    if instance.plugin_id != PLUGIN_ID
        || auth.provider_id != AUTH_PROVIDER_ID
        || auth.custody != HarnessAuthCustody::NativeManaged
        || auth.credential_namespace != instance.config_namespace
        || !Path::new(&instance.executable).is_absolute()
    {
        return Err(OpenCodeError::Configuration);
    }
    let launch = Launch {
        executable: PathBuf::from(&instance.executable),
        data_directory: PathBuf::from(&instance.config_namespace),
        working_directory: PathBuf::from(working_directory),
        timeout: TIMEOUT,
        deadline: Some(Instant::now() + OPERATION_TIMEOUT),
        own_database: false,
        project_config: false,
        state_root: None,
    };
    launch.data_home()?;
    Ok(launch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::instance;

    #[test]
    fn settings_belong_to_the_instance_they_name() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "instances": { "opencode": {
                "executable": "/bin/opencode",
                "data_dir": "/home/user/.local/share/opencode",
                "agent": "writer",
                "own_database": true,
            }}
        }))
        .unwrap();
        let mut instance = instance();
        config.validate_instance(&instance).unwrap();
        assert_eq!(config.agent(&instance), Some("writer"));
        let launch = config.launch(&instance, "/work").unwrap();
        assert!(launch.own_database && !launch.project_config);
        instance.executable = "/other/opencode".into();
        assert_eq!(
            config.validate_instance(&instance),
            Err(OpenCodeError::Configuration)
        );
    }

    #[test]
    fn a_data_directory_that_opencode_cannot_be_given_is_refused() {
        let mut instance = instance();
        assert!(launch(&instance, "/work").is_ok());
        for directory in ["/home/user/.local/share/other", "opencode"] {
            instance.config_namespace = directory.into();
            instance.auth.credential_namespace = directory.into();
            assert!(launch(&instance, "/work").is_err(), "{directory}");
        }
    }
}
