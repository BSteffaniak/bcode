#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Agent permission policy models shared between the policy evaluator and configuration layer.

use hyperchad_docs_config_derive::{ConfigDoc, ConfigDocEnum};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Agent action loaded from Pi/OpenCode-style permission config.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    /// Allow the operation without prompting.
    Allow,
    /// Deny the operation.
    Deny,
    /// Ask via the host permission prompt.
    #[default]
    Ask,
}

/// Built-in implementation-capable agent, whose rules an unknown agent follows.
pub const BUILD_AGENT: &str = "build";
/// Built-in read-only planning agent.
pub const PLAN_AGENT: &str = "plan";

/// Agent mode/profile configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "agent")]
pub struct AgentConfig {
    /// Optional UI accent color, encoded as `#RRGGBB`.
    #[serde(default)]
    pub accent: Option<String>,
    /// Per-tool enablement keyed by exact model-callable tool ID. Missing entries inherit the host default.
    /// An executable that a tool runs without a shell needs its own `process.<name>` entry.
    #[config_doc(map_key = "<tool-id>")]
    #[serde(default)]
    pub tools: BTreeMap<String, bool>,
    /// Permission rules applied to tool invocations for this agent.
    #[config_doc(nested)]
    #[serde(default)]
    pub permission: PermissionConfig,
}

/// Permission configuration for an agent.
///
/// Agent `tools` maps must use exact IDs such as `shell.run`, plugin-defined IDs
/// or `process.<name>`. Permission categories are separate rule
/// buckets used by plugin policy metadata:
///
/// * `tools` — actions keyed by exact tool ID.
/// * `command` — legacy text globs for shell commands.
/// * `command_patterns` — parsed word patterns for shell commands.
/// * `command_policy` — ordered layers of further shell command rules.
/// * `read` — patterns matched against path arguments for tools categorized as read-only path tools.
/// * `write` — patterns matched against path arguments for tools categorized as file writes.
/// * `edit` — patterns matched against path arguments for tools categorized as file edits.
/// * `web` — patterns matched against URL arguments for web/network tools.
/// * `external_directory` — single action governing file read and write paths resolving
///   outside the session working directory. It does not check shell commands.
/// * `refuse_instead_of_asking` — whether what would ask is refused at once, for an agent that
///   nobody attends.
///
/// The keys of `read`, `write`, `edit` and `web` are globs in which `*` also matches `/`.
/// Invalid globs are ignored, and of several matching rules the most specific wins. A path
/// glob must match the whole path as reported. A rule that asks or denies also holds for other
/// spellings of a path and for where its symbolic links lead; `allow` holds only for paths whose
/// text matches. The bundled filesystem tools report absolute paths, so `src/**` does not match
/// their files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "permission")]
pub struct PermissionConfig {
    /// Exact tool rules for generic mutating operations, file writes that match no path rule,
    /// and read-only operations (where only `ask` and `deny` change the outcome).
    /// Application authorization still applies.
    #[config_doc(map_key = "<tool-id>")]
    #[serde(default)]
    pub tools: BTreeMap<String, Action>,
    /// Shell command rules: text globs in which only `*` is special. A command that no command
    /// rule of either kind matches is denied.
    #[config_doc(map_key = "<pattern>")]
    #[serde(default)]
    pub command: BTreeMap<String, Action>,
    /// Parsed shell word patterns, starting with a literal executable. Literal words,
    /// `<arg>` (any one value), `/regex/flags` (whole-value match), `[a | b c]` (optional
    /// alternatives, repeatable with a following `*`), `<options>*` (dash-led options and
    /// their values), and a final `...` (zero or more arguments) are supported.
    /// An invalid pattern causes shell commands to be denied. Among matching patterns, deny
    /// wins over ask over allow. Without `command_policy`, a matching pattern overrides
    /// `command` rules, except when the winning one is a deny without `*`.
    #[config_doc(map_key = "<word-pattern>")]
    #[serde(default)]
    pub command_patterns: BTreeMap<String, Action>,
    /// Opt-in ordered command layers. Absence preserves legacy policy and identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[config_doc(nested)]
    pub command_policy: Option<CommandPolicy>,
    /// Read-only filesystem tool rules keyed by path glob. Also applied to shell input
    /// redirections.
    #[config_doc(map_key = "<path-glob>")]
    #[serde(default)]
    pub read: BTreeMap<String, Action>,
    /// Rules keyed by path glob for file writes in any category other than `edit`, and for
    /// shell output redirections, which are denied when no rule matches.
    #[config_doc(map_key = "<path-glob>")]
    #[serde(default)]
    pub write: BTreeMap<String, Action>,
    /// Rules keyed by path glob for file writes in the `edit` category, such as
    /// `filesystem.edit`.
    #[config_doc(map_key = "<path-glob>")]
    #[serde(default)]
    pub edit: BTreeMap<String, Action>,
    /// Web/network tool rules keyed by URL glob.
    #[config_doc(map_key = "<url-glob>")]
    #[serde(default)]
    pub web: BTreeMap<String, Action>,
    /// Action governing file read and write paths resolving outside the session working
    /// directory, by their text or through symbolic links. The check does not cover shell
    /// commands. `allow` leaves the decision to other rules. With `ask`, a path that a path rule
    /// denies is still denied.
    #[serde(default = "default_external_directory_action")]
    pub external_directory: Action,
    /// Set this for an agent that nobody attends: whatever would ask for a permission is refused
    /// at once, and the agent is told why. This only makes the policy stricter: it allows nothing,
    /// and rules that allow or deny keep their effect. Questions the agent asks the user are not
    /// permissions and still wait. Unset means `false`, but for the `plan` agent it means what the
    /// `build` agent has; see [`refuses_instead_of_asking`].
    // Left out of the serialized form when unset, so existing policy identities do not change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refuse_instead_of_asking: Option<bool>,
}

/// Whether what would ask is refused for `agent_id`, as `agents` configure
/// [`PermissionConfig::refuse_instead_of_asking`].
///
/// The agent's own setting decides. Without one, `plan` follows `build`, because the same session
/// switches between the two, and so does an agent that has no section, as its rules do.
#[must_use]
pub fn refuses_instead_of_asking(agents: &BTreeMap<String, AgentConfig>, agent_id: &str) -> bool {
    let setting = |id: &str| {
        agents
            .get(id)
            .and_then(|agent| agent.permission.refuse_instead_of_asking)
    };
    let follows_build = agent_id == PLAN_AGENT || !agents.contains_key(agent_id);
    setting(agent_id)
        .or_else(|| setting(BUILD_AGENT).filter(|_| follows_build))
        .unwrap_or_default()
}

/// Ordered command policy.
///
/// Version 1 evaluates the implicit legacy base followed by these layers; the last
/// matching layer wins independently for each command. However, an `ask` or `deny`
/// rule that only might match, because words depend on runtime values, is not
/// relaxed by a later layer. The base is resolved like any layer: within it too, deny wins
/// over ask over allow, not the most specific pattern.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[serde(deny_unknown_fields)]
pub struct CommandPolicy {
    /// Policy representation version. Only version 1 is supported.
    #[serde(deserialize_with = "deserialize_command_policy_version")]
    pub version: u32,
    /// Layers in evaluation order (not sorted or merged).
    #[config_doc(nested)]
    pub layers: Vec<CommandPolicyLayer>,
}

impl Default for CommandPolicy {
    fn default() -> Self {
        Self {
            version: 1,
            layers: Vec::new(),
        }
    }
}

fn deserialize_command_policy_version<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<u32, D::Error> {
    let version = u32::deserialize(deserializer)?;
    if version != 1 {
        return Err(serde::de::Error::custom(
            "unsupported command policy version",
        ));
    }
    Ok(version)
}

/// One command-policy layer. Within a layer, deny wins over ask over allow.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[serde(deny_unknown_fields)]
pub struct CommandPolicyLayer {
    /// Legacy text-glob command rules.
    #[serde(default)]
    #[config_doc(map_key = "<pattern>")]
    pub command: BTreeMap<String, Action>,
    /// Parsed word-pattern rules.
    #[serde(default)]
    #[config_doc(map_key = "<word-pattern>")]
    pub command_patterns: BTreeMap<String, Action>,
}

impl Default for PermissionConfig {
    fn default() -> Self {
        Self {
            tools: BTreeMap::new(),
            command: BTreeMap::new(),
            command_patterns: BTreeMap::new(),
            command_policy: None,
            read: BTreeMap::new(),
            write: BTreeMap::new(),
            edit: BTreeMap::new(),
            web: BTreeMap::new(),
            external_directory: default_external_directory_action(),
            refuse_instead_of_asking: None,
        }
    }
}

/// Default [`PermissionConfig::external_directory`] action.
#[must_use]
pub const fn default_external_directory_action() -> Action {
    Action::Allow
}

/// Pi/OpenCode-style top-level permission config.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "agents")]
pub struct AgentPermissionConfig {
    /// Per-agent configuration keyed by agent ID.
    #[config_doc(nested, map_key = "<agent-id>")]
    #[serde(default)]
    pub agent: BTreeMap<String, AgentConfig>,
}
