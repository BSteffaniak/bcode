#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Command contract types and `bcode.command/v1` service interface for Bcode.
//!
//! Plugins declare this interface in their manifest to contribute commands
//! discoverable via the control panel and slash commands.

#[cfg(test)]
mod bpdl_contract_tests;

pub mod application;
pub mod cli;
pub mod completion;

use bcode_model::ReasoningEffort;
use bcode_session_models::SessionId;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Plugin service interface for command providers / core command registry.
pub const COMMAND_INTERFACE_ID: &str = "bcode.command/v1";

/// Operation to list available commands (returns `CommandList`).
pub const OP_LIST_COMMANDS: &str = "list";

/// Operation to invoke a command (request `InvokeCommandRequest`, response `InvokeCommandResponse`).
pub const OP_INVOKE_COMMAND: &str = "invoke";

/// Command metadata for palette / slash discovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub requires_args: bool,
    #[serde(default)]
    pub category: Option<String>,
}

/// Response to `OP_LIST_COMMANDS`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandList {
    pub commands: Vec<CommandInfo>,
}

/// Canonical application context supplied by the host for command invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandInvocationContext {
    /// Active canonical session, when the command was invoked from one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    /// Canonical session or launch working directory selected by the host.
    pub working_directory: std::path::PathBuf,
}

/// Request payload for `OP_INVOKE_COMMAND`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvokeCommandRequest {
    pub command_id: String,
    #[serde(default)]
    pub args: BTreeMap<String, String>,
    /// Trusted application context supplied independently from user arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<CommandInvocationContext>,
}

/// Response from command invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvokeCommandResponse {
    pub success: bool,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub updated_model: Option<String>,
    #[serde(default)]
    pub updated_provider: Option<String>,
    #[serde(default)]
    pub updated_thinking: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<CommandEffect>,
}

/// Renderer-neutral format for command-contributed transcript text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandTextFormat {
    /// Preserve text literally.
    #[default]
    PlainText,
    /// Render Markdown-compatible text.
    Markdown,
    /// Pretty-print valid JSON and preserve invalid JSON literally.
    Json,
}

/// Generic effect requested by a plugin-owned command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CommandEffect {
    /// Open a shallow local X-ray observation for the exact canonical session.
    /// The frontend retains its existing application target; this is not session control.
    OpenXray {
        /// Canonical session identity supplied by typed invocation context.
        session_id: SessionId,
    },
    /// Copy literal text to the frontend's clipboard. Report write failures to the user.
    CopyText {
        /// Complete text to copy without presentation formatting.
        text: String,
    },
    /// Show a user-facing status message.
    Status {
        /// Message to show.
        message: String,
    },
    /// Append text to the current transcript.
    ///
    /// `format` is renderer-neutral and explicit. Omit it for backward-compatible plain text;
    /// use `markdown` or `json` only when the command owns those semantics.
    AppendText {
        /// Text to append.
        text: String,
        /// Explicit renderer-neutral text format. Omitted legacy values remain plain text.
        #[serde(default, skip_serializing_if = "is_plain_text_format")]
        format: CommandTextFormat,
    },
    /// Toggle a generic host surface by stable surface id.
    ToggleSurface {
        /// Surface id to toggle.
        surface_id: String,
    },
    /// Open a plugin-contributed TUI surface.
    ///
    /// The kind resolves against the invoking plugin first; a kind it does not declare opens
    /// the surface of the one loaded frontend plugin that does.
    OpenPluginSurface {
        /// Surface kind declared by the invoking plugin or by exactly one other plugin.
        surface_kind: String,
        /// Surface instance id.
        instance_id: String,
        /// Plugin-defined JSON options.
        #[serde(default)]
        options: serde_json::Value,
    },
    /// Open one canonical session through the host application boundary.
    OpenSession {
        /// Canonical destination session identity.
        session_id: SessionId,
        /// Optional frontend-neutral focus request.
        #[serde(default)]
        focus: SessionOpenFocus,
    },
}

/// Frontend-neutral focus target applied after opening a session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionOpenFocus {
    /// Let the frontend choose its ordinary session focus.
    #[default]
    Default,
    /// Focus the session composer when supported.
    Composer,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_plain_text_format(format: &CommandTextFormat) -> bool {
    *format == CommandTextFormat::PlainText
}

/// Command owner identity.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CommandOwner {
    /// Host-owned command contribution.
    Host,
    /// Plugin-owned command contribution.
    Plugin {
        /// Owning plugin id.
        plugin_id: String,
    },
}

/// Command execution target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CommandAction {
    /// Host-routed command action.
    Host {
        /// Opaque host route.
        route: String,
    },
    /// Plugin-routed command action.
    Plugin {
        /// Owning plugin id.
        plugin_id: String,
        /// Plugin-owned command id.
        command_id: String,
    },
}

/// Command contribution surface.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandSurface {
    /// Command palette surface.
    Palette,
    /// Slash command surface.
    Slash,
    /// Named custom surface.
    Custom(String),
}

impl CommandSurface {
    /// Parse a manifest surface string.
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value {
            "palette" => Self::Palette,
            "slash" => Self::Slash,
            other => Self::Custom(other.to_owned()),
        }
    }
}

/// Host scheduling class for command execution.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandExecution {
    /// Ordinary command execution.
    #[default]
    Normal,
    /// Control-plane command that must execute directly rather than entering model-turn queues.
    Immediate,
}

/// Slash-command discovery metadata owned by a command contribution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlashCommandContribution {
    /// Primary user-facing name without a leading slash.
    pub name: String,
    /// Additional user-facing names without leading slashes.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub aliases: BTreeSet<String>,
}

/// Whether a command may be invoked without an active session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandSessionRequirement {
    /// The command supports invocation with or without an active session.
    #[default]
    Optional,
    /// The command requires canonical active-session context.
    Required,
    /// The command is only applicable when no session is active.
    Absent,
}

/// Why a command may not be dispatched against the current session context.
///
/// Hosts evaluate this before performing any command side effect so declared applicability is
/// enforced uniformly instead of being re-implemented by each command owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandSessionRefusal {
    /// The command requires an active session and none is available.
    SessionRequired,
    /// The command only applies without an active session.
    SessionMustBeAbsent,
}

impl CommandSessionRefusal {
    /// Return a renderer-neutral explanation for the refusal.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::SessionRequired => "this command requires an active session",
            Self::SessionMustBeAbsent => "this command only applies without an active session",
        }
    }
}

impl std::fmt::Display for CommandSessionRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

impl CommandSessionRequirement {
    /// Evaluate declared session applicability against the dispatching context.
    ///
    /// `has_active_session` reports whether the host can supply canonical active-session context
    /// for the invocation. Returns the refusal reason when dispatch must not proceed.
    #[must_use]
    pub const fn refusal(self, has_active_session: bool) -> Option<CommandSessionRefusal> {
        match self {
            Self::Optional => None,
            Self::Required => {
                if has_active_session {
                    None
                } else {
                    Some(CommandSessionRefusal::SessionRequired)
                }
            }
            Self::Absent => {
                if has_active_session {
                    Some(CommandSessionRefusal::SessionMustBeAbsent)
                } else {
                    None
                }
            }
        }
    }
}

/// Portable command argument value kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandArgumentKind {
    /// Arbitrary UTF-8 text.
    String,
    /// Boolean text parsed by the command owner.
    Boolean,
    /// Signed integer text parsed by the command owner.
    Integer,
    /// JSON text validated by the command owner.
    Json,
}

/// One named command argument declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandArgumentContribution {
    /// Stable argument name.
    pub name: String,
    /// Portable value kind.
    pub kind: CommandArgumentKind,
    /// Whether invocation requires the argument.
    #[serde(default)]
    pub required: bool,
    /// Optional user-facing description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Registry contribution for a user-visible command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandContribution {
    /// Stable command id.
    pub id: String,
    /// Display title.
    pub title: String,
    /// Optional display description.
    #[serde(default)]
    pub description: Option<String>,
    /// Optional category.
    #[serde(default)]
    pub category: Option<String>,
    /// Surfaces this command appears on.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub surfaces: BTreeSet<CommandSurface>,
    /// Slash-command names contributed by this command.
    ///
    /// Contributions on the slash surface must provide this metadata. Keeping the user-facing
    /// name separate from `id` allows stable namespaced command identities.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slash: Option<SlashCommandContribution>,
    /// Portable user argument declarations in presentation order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub arguments: Vec<CommandArgumentContribution>,
    /// Active-session applicability requirement.
    #[serde(default)]
    pub session: CommandSessionRequirement,
    /// Host scheduling class.
    #[serde(default)]
    pub execution: CommandExecution,
    /// Command owner.
    pub owner: CommandOwner,
    /// Command action.
    pub action: CommandAction,
}

impl CommandContribution {
    /// Build a host-owned command contribution.
    #[must_use]
    pub fn host_palette(id: &str, title: &str, description: &str, category: &str) -> Self {
        Self {
            id: id.to_owned(),
            title: title.to_owned(),
            description: Some(description.to_owned()),
            category: Some(category.to_owned()),
            surfaces: BTreeSet::from([CommandSurface::Palette]),
            slash: None,
            arguments: Vec::new(),
            session: CommandSessionRequirement::Optional,
            execution: CommandExecution::Normal,
            owner: CommandOwner::Host,
            action: CommandAction::Host {
                route: id.to_owned(),
            },
        }
    }

    /// Return true when this command contributes to `surface`.
    #[must_use]
    pub fn supports_surface(&self, surface: &CommandSurface) -> bool {
        self.surfaces.contains(surface)
    }

    /// Return the contributed slash name when this command supports the slash surface.
    #[must_use]
    pub fn slash_name(&self) -> Option<&str> {
        self.supports_surface(&CommandSurface::Slash)
            .then(|| self.slash.as_ref().map(|slash| slash.name.as_str()))
            .flatten()
    }

    /// Return whether this contribution owns the supplied slash name or alias.
    #[must_use]
    pub fn matches_slash_name(&self, name: &str) -> bool {
        self.slash_name().is_some_and(|primary| primary == name)
            || self
                .slash
                .as_ref()
                .is_some_and(|slash| slash.aliases.contains(name))
    }
}

/// In-memory command contribution registry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandRegistry {
    contributions: BTreeMap<String, CommandContribution>,
}

impl CommandRegistry {
    /// Create an empty command registry.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            contributions: BTreeMap::new(),
        }
    }

    /// Register or replace a command contribution by id.
    pub fn register(&mut self, contribution: CommandContribution) {
        self.contributions
            .insert(contribution.id.clone(), contribution);
    }

    /// Extend this registry with command contributions.
    pub fn extend(&mut self, contributions: impl IntoIterator<Item = CommandContribution>) {
        for contribution in contributions {
            self.register(contribution);
        }
    }

    /// Iterate over all registered contributions in stable id order.
    pub fn contributions(&self) -> impl Iterator<Item = &CommandContribution> {
        self.contributions.values()
    }

    /// Return commands for a given surface in stable id order.
    #[must_use]
    pub fn commands_for_surface(&self, surface: &CommandSurface) -> Vec<CommandContribution> {
        self.contributions
            .values()
            .filter(|contribution| contribution.supports_surface(surface))
            .cloned()
            .collect()
    }

    /// Return a command contribution by id.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&CommandContribution> {
        self.contributions.get(id)
    }
}

/// Return host-owned command contributions bundled with the default TUI distribution.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn bundled_host_palette_commands() -> Vec<CommandContribution> {
    vec![
        CommandContribution::host_palette(
            "session.new",
            "New Session",
            "Create a new chat session",
            "session",
        ),
        CommandContribution::host_palette(
            "session.switch",
            "Switch Session",
            "Open the session picker",
            "session",
        ),
        CommandContribution::host_palette(
            "session.search",
            "Search Sessions",
            "Search local session transcripts",
            "session",
        ),
        CommandContribution::host_palette(
            "theme.select",
            "Theme: Select",
            "Pick a palette in the appearance picker with a live preview",
            "theme",
        ),
        CommandContribution::host_palette(
            "profile.select",
            "Profile: Select",
            "Pick an interface profile in the appearance picker with a live preview",
            "theme",
        ),
        CommandContribution::host_palette(
            "appearance.select",
            "Appearance: Palette and Profile",
            "Pick a palette and a profile together with a live preview",
            "theme",
        ),
        CommandContribution::host_palette(
            "streaming.configure",
            "Streaming: Configure",
            "Compare raw provider chunks and tune smoothed presentation",
            "streaming",
        ),
        CommandContribution::host_palette("help", "Help", "Show TUI help", "help"),
        CommandContribution::host_palette(
            "session.rename",
            "Session: Rename",
            "Rename an existing session",
            "session",
        ),
        CommandContribution::host_palette(
            "session.delete",
            "Session: Delete",
            "Delete an existing session",
            "session",
        ),
        CommandContribution::host_palette(
            "turn.cancel",
            "Turn: Cancel",
            "Cancel the active assistant turn",
            "turn",
        ),
        CommandContribution::host_palette(
            "context.compact",
            "Context: Compact",
            "Compact the current conversation context",
            "context",
        ),
        CommandContribution::host_palette(
            "transcript.inspect",
            "Transcript: Inspect Unit",
            "Show how the focused unit's presentation resolved: facts, rules, layers, floor",
            "transcript",
        ),
        CommandContribution::host_palette(
            "transcript.cycleDetail",
            "Transcript: Cycle Detail",
            "Cycle units collapsed, summary, expanded (the focused target in focus mode)",
            "transcript",
        ),
        CommandContribution::host_palette(
            "transcript.makeDefault",
            "Transcript: Make Default for Tool",
            "Save the focused tool unit's disclosure as that tool's default in user state",
            "transcript",
        ),
        CommandContribution::host_palette(
            "transcript.focusUnits",
            "Transcript: Focus Units",
            "Enter or leave keyboard focus mode on transcript disclosure targets",
            "transcript",
        ),
        CommandContribution::host_palette(
            "tools.expandAll",
            "Tools: Expand All",
            "Expand every unit and group (the focused target in focus mode)",
            "transcript",
        ),
        CommandContribution::host_palette(
            "tools.collapseAll",
            "Tools: Collapse All",
            "Collapse every unit and group (the focused target in focus mode)",
            "transcript",
        ),
        CommandContribution::host_palette(
            "tools.resetDisclosure",
            "Tools: Reset Disclosure",
            "Drop manual disclosure toggles (under the focused target in focus mode)",
            "transcript",
        ),
    ]
}

/// Errors returned by command operations.
///
/// * Invalid command ID or arguments.
/// * Underlying provider / session error.
/// * Permission denied for the action.
#[derive(Debug, Clone, thiserror::Error, Serialize, Deserialize)]
pub enum CommandError {
    #[error("unknown command: {0}")]
    UnknownCommand(String),
    #[error("invalid arguments: {0}")]
    InvalidArguments(String),
    #[error("execution failed: {0}")]
    ExecutionFailed(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_session_requirement_never_refuses_dispatch() {
        assert_eq!(CommandSessionRequirement::Optional.refusal(true), None);
        assert_eq!(CommandSessionRequirement::Optional.refusal(false), None);
    }

    #[test]
    fn required_session_requirement_refuses_without_active_session() {
        assert_eq!(CommandSessionRequirement::Required.refusal(true), None);
        assert_eq!(
            CommandSessionRequirement::Required.refusal(false),
            Some(CommandSessionRefusal::SessionRequired)
        );
    }

    #[test]
    fn absent_session_requirement_refuses_with_active_session() {
        assert_eq!(CommandSessionRequirement::Absent.refusal(false), None);
        assert_eq!(
            CommandSessionRequirement::Absent.refusal(true),
            Some(CommandSessionRefusal::SessionMustBeAbsent)
        );
    }

    #[test]
    fn session_refusal_messages_are_distinguishable() {
        assert_ne!(
            CommandSessionRefusal::SessionRequired.message(),
            CommandSessionRefusal::SessionMustBeAbsent.message()
        );
    }

    #[test]
    fn bundled_palette_exposes_session_search_route() {
        assert!(bundled_host_palette_commands().iter().any(|contribution| {
            contribution.id == "session.search"
                && contribution.action
                    == CommandAction::Host {
                        route: "session.search".to_owned(),
                    }
        }));
    }

    #[test]
    fn bundled_palette_exposes_theme_selection_route() {
        assert!(bundled_host_palette_commands().iter().any(|contribution| {
            contribution.id == "theme.select"
                && contribution.action
                    == CommandAction::Host {
                        route: "theme.select".to_owned(),
                    }
        }));
    }

    #[test]
    fn bundled_palette_exposes_transcript_tooling_routes() {
        for route in [
            "transcript.inspect",
            "transcript.cycleDetail",
            "transcript.makeDefault",
            "transcript.focusUnits",
            "tools.expandAll",
            "tools.collapseAll",
            "tools.resetDisclosure",
        ] {
            assert!(bundled_host_palette_commands().iter().any(|contribution| {
                contribution.id == route
                    && contribution.action
                        == CommandAction::Host {
                            route: route.to_owned(),
                        }
            }));
        }
    }

    #[test]
    fn bundled_palette_exposes_streaming_configurator_route() {
        assert!(bundled_host_palette_commands().iter().any(|contribution| {
            contribution.id == "streaming.configure"
                && contribution.action
                    == CommandAction::Host {
                        route: "streaming.configure".to_owned(),
                    }
        }));
    }

    #[test]
    fn append_text_defaults_legacy_payloads_to_plain_text() {
        let effect = serde_json::from_value::<CommandEffect>(serde_json::json!({
            "type": "append_text",
            "text": "* literal"
        }))
        .expect("legacy append text");

        assert_eq!(
            effect,
            CommandEffect::AppendText {
                text: "* literal".to_owned(),
                format: CommandTextFormat::PlainText,
            }
        );
        assert_eq!(
            serde_json::to_value(effect).expect("serialize legacy-compatible effect"),
            serde_json::json!({"type": "append_text", "text": "* literal"})
        );
    }

    #[test]
    fn append_text_serializes_explicit_markdown_format() {
        let effect = CommandEffect::AppendText {
            text: "* rendered".to_owned(),
            format: CommandTextFormat::Markdown,
        };

        assert_eq!(
            serde_json::to_value(&effect).expect("serialize markdown effect"),
            serde_json::json!({
                "type": "append_text",
                "text": "* rendered",
                "format": "markdown"
            })
        );
        assert_eq!(
            serde_json::from_value::<CommandEffect>(
                serde_json::to_value(effect).expect("serialize markdown effect")
            )
            .expect("deserialize markdown effect"),
            CommandEffect::AppendText {
                text: "* rendered".to_owned(),
                format: CommandTextFormat::Markdown,
            }
        );
    }

    #[test]
    fn slash_metadata_decouples_user_facing_name_from_command_identity() {
        let contribution = CommandContribution {
            id: "bcode.example.open".to_owned(),
            title: "Example".to_owned(),
            description: None,
            category: None,
            surfaces: BTreeSet::from([CommandSurface::Slash]),
            slash: Some(SlashCommandContribution {
                name: "example".to_owned(),
                aliases: BTreeSet::from(["ex".to_owned()]),
            }),
            arguments: Vec::new(),
            session: CommandSessionRequirement::Optional,
            execution: CommandExecution::Immediate,
            owner: CommandOwner::Host,
            action: CommandAction::Host {
                route: "example".to_owned(),
            },
        };

        assert_eq!(contribution.slash_name(), Some("example"));
        assert!(contribution.matches_slash_name("example"));
        assert!(contribution.matches_slash_name("ex"));
        assert!(!contribution.matches_slash_name("bcode.example.open"));
    }

    #[test]
    fn command_invocation_context_is_separate_from_user_arguments() {
        let session_id = SessionId::new();
        let request = InvokeCommandRequest {
            command_id: "bcode.example.open".to_owned(),
            args: BTreeMap::from([("target".to_owned(), "user input".to_owned())]),
            context: Some(CommandInvocationContext {
                session_id: Some(session_id),
                working_directory: std::path::PathBuf::from("/workspace"),
            }),
        };

        let value = serde_json::to_value(&request).expect("serialize request");
        assert_eq!(value["args"]["target"], "user input");
        assert_eq!(value["context"]["session_id"], session_id.to_string());
        assert!(value["args"].get("session_id").is_none());
        assert!(value["args"].get("cwd").is_none());
        assert_eq!(
            serde_json::from_value::<InvokeCommandRequest>(value).expect("deserialize request"),
            request
        );
    }

    #[test]
    fn registry_filters_commands_by_surface() {
        let mut registry = CommandRegistry::new();
        registry.register(CommandContribution {
            id: "example.palette".to_owned(),
            title: "Palette".to_owned(),
            description: None,
            category: None,
            surfaces: BTreeSet::from([CommandSurface::Palette]),
            slash: None,
            arguments: Vec::new(),
            session: CommandSessionRequirement::Optional,
            execution: CommandExecution::Normal,
            owner: CommandOwner::Host,
            action: CommandAction::Host {
                route: "example.palette".to_owned(),
            },
        });
        registry.register(CommandContribution {
            id: "example.slash".to_owned(),
            title: "Slash".to_owned(),
            description: None,
            category: None,
            surfaces: BTreeSet::from([CommandSurface::Slash]),
            slash: Some(SlashCommandContribution {
                name: "example".to_owned(),
                aliases: BTreeSet::new(),
            }),
            arguments: Vec::new(),
            session: CommandSessionRequirement::Optional,
            execution: CommandExecution::Normal,
            owner: CommandOwner::Host,
            action: CommandAction::Host {
                route: "example.slash".to_owned(),
            },
        });

        let palette = registry.commands_for_surface(&CommandSurface::Palette);

        assert_eq!(palette.len(), 1);
        assert_eq!(palette[0].id, "example.palette");
    }
}
