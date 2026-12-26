#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Command contract types and the `commands/v1` service interface for Bcode.
//!
//! Plugins register [`CommandContribution`]s on activation to contribute commands
//! discoverable via the command palette and slash commands. Their manifest must declare
//! this interface with `invoke` in `invocation_operations`, or activation fails.

pub mod application;
pub mod arguments;
pub mod cli;
pub mod completion;

use bcode_model::ReasoningEffort;
use bcode_session_models::SessionId;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// The command contract generated from `bpdl/command.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/command.rs"));
}

/// Interface identity, operations and endpoints of the generated contract.
pub use bpdl::commands as contract;
pub use bpdl::commands::{
    CommandEffect, CommandInfo, CommandInvocationContext, CommandList, CommandTextFormat,
    InvokeCommandRequest, InvokeCommandResponse, SessionOpenFocus,
};

impl CommandInvocationContext {
    /// Context for an invocation from `session_id` (if any) in `working_directory`.
    #[must_use]
    pub fn new(session_id: Option<SessionId>, working_directory: &std::path::Path) -> Self {
        Self {
            session_id: session_id.map(|id| id.0.into()),
            working_directory: working_directory.to_string_lossy().into_owned(),
            caller_execution: None,
        }
    }

    /// The context with the invoking client's model selection attached.
    #[must_use]
    pub fn with_caller_execution(mut self, caller_execution: Option<&CallerExecution>) -> Self {
        self.caller_execution =
            caller_execution.and_then(|caller| serde_json::to_value(caller).ok());
        self
    }

    /// The invoking client's model selection the host attached, if any. A value this build
    /// cannot read is reported as unavailable rather than dropped.
    #[must_use]
    pub fn caller_execution(&self) -> Option<CallerExecution> {
        self.caller_execution.as_ref().map(|value| {
            serde_json::from_value(value.clone()).unwrap_or_else(|_| CallerExecution::Unavailable {
                reason: "the caller's model selection was recorded in an unreadable form"
                    .to_owned(),
            })
        })
    }

    /// The active canonical session, when invoked from one.
    #[must_use]
    pub fn session(&self) -> Option<SessionId> {
        self.session_id.map(session_id)
    }

    /// The working directory the host selected.
    #[must_use]
    pub fn working_directory(&self) -> std::path::PathBuf {
        std::path::PathBuf::from(&self.working_directory)
    }
}

impl InvokeCommandResponse {
    /// A response with only `success` and `message` set.
    #[must_use]
    pub const fn new(success: bool, message: Option<String>) -> Self {
        Self {
            success,
            message,
            updated_model: None,
            updated_provider: None,
            updated_thinking: None,
            effects: Vec::new(),
        }
    }

    /// The reasoning effort the command selected, if any.
    #[must_use]
    pub fn thinking(&self) -> Option<ReasoningEffort> {
        self.updated_thinking.map(Into::into)
    }
}

/// The model selection a command's caller acts with, for work that outlives the command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CallerExecution {
    /// A secret-free recipe the session application resolves again for each turn.
    Recipe {
        /// The recipe.
        recipe: Box<bcode_session_models::SubmissionExecutionDescriptor>,
    },
    /// The selection cannot be recorded in a form work started now could reuse later.
    Unavailable {
        /// Why, in terms a person can act on. Never contains credentials.
        reason: String,
    },
}

impl CommandEffect {
    /// Open an X-ray observation of `session`.
    #[must_use]
    pub fn open_xray(session: SessionId) -> Self {
        Self::OpenXray {
            session_id: session.0.into(),
        }
    }

    /// Open `session` with `focus`.
    #[must_use]
    pub fn open_session(session: SessionId, focus: SessionOpenFocus) -> Self {
        Self::OpenSession {
            session_id: session.0.into(),
            focus,
        }
    }
}

/// Whether `interface_id`/`operation` names a command invocation.
#[must_use]
pub fn is_command_invocation(interface_id: &str, operation: &str) -> bool {
    interface_id == contract::INTERFACE_ID_STR && operation == contract::OP_INVOKE.as_str()
}

/// The canonical session a contract session id names.
#[must_use]
pub fn session_id(id: switchy_uuid::Uuid) -> SessionId {
    SessionId(id.into())
}

impl From<ReasoningEffort> for bpdl::commands::ReasoningEffort {
    fn from(effort: ReasoningEffort) -> Self {
        match effort {
            ReasoningEffort::Low => Self::Low,
            ReasoningEffort::Medium => Self::Medium,
            ReasoningEffort::High => Self::High,
        }
    }
}

impl From<bpdl::commands::ReasoningEffort> for ReasoningEffort {
    fn from(effort: bpdl::commands::ReasoningEffort) -> Self {
        match effort {
            bpdl::commands::ReasoningEffort::Low => Self::Low,
            bpdl::commands::ReasoningEffort::Medium => Self::Medium,
            bpdl::commands::ReasoningEffort::High => Self::High,
        }
    }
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

/// Whether a command needs the canonical workspace of the context it is invoked from.
///
/// The workspace is the invoking session's working directory, or the client's launch
/// directory when no session is active. Hosts refuse to invoke a command that requires it
/// while that directory is missing or cannot be resolved, with an error naming the directory.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandWorkspaceRequirement {
    /// The command acts on the workspace, which must resolve to an existing directory.
    #[default]
    Required,
    /// The command never touches the workspace, such as one that only opens a surface or
    /// reports status. It is invoked even when the workspace cannot be resolved; the host then
    /// supplies a substitute [`CommandInvocationContext::working_directory`] and grants the
    /// invocation no workspace access.
    None,
}

impl CommandWorkspaceRequirement {
    /// Whether the command requires its canonical workspace.
    #[must_use]
    pub const fn is_required(&self) -> bool {
        matches!(self, Self::Required)
    }
}

/// Why a command may not be dispatched against the current session context.
///
/// The TUI evaluates this before dispatch. The daemon's [`application::CommandApplication`]
/// does not, so a command owner must still handle an inapplicable session context.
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
///
/// The daemon matches what a user typed to the declaration, and refuses to invoke the command
/// when an argument is missing, unknown or surplus; see [`arguments`]. The order of the
/// declarations is the order of values given without a name. The value kind is not checked.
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
    /// Whether the command starts work that outlives it, such as a workflow run, acting with
    /// the invoking client's model selection. The host then attaches that selection to the
    /// invocation as [`CommandInvocationContext::caller_execution`]; other commands do not pay
    /// for capturing it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub caller_execution: bool,
    /// Whether the command needs the canonical workspace. Absent means
    /// [`CommandWorkspaceRequirement::Required`], so contributions from builds that predate the
    /// field keep their behavior.
    #[serde(
        default,
        skip_serializing_if = "CommandWorkspaceRequirement::is_required"
    )]
    pub workspace: CommandWorkspaceRequirement,
    /// Command owner.
    pub owner: CommandOwner,
    /// Command action.
    pub action: CommandAction,
}

impl CommandContribution {
    /// Build a host-owned command contribution.
    ///
    /// It appears on the palette only, and its host route is `id`.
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
            caller_execution: false,
            workspace: CommandWorkspaceRequirement::Required,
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
    ///
    /// The primary name matches only when the command supports the slash surface; aliases match
    /// whether or not it does.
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
            "queue.resume",
            "Queue: Review Resume Settings",
            "Review the settings a blocked queued message would resume with",
            "queue",
        ),
        CommandContribution::host_palette(
            "queue.confirm",
            "Queue: Confirm Resume",
            "Resume the blocked queued message with the reviewed settings",
            "queue",
        ),
        CommandContribution::host_palette(
            "queue.dismiss",
            "Queue: Dismiss Resume Review",
            "Close the resume review without resuming",
            "queue",
        ),
        CommandContribution::host_palette(
            "queue.cancel",
            "Queue: Cancel Blocked Message",
            "Cancel the blocked queued message so later messages run",
            "queue",
        ),
        CommandContribution::host_palette(
            "queue.end_interrupted",
            "Queue: End Interrupted Turn",
            "End an interrupted turn without replaying its tools",
            "queue",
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
/// * Unknown command.
/// * Invalid arguments.
/// * Execution failed.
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
    fn append_text_defaults_an_absent_format_to_plain_text() {
        let effect = serde_json::from_value::<CommandEffect>(serde_json::json!({
            "type": "append_text",
            "text": "* literal"
        }))
        .expect("append text without a format");

        assert_eq!(
            effect,
            CommandEffect::AppendText {
                text: "* literal".to_owned(),
                format: CommandTextFormat::PlainText,
            }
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
            caller_execution: false,
            workspace: CommandWorkspaceRequirement::Required,
        };

        assert_eq!(contribution.slash_name(), Some("example"));
        assert!(contribution.matches_slash_name("example"));
        assert!(contribution.matches_slash_name("ex"));
        assert!(!contribution.matches_slash_name("bcode.example.open"));
    }

    #[test]
    fn workspace_requirement_defaults_to_required_across_builds() {
        let declared = CommandContribution::host_palette("example", "Example", "Example", "test");
        let wire = serde_json::to_value(&declared).unwrap();
        // Contributions that need the workspace serialize exactly as before the field existed,
        // and such a contribution reads back as requiring it.
        assert!(wire.get("workspace").is_none());
        assert_eq!(
            serde_json::from_value::<CommandContribution>(wire)
                .unwrap()
                .workspace,
            CommandWorkspaceRequirement::Required
        );
        let free = CommandContribution {
            workspace: CommandWorkspaceRequirement::None,
            ..declared
        };
        let wire = serde_json::to_value(&free).unwrap();
        assert_eq!(wire["workspace"], "none");
        assert_eq!(
            serde_json::from_value::<CommandContribution>(wire).unwrap(),
            free
        );
    }

    #[test]
    fn command_invocation_context_is_separate_from_user_arguments() {
        let session_id = SessionId::new();
        let request = InvokeCommandRequest {
            command_id: "bcode.example.open".to_owned(),
            args: BTreeMap::from([("target".to_owned(), "user input".to_owned())]),
            context: Some(CommandInvocationContext::new(
                Some(session_id),
                std::path::Path::new("/workspace"),
            )),
        };

        let value = serde_json::to_value(&request).expect("serialize request");
        assert_eq!(value["args"]["target"], "user input");
        assert_eq!(value["context"]["session_id"], session_id.to_string());
        assert!(value["args"].get("session_id").is_none());
        assert!(value["args"].get("cwd").is_none());
        let decoded =
            serde_json::from_value::<InvokeCommandRequest>(value).expect("deserialize request");
        assert_eq!(decoded, request);
        assert_eq!(
            decoded.context.and_then(|context| context.session()),
            Some(session_id)
        );
    }

    #[test]
    fn strict_command_requests_refuse_undeclared_fields() {
        assert!(
            serde_json::from_value::<InvokeCommandRequest>(serde_json::json!({
                "command_id": "example",
                "unexpected": true
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<CommandEffect>(serde_json::json!({
                "type": "status",
                "message": "done",
                "unexpected": true
            }))
            .is_err()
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
            caller_execution: false,
            workspace: CommandWorkspaceRequirement::Required,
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
            caller_execution: false,
            workspace: CommandWorkspaceRequirement::Required,
        });

        let palette = registry.commands_for_surface(&CommandSurface::Palette);

        assert_eq!(palette.len(), 1);
        assert_eq!(palette[0].id, "example.palette");
    }
}
