//! The plugin's configuration, `[plugins.config."bcode.workflow"]`.

use std::path::PathBuf;

use bcode_workflow::models::ConfiguredBinding;
use bcode_workflow::webhook::WebhookConfig;
use bcode_workflow_plugin_models::WORKFLOW_PLUGIN_ID;
use serde::Deserialize;

/// Lease lifetime when the configuration names none.
pub const DEFAULT_LEASE_TTL_MS: u64 = 30_000;

/// How long an activated plugin waits before it starts driving runs, unless a service call
/// arrives first. Only the registered daemon starts on its own; see
/// [`Autostart::WhenDaemon`](crate::host::Autostart::WhenDaemon).
pub const DEFAULT_START_DELAY_MS: u64 = 1_500;

/// The workflow plugin's settings.
///
/// ```toml
/// [plugins.config."bcode.workflow"]
/// host = true                        # drive runs and triggers in this daemon
/// lease_ttl_ms = 30000               # how long a run survives a silent daemon
/// repositories = ["/srv/workflows"]  # extra discovery roots (definition directories)
/// trigger_workspaces = ["/src/app"]  # workspaces whose own definitions' triggers run
///
/// [[plugins.config."bcode.workflow".bindings]]
/// workflow = "nightly-check"
/// kind = "cron"
/// config = { schedule = "0 3 * * *" }
///
/// [plugins.config."bcode.workflow".webhook]
/// enabled = true                     # loopback listener for `signal` bindings
/// bind = "127.0.0.1:8787"
/// token_env = "BCODE_WEBHOOK_TOKEN"
///
/// [plugins.config."bcode.workflow".tools]
/// max_spawn_depth = 3                # agents nested through workflow.spawn
/// max_spawn_tasks = 64               # tasks (map elements included) per workflow.spawn
/// max_wait_ms = 1800000              # longest wait of workflow.run and workflow.spawn
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorkflowConfig {
    /// Run the engine in this process. When false the service answers
    /// [`unavailable`](bcode_workflow_plugin_models::error::UNAVAILABLE) and nothing runs here;
    /// other daemons sharing the store still drive its runs.
    pub host: bool,
    /// The run and trigger lease lifetime, in milliseconds.
    pub lease_ttl_ms: u64,
    /// See [`DEFAULT_START_DELAY_MS`].
    pub start_delay_ms: u64,
    /// The store's directory; `<state dir>/workflow` when absent.
    pub state_dir: Option<PathBuf>,
    /// Extra discovery roots, scanned for every catalog at repository precedence.
    pub repositories: Vec<PathBuf>,
    /// Workspaces whose `.bcode/workflows` and `workflows` definitions have their triggers
    /// bound. Triggers in the configured, user and repository roots are always bound.
    ///
    /// All of them share one catalog. A name defined in the `.bcode/workflows` of two workspaces,
    /// or in the `workflows` of two, is ambiguous, and neither definition's triggers are bound. A
    /// definition in any `.bcode/workflows` shadows one of the same name in any `workflows`.
    pub trigger_workspaces: Vec<PathBuf>,
    /// Trigger bindings added to catalog workflows.
    ///
    /// A workspace's own workflow is found only when [`Self::trigger_workspaces`] lists the
    /// workspace; a binding of a workflow that is not found never runs.
    pub bindings: Vec<ConfiguredBinding>,
    /// The loopback webhook listener, which the hosting engine runs while it is up. Off by
    /// default.
    pub webhook: WebhookConfig,
    /// Limits of the agent tools.
    pub tools: ToolsConfig,
}

/// Default of [`ToolsConfig::max_spawn_depth`].
pub const DEFAULT_MAX_SPAWN_DEPTH: u32 = 3;

/// Default of [`ToolsConfig::max_spawn_tasks`].
pub const DEFAULT_MAX_SPAWN_TASKS: usize = 64;

/// Default of [`ToolsConfig::max_wait_ms`]: thirty minutes.
pub const DEFAULT_MAX_WAIT_MS: u64 = 30 * 60 * 1000;

/// Limits of the agent tools, `[plugins.config."bcode.workflow".tools]`.
///
/// Child runs started with `workflow.run` from a workflow step are governed by the run's own
/// admission limits (`max_depth`, `max_descendants`); these govern what the tools add on top.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolsConfig {
    /// How deeply agents may nest through `workflow.spawn`: an agent step's session may spawn
    /// only while it has fewer agent ancestors (itself included) than this. Only its own run is
    /// counted, so agents in a child run start over.
    pub max_spawn_depth: u32,
    /// Tasks one `workflow.spawn` call may add, counting each map element.
    pub max_spawn_tasks: usize,
    /// The longest a tool waits for a run or a join, in milliseconds; longer requested waits
    /// are cut to it.
    pub max_wait_ms: u64,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            max_spawn_depth: DEFAULT_MAX_SPAWN_DEPTH,
            max_spawn_tasks: DEFAULT_MAX_SPAWN_TASKS,
            max_wait_ms: DEFAULT_MAX_WAIT_MS,
        }
    }
}

impl Default for WorkflowConfig {
    fn default() -> Self {
        Self {
            host: true,
            lease_ttl_ms: DEFAULT_LEASE_TTL_MS,
            start_delay_ms: DEFAULT_START_DELAY_MS,
            state_dir: None,
            repositories: Vec::new(),
            trigger_workspaces: Vec::new(),
            bindings: Vec::new(),
            webhook: WebhookConfig::default(),
            tools: ToolsConfig::default(),
        }
    }
}

impl WorkflowConfig {
    /// The plugin's section of the process's bcode configuration; defaults when there is none.
    ///
    /// # Errors
    ///
    /// * When the configuration cannot be loaded or the section does not match
    ///   [`WorkflowConfig`].
    pub fn load() -> Result<Self, String> {
        let config = bcode_config::load_config().map_err(|error| error.to_string())?;
        config.plugins.config.get(WORKFLOW_PLUGIN_ID).map_or_else(
            || Ok(Self::default()),
            |value| {
                value.clone().try_into().map_err(|error: toml::de::Error| {
                    format!("[plugins.config.\"{WORKFLOW_PLUGIN_ID}\"]: {error}")
                })
            },
        )
    }

    /// The store's directory.
    #[must_use]
    pub fn state_dir(&self) -> PathBuf {
        self.state_dir
            .clone()
            .unwrap_or_else(|| bcode_config::default_state_dir().join("workflow"))
    }
}

/// The keymap scope prefix of the workflow UI.
const UI_SCOPE_PREFIX: &str = "workflows.";

/// The workflow UI's keybinding overrides, `[tui.keybindings.scopes."workflows.*"]` in bcode's
/// configuration; none when it cannot be loaded.
#[must_use]
pub fn ui_keymap_overrides()
-> std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>> {
    bcode_config::load_config().map_or_default(|config| {
        config
            .tui
            .keybindings
            .scopes
            .into_iter()
            .filter(|(scope, _)| scope.starts_with(UI_SCOPE_PREFIX))
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_section_reads_with_defaults_for_what_it_omits() {
        let value: toml::Value = toml::from_str(
            r#"
lease_ttl_ms = 5000
repositories = ["/srv/workflows"]

[[bindings]]
workflow = "nightly"
kind = "cron"
config = { schedule = "0 3 * * *" }
"#,
        )
        .unwrap();
        let config: WorkflowConfig = value.try_into().unwrap();
        assert!(config.host);
        assert_eq!(config.lease_ttl_ms, 5000);
        assert_eq!(config.start_delay_ms, DEFAULT_START_DELAY_MS);
        assert_eq!(config.repositories, vec![PathBuf::from("/srv/workflows")]);
        assert_eq!(config.bindings.len(), 1);
        assert_eq!(config.bindings[0].workflow, "nightly");
        assert!(
            !config.webhook.enabled,
            "the webhook listener is off by default"
        );
    }

    #[test]
    fn the_webhook_section_configures_the_listener() {
        let value: toml::Value = toml::from_str(
            r#"
[webhook]
enabled = true
bind = "127.0.0.1:9000"
token_env = "HOOK_TOKEN"
"#,
        )
        .unwrap();
        let config: WorkflowConfig = value.try_into().unwrap();
        assert!(config.webhook.enabled);
        assert_eq!(config.webhook.bind, "127.0.0.1:9000");
        assert_eq!(config.webhook.token_env.as_deref(), Some("HOOK_TOKEN"));
    }
}
