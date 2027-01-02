//! Portable models for session controls and web slash commands.
//!
//! These types carry daemon-offered choices (models, agents, reasoning efforts, compaction,
//! renaming, and available slash commands) together with explicit unavailability reasons so
//! multiple frontends can render and observation-fence controls identically.

use serde::{Deserialize, Serialize};

/// Maximum entries accepted in any bounded control list.
pub const MAX_CONTROL_CHOICES: usize = 512;
/// Maximum byte length of a session rename input.
pub const MAX_RENAME_BYTES: usize = 256;
/// Maximum byte length of a slash command input.
pub const MAX_COMMAND_INPUT_BYTES: usize = 16 * 1024;

const fn default_true() -> bool {
    true
}

/// Bounded catalog of session controls and slash commands offered by the daemon for one session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionControlsCatalog {
    /// Models offered across enabled providers and accounts, with availability reasons.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ModelChoiceView>,
    /// Why model switching as a whole is unavailable, when it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_unavailable_reason: Option<String>,
    /// Providers whose models could not be listed, with user-facing reasons.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unavailable_providers: Vec<UnavailableChoiceSource>,

    /// Agents offered by the daemon.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<AgentChoiceView>,
    /// Why agent selection is unavailable, when it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_unavailable_reason: Option<String>,

    /// Reasoning effort values offered for the session's current model, in semantic order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<EffortChoiceView>,
    /// Reasoning summary values declared by the current model, when constrained.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub summary_values: Vec<String>,
    /// Default reasoning effort for the current model, when declared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
    /// Why reasoning effort selection is unavailable, when it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_unavailable_reason: Option<String>,

    /// Whether context compaction can run now.
    #[serde(default)]
    pub can_compact: bool,
    /// Why context compaction is unavailable, when `can_compact` is false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_unavailable_reason: Option<String>,

    /// Whether the session can be renamed now.
    #[serde(default)]
    pub can_rename: bool,
    /// Why renaming is unavailable, when `can_rename` is false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rename_unavailable_reason: Option<String>,

    /// Slash commands that work in this web session, for completion and dispatch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<WebCommandChoiceView>,
}

impl SessionControlsCatalog {
    /// Whether every collection in this catalog stays within presentation bounds.
    #[must_use]
    pub const fn is_bounded(&self) -> bool {
        self.models.len() <= MAX_CONTROL_CHOICES
            && self.unavailable_providers.len() <= MAX_CONTROL_CHOICES
            && self.agents.len() <= MAX_CONTROL_CHOICES
            && self.efforts.len() <= MAX_CONTROL_CHOICES
            && self.summary_values.len() <= MAX_CONTROL_CHOICES
            && self.commands.len() <= MAX_CONTROL_CHOICES
    }

    /// Find an available model choice matching the exact provider, model, account, and connection.
    #[must_use]
    pub fn find_available_model(
        &self,
        provider_plugin_id: &str,
        model_id: &str,
        account_reference: Option<&str>,
        external_auth_binding: Option<&str>,
    ) -> Option<&ModelChoiceView> {
        if self.model_unavailable_reason.is_some() {
            return None;
        }
        self.models.iter().find(|choice| {
            choice.available
                && choice.provider_plugin_id == provider_plugin_id
                && choice.model_id == model_id
                && choice.account_reference.as_deref() == account_reference
                && choice.external_auth_binding.as_deref() == external_auth_binding
        })
    }

    /// Find an available agent choice by exact agent identifier.
    #[must_use]
    pub fn find_available_agent(&self, agent_id: &str) -> Option<&AgentChoiceView> {
        if self.agent_unavailable_reason.is_some() {
            return None;
        }
        self.agents
            .iter()
            .find(|choice| choice.available && choice.agent_id == agent_id)
    }

    /// Return whether `effort` is an allowed reasoning-effort choice in this catalog.
    #[must_use]
    pub fn allows_effort(&self, effort: Option<&str>) -> bool {
        if self.effort_unavailable_reason.is_some() || self.efforts.is_empty() {
            return false;
        }
        effort.is_none_or(|value| {
            self.efforts
                .iter()
                .any(|choice| choice.available && choice.value == value)
        })
    }

    /// Return whether `summary` is an allowed reasoning-summary choice in this catalog.
    ///
    /// Matches terminal semantics: when a model declares reasoning capabilities with an empty
    /// `summary_values` list, any non-empty summary value is accepted; when `summary_values` is
    /// non-empty, `summary` must match one of the declared values.
    #[must_use]
    pub fn allows_summary(&self, summary: &str) -> bool {
        if self.effort_unavailable_reason.is_some() || summary.trim().is_empty() {
            return false;
        }
        self.summary_values.is_empty() || self.summary_values.iter().any(|value| value == summary)
    }

    /// Find a listed web-runnable command matching the slash command name (without leading `/`).
    #[must_use]
    pub fn find_command(&self, name: &str) -> Option<&WebCommandChoiceView> {
        self.commands.iter().find(|command| command.matches(name))
    }

    /// Return the next available agent after the current one, wrapping around.
    #[must_use]
    pub fn next_agent(&self, current_agent_id: Option<&str>) -> Option<&AgentChoiceView> {
        if self.agent_unavailable_reason.is_some() {
            return None;
        }
        let available: Vec<&AgentChoiceView> = self
            .agents
            .iter()
            .filter(|choice| choice.available)
            .collect();
        if available.len() < 2 {
            return None;
        }
        let current = current_agent_id
            .and_then(|id| available.iter().position(|choice| choice.agent_id == id))
            .or_else(|| available.iter().position(|choice| choice.current));
        let next = current.map_or(0, |index| (index + 1) % available.len());
        available.get(next).copied()
    }

    /// Return the next available reasoning effort after the current one, wrapping around.
    #[must_use]
    pub fn next_effort(&self, current_effort: Option<&str>) -> Option<&EffortChoiceView> {
        if self.effort_unavailable_reason.is_some() {
            return None;
        }
        let available: Vec<&EffortChoiceView> = self
            .efforts
            .iter()
            .filter(|choice| choice.available)
            .collect();
        if available.is_empty() {
            return None;
        }
        let current = current_effort
            .and_then(|value| available.iter().position(|choice| choice.value == value))
            .or_else(|| available.iter().position(|choice| choice.current));
        let next = current.map_or(0, |index| (index + 1) % available.len());
        available.get(next).copied()
    }
}

/// A provider or source whose choices could not be listed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnavailableChoiceSource {
    /// Source identifier (such as a provider plugin id).
    pub id: String,
    /// Human-readable source name.
    pub name: String,
    /// Secret-safe reason why choices from this source are unavailable.
    pub reason: String,
}

/// One model choice offered for a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelChoiceView {
    /// Provider plugin identifier.
    pub provider_plugin_id: String,
    /// Human-readable provider name, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_name: Option<String>,
    /// Exact model identifier passed to the daemon.
    pub model_id: String,
    /// Human-readable display name.
    pub display_name: String,
    /// Enrolled account reference, when selected via an explicit account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_reference: Option<String>,
    /// External credential connection binding, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_auth_binding: Option<String>,
    /// Whether this choice is currently active on the session.
    #[serde(default)]
    pub current: bool,
    /// Whether this choice can be selected right now.
    #[serde(default = "default_true")]
    pub available: bool,
    /// Why this choice is unavailable, when `available` is false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
}

impl ModelChoiceView {
    /// Stable form/selection key identifying this exact choice.
    #[must_use]
    pub fn choice_key(&self) -> String {
        format!(
            "{}\x1f{}\x1f{}\x1f{}",
            self.provider_plugin_id,
            self.model_id,
            self.account_reference.as_deref().unwrap_or(""),
            self.external_auth_binding.as_deref().unwrap_or(""),
        )
    }

    /// Human-readable label showing provider, model, account, and unavailability reason.
    #[must_use]
    pub fn label(&self) -> String {
        let provider = self
            .provider_name
            .as_deref()
            .unwrap_or(&self.provider_plugin_id);
        let name = if self.display_name.is_empty() || self.display_name == self.model_id {
            self.model_id.clone()
        } else {
            format!("{} ({})", self.display_name, self.model_id)
        };
        let mut label = format!("{provider} / {name}");
        if let Some(account) = &self.account_reference {
            label.push_str(" [");
            label.push_str(account);
            label.push(']');
        }
        if !self.available
            && let Some(reason) = &self.unavailable_reason
        {
            label.push_str(" — ");
            label.push_str(reason);
        }
        label
    }
}

/// One agent profile choice offered for a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentChoiceView {
    /// Stable agent identifier (e.g. `build`, `plan`).
    pub agent_id: String,
    /// Human-readable agent name.
    pub name: String,
    /// Short description of the agent profile.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Slash aliases that select this agent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// Whether this agent is read-only.
    #[serde(default)]
    pub read_only: bool,
    /// Whether this agent is currently active on the session.
    #[serde(default)]
    pub current: bool,
    /// Whether this agent can be selected now.
    #[serde(default = "default_true")]
    pub available: bool,
    /// Why this agent is unavailable, when `available` is false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
}

/// One reasoning-effort choice offered for the session's active model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffortChoiceView {
    /// Provider-native effort value (e.g. `low`, `medium`, `high`).
    pub value: String,
    /// Whether this value is currently configured on the session.
    #[serde(default)]
    pub current: bool,
    /// Whether this value is the model's declared default.
    #[serde(default)]
    pub is_default: bool,
    /// Whether this effort can be selected now.
    #[serde(default = "default_true")]
    pub available: bool,
    /// Why this effort is unavailable, when `available` is false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
}

/// Source kind of a web-runnable slash command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebCommandSource {
    /// Built-in application slash command.
    Builtin,
    /// Plugin-contributed slash command.
    Plugin,
    /// Skill slash alias.
    Skill,
}

/// One slash command available in the web session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebCommandChoiceView {
    /// Primary slash name without leading `/` (e.g. `compact`).
    pub name: String,
    /// Additional slash aliases without leading `/`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// Usage text starting with `/` (e.g. `/rename <title>`).
    pub usage: String,
    /// Short human-readable description.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Whether the command takes trailing arguments (adds a space on completion).
    #[serde(default)]
    pub takes_arguments: bool,
    /// Source of the command.
    pub source: WebCommandSource,
}

impl WebCommandChoiceView {
    /// Whether this command owns the slash name `candidate` (without leading `/`).
    #[must_use]
    pub fn matches(&self, candidate: &str) -> bool {
        self.name == candidate || self.aliases.iter().any(|alias| alias == candidate)
    }

    /// Replacement text inserted by completion.
    #[must_use]
    pub fn completion_text(&self) -> String {
        if self.takes_arguments {
            format!("/{} ", self.name)
        } else {
            format!("/{}", self.name)
        }
    }
}

/// Outcome returned for a browser `run_command` control.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserCommandResult {
    /// Whether the command succeeded.
    pub success: bool,
    /// User-facing status or output message.
    pub message: String,
    /// Literal text requested to be copied to the clipboard, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clipboard: Option<String>,
    /// Whether the command or one of its effects requires the terminal.
    #[serde(default)]
    pub needs_terminal: bool,
}

/// Extract the leading slash command name (without `/`) from `input`, when `input` begins with `/`.
///
/// Returns `None` for normal text, bare `/`, or leading `/` followed immediately by whitespace.
#[must_use]
pub fn parse_slash_command_name(input: &str) -> Option<&str> {
    let trimmed = input.trim_start();
    let rest = trimmed.strip_prefix('/')?;
    let name = rest.split_whitespace().next()?;
    if name.is_empty() || rest.starts_with(char::is_whitespace) {
        return None;
    }
    Some(name)
}

/// Explain why a terminal-only built-in slash command cannot run in the web app, or `None` when
/// `name` is not a known terminal-only built-in command.
#[must_use]
pub fn terminal_only_command_reason(name: &str) -> Option<&'static str> {
    match name {
        "theme" | "profile" | "appearance" | "streaming" => {
            Some("Appearance and streaming settings are only available in the terminal.")
        }
        "sessions" | "resume" | "search" | "new" => Some(
            "Terminal session list and search commands are not available here; use the web session controls instead.",
        ),
        "monitor" => Some("The child-session monitor requires the terminal."),
        "timeline" => Some("The interactive timeline browser requires the terminal."),
        "jobs" => Some("The interactive background jobs screen requires the terminal."),
        "permissions" | "yolo" => Some("Terminal permission-mode commands require the terminal."),
        "cwd" | "worktree" | "worktrees" => {
            Some("Working-directory and worktree dialogs require the terminal.")
        }
        "auth-pool" | "subscriptions" | "preset-import" | "model-defaults" => {
            Some("Account and default-model settings screens require the terminal.")
        }
        "skills" => {
            Some("The interactive skill picker requires the terminal; use /skill <id> here.")
        }
        "resync" | "rescan-imports" => {
            Some("Session catalog resync and import commands require the terminal.")
        }
        "queue" => {
            Some("Terminal queue commands require the terminal; use the page queue controls.")
        }
        "cancel-runtime" => Some("Runtime-work cancellation commands require the terminal."),
        "exit" | "quit" => Some("Use your browser tab or session list to leave the web app."),
        "version" => Some("Build diagnostics are only available in the terminal."),
        _ => None,
    }
}

/// Whether `name` is a known terminal-only built-in slash command.
#[must_use]
pub fn is_terminal_only_command(name: &str) -> bool {
    terminal_only_command_reason(name).is_some()
}

/// Validate and normalize a session rename value.
///
/// Empty or whitespace-only input becomes `Ok(None)` (clears explicit name).
///
/// # Errors
///
/// Returns a static error code when the value exceeds [`MAX_RENAME_BYTES`] or contains control
/// characters.
pub fn normalize_session_name(name: Option<&str>) -> Result<Option<String>, &'static str> {
    let Some(raw) = name else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > MAX_RENAME_BYTES || trimmed.chars().any(char::is_control) {
        return Err("invalid_session_name");
    }
    Ok(Some(trimmed.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slash_command_name_extracts_first_token_only() {
        assert_eq!(parse_slash_command_name("/compact"), Some("compact"));
        assert_eq!(
            parse_slash_command_name("  /rename New Title"),
            Some("rename")
        );
        assert_eq!(parse_slash_command_name("/"), None);
        assert_eq!(parse_slash_command_name("/ spaced"), None);
        assert_eq!(parse_slash_command_name("hello /compact"), None);
    }

    #[test]
    fn terminal_only_commands_report_clear_reasons() {
        assert!(is_terminal_only_command("theme"));
        assert!(is_terminal_only_command("appearance"));
        assert!(is_terminal_only_command("worktree"));
        assert!(!is_terminal_only_command("compact"));
        assert!(!is_terminal_only_command("rename"));
        assert!(!is_terminal_only_command("unknown-cmd"));
    }

    #[test]
    fn rename_validation_trims_and_rejects_oversized_or_control_chars() {
        assert_eq!(
            normalize_session_name(Some("  Sprint 1  ")),
            Ok(Some("Sprint 1".to_owned()))
        );
        assert_eq!(normalize_session_name(Some("   ")), Ok(None));
        assert_eq!(normalize_session_name(None), Ok(None));
        assert!(normalize_session_name(Some("line1\nline2")).is_err());
        assert!(normalize_session_name(Some(&"a".repeat(MAX_RENAME_BYTES + 1))).is_err());
    }

    #[test]
    fn catalog_next_agent_and_effort_skip_unavailable_and_wrap() {
        let catalog = SessionControlsCatalog {
            agents: vec![
                AgentChoiceView {
                    agent_id: "build".into(),
                    name: "Build".into(),
                    description: String::new(),
                    aliases: Vec::new(),
                    read_only: false,
                    current: true,
                    available: true,
                    unavailable_reason: None,
                },
                AgentChoiceView {
                    agent_id: "disabled".into(),
                    name: "Disabled".into(),
                    description: String::new(),
                    aliases: Vec::new(),
                    read_only: false,
                    current: false,
                    available: false,
                    unavailable_reason: Some("disabled".into()),
                },
                AgentChoiceView {
                    agent_id: "plan".into(),
                    name: "Plan".into(),
                    description: String::new(),
                    aliases: Vec::new(),
                    read_only: true,
                    current: false,
                    available: true,
                    unavailable_reason: None,
                },
            ],
            efforts: vec![
                EffortChoiceView {
                    value: "low".into(),
                    current: false,
                    is_default: false,
                    available: true,
                    unavailable_reason: None,
                },
                EffortChoiceView {
                    value: "high".into(),
                    current: true,
                    is_default: false,
                    available: true,
                    unavailable_reason: None,
                },
            ],
            ..SessionControlsCatalog::default()
        };
        assert_eq!(
            catalog
                .next_agent(Some("build"))
                .map(|a| a.agent_id.as_str()),
            Some("plan")
        );
        assert_eq!(
            catalog
                .next_agent(Some("plan"))
                .map(|a| a.agent_id.as_str()),
            Some("build")
        );
        assert_eq!(
            catalog.next_effort(Some("high")).map(|e| e.value.as_str()),
            Some("low")
        );
        assert_eq!(
            catalog.next_effort(Some("low")).map(|e| e.value.as_str()),
            Some("high")
        );
    }
}
