//! Slash command registry metadata for the TUI.

use bcode_client::BcodeClient;
use bcode_command::CommandContribution;
use bcode_skill_models::SkillId;

/// Stable identity for a host-owned slash command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuiltinCommandId {
    /// Host-owned managed external session controls; never native tool execution.
    Native,
    Version,
    Sessions,
    Monitor,
    Search,
    Resync,
    RescanImports,
    New,
    Agent,
    Compact,
    Theme,
    Profile,
    Appearance,
    Streaming,
    Model,
    ModelStatus,
    ModelDefaults,
    PresetImport,
    AuthPool,
    Provider,
    Context,
    Cwd,
    Worktree,
    Skills,
    Skill,
    Thinking,
    Timeline,
    Jobs,
    Stop,
    CancelRuntime,
    Runtime,
    Permissions,
    /// Step the session into or out of permission bypass.
    Yolo,
    /// Leave Bcode, like the exit key.
    Exit,
    /// Decide about a queued message that needs attention.
    Queue,
}

/// Resolved host-owned slash command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinSlashCommand {
    id: BuiltinCommandId,
}

impl BuiltinSlashCommand {
    /// Return the stable command identity.
    #[must_use]
    pub const fn id(self) -> BuiltinCommandId {
        self.id
    }
}

/// Static metadata for a slash completion item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlashCompletion {
    command: &'static str,
    description: &'static str,
}

impl SlashCompletion {
    /// Return replacement command text.
    #[must_use]
    pub const fn command(self) -> &'static str {
        self.command
    }

    /// Return completion description.
    #[must_use]
    pub const fn description(self) -> &'static str {
        self.description
    }
}

#[derive(Debug, Clone, Copy)]
struct BuiltinCommandSpec {
    id: BuiltinCommandId,
    names: &'static [&'static str],
    completions: &'static [SlashCompletion],
}

macro_rules! completion {
    ($command:literal, $description:literal) => {
        SlashCompletion {
            command: $command,
            description: $description,
        }
    };
}

const BUILTIN_COMMANDS: &[BuiltinCommandSpec] = &[
    BuiltinCommandSpec {
        id: BuiltinCommandId::Native,
        names: &["native"],
        completions: &[
            completion!(
                "/native status",
                "Inspect canonical prepared/confirmed native target without plugin calls"
            ),
            completion!(
                "/native history",
                "Read bounded canonical native history; /native respond answers a native request"
            ),
        ],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Exit,
        names: &["exit", "quit"],
        completions: &[
            completion!("/exit", "Exit Bcode"),
            completion!("/quit", "Exit Bcode"),
        ],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Version,
        names: &["version"],
        completions: &[completion!("/version", "Show detailed build information")],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Sessions,
        names: &["sessions", "resume"],
        completions: &[
            completion!("/sessions", "Go on with another session"),
            completion!("/resume", "Go on with another session"),
        ],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Monitor,
        names: &["monitor"],
        completions: &[completion!("/monitor", "Open child-session monitor")],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Search,
        names: &["search"],
        completions: &[completion!("/search", "Search session transcripts")],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Permissions,
        names: &["permissions"],
        completions: &[completion!(
            "/permissions",
            "Refresh and review pending permissions"
        )],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Queue,
        names: &["queue"],
        completions: &[
            completion!(
                "/queue resume",
                "Review the settings a blocked queued message would resume with"
            ),
            completion!(
                "/queue confirm",
                "Resume the blocked queued message with the reviewed settings"
            ),
            completion!("/queue dismiss", "Close the resume review without resuming"),
            completion!(
                "/queue cancel",
                "Cancel the blocked queued message so later messages run"
            ),
            completion!(
                "/queue end-interrupted",
                "End an interrupted turn without replaying its tools"
            ),
        ],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Yolo,
        names: &["yolo"],
        completions: &[
            completion!(
                "/yolo",
                "Step this session into or out of permission bypass"
            ),
            completion!("/yolo off", "Step this session out of permission bypass"),
            completion!(
                "/yolo always",
                "Step into permission bypass and stop asking first"
            ),
        ],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Resync,
        names: &["resync"],
        completions: &[completion!("/resync", "Resynchronize the active session")],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::RescanImports,
        names: &["rescan-imports"],
        completions: &[completion!(
            "/rescan-imports",
            "Search again for sessions of other agents"
        )],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::New,
        names: &["new"],
        completions: &[completion!("/new", "Create and switch to a new session")],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Agent,
        names: &["plan", "build", "agent"],
        completions: &[
            completion!("/plan", "Switch to plan agent"),
            completion!("/build", "Switch to build agent"),
            completion!("/agent ", "Set session agent by id"),
        ],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Compact,
        names: &["compact"],
        completions: &[completion!("/compact", "Compact current session context")],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Theme,
        names: &["theme"],
        completions: &[
            completion!("/theme", "Pick a palette in the appearance picker"),
            completion!("/theme preview ", "Preview bundled theme"),
            completion!("/theme apply ", "Persist bundled theme"),
            completion!("/theme cancel", "Cancel theme preview"),
        ],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Profile,
        names: &["profile"],
        completions: &[
            completion!("/profile", "Pick a profile in the appearance picker"),
            completion!("/profile list", "List interface profiles"),
            completion!("/profile apply ", "Persist an interface profile"),
            completion!("/profile reset", "Clear the saved profile"),
        ],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Appearance,
        names: &["appearance"],
        completions: &[completion!(
            "/appearance",
            "Pick palette and profile together with a live preview"
        )],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Streaming,
        names: &["streaming"],
        completions: &[completion!(
            "/streaming",
            "Compare and tune streaming presentation"
        )],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Model,
        names: &["model", "models", "set-model"],
        completions: &[
            completion!("/model", "Open model picker"),
            completion!("/models", "Open model picker"),
            completion!("/set-model ", "Set model by id"),
        ],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::ModelStatus,
        names: &["model-status"],
        completions: &[completion!(
            "/model-status",
            "Explain model and account selection"
        )],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::ModelDefaults,
        names: &["model-defaults"],
        completions: &[completion!(
            "/model-defaults",
            "Inspect defaults for new sessions"
        )],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::PresetImport,
        names: &["preset-import"],
        completions: &[
            completion!(
                "/preset-import active ",
                "Review the configured target as a named preset"
            ),
            completion!(
                "/preset-import profile ",
                "Review a model profile as a named preset"
            ),
            completion!("/preset-import cancel", "Discard the pending preset review"),
        ],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::AuthPool,
        names: &["auth-pool", "subscriptions"],
        completions: &[
            completion!("/auth-pool", "Choose account routing; keep model unchanged"),
            completion!(
                "/subscriptions",
                "Choose account routing; keep model unchanged"
            ),
        ],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Provider,
        names: &["provider", "set-provider"],
        completions: &[
            completion!("/provider", "Show current provider"),
            completion!("/set-provider ", "Set provider by id"),
        ],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Context,
        names: &["context-strategy", "context"],
        completions: &[
            completion!("/context", "Show session context strategy"),
            completion!("/context-strategy", "Show session context strategy"),
        ],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Cwd,
        names: &["cwd"],
        completions: &[completion!("/cwd", "Change session working directory")],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Worktree,
        names: &["worktree", "worktrees"],
        completions: &[
            completion!("/worktree", "Create worktree"),
            completion!("/worktrees", "Create worktree"),
            completion!("/worktree list", "List Git worktrees"),
            completion!("/worktree create", "Open worktree create dialog"),
            completion!("/worktree attach ", "Set session working directory"),
        ],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Skills,
        names: &["skills"],
        completions: &[completion!("/skills", "Open skill picker")],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Skill,
        names: &["skill"],
        completions: &[
            completion!("/skill ", "Invoke skill by id"),
            completion!("/skill describe ", "Describe skill by id"),
        ],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Thinking,
        names: &["thinking"],
        completions: &[
            completion!("/thinking", "Open reasoning output settings"),
            completion!("/thinking status", "Show reasoning output status"),
            completion!(
                "/thinking capabilities",
                "Show model reasoning capabilities"
            ),
            completion!(
                "/thinking effort",
                "Open reasoning settings focused on effort"
            ),
            completion!(
                "/thinking summary",
                "Open reasoning settings focused on summary"
            ),
        ],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Timeline,
        names: &["timeline"],
        completions: &[completion!("/timeline", "Browse user messages")],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Jobs,
        names: &["jobs"],
        completions: &[completion!("/jobs", "See, follow and stop background jobs")],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Stop,
        names: &["stop"],
        completions: &[completion!("/stop", "Stop the active turn")],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::CancelRuntime,
        names: &["cancel-runtime"],
        completions: &[completion!("/cancel-runtime ", "Cancel runtime work by id")],
    },
    BuiltinCommandSpec {
        id: BuiltinCommandId::Runtime,
        names: &["runtime", "status"],
        completions: &[
            completion!("/runtime", "Show runtime status"),
            completion!("/status", "Show runtime status"),
        ],
    },
];

/// Resolution for a submitted slash command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashResolution {
    /// Command resolved to a builtin slash command.
    Builtin(BuiltinSlashCommand),
    /// Command resolved to a non-conflicting skill alias.
    SkillAlias {
        skill_id: SkillId,
        arguments: String,
    },
    /// Command resolved to a plugin-owned slash contribution.
    PluginCommand(Box<CommandContribution>),
    /// Command did not resolve to any known slash command.
    Unknown,
}

impl SlashResolution {}

/// Return slash completion metadata derived from the builtin command catalog.
pub fn static_completions() -> impl Iterator<Item = SlashCompletion> {
    BUILTIN_COMMANDS
        .iter()
        .flat_map(|command| command.completions.iter().copied())
}

/// Return builtin completions paired with the command identity that executes them.
pub fn builtin_completions() -> impl Iterator<Item = (BuiltinCommandId, SlashCompletion)> {
    BUILTIN_COMMANDS.iter().flat_map(|command| {
        command
            .completions
            .iter()
            .map(move |completion| (command.id, *completion))
    })
}

/// Return the builtin command matching a command name without a leading slash.
#[must_use]
pub fn builtin_command(command: &str) -> Option<BuiltinSlashCommand> {
    BUILTIN_COMMANDS
        .iter()
        .find(|candidate| candidate.names.contains(&command))
        .map(|candidate| BuiltinSlashCommand { id: candidate.id })
}

/// Return true when the command name is a builtin slash command.
#[must_use]
pub fn is_builtin_command_name(command: &str) -> bool {
    builtin_command(command).is_some()
}

/// Return the first slash command token without its leading slash.
#[must_use]
pub fn slash_command_name(message: &str) -> Option<&str> {
    message
        .strip_prefix('/')
        .and_then(|command| command.split_whitespace().next())
}

fn slash_command_arguments(message: &str) -> String {
    message
        .strip_prefix('/')
        .and_then(|command| command.split_once(char::is_whitespace))
        .map_or_else(String::new, |(_command, arguments)| {
            arguments.trim_start().to_owned()
        })
}

/// Return true when a skill ID can be exposed as a top-level slash alias.
#[must_use]
pub fn is_non_conflicting_skill_alias(skill_id: &SkillId) -> bool {
    !is_builtin_command_name(skill_id.as_str())
}

/// Resolve a submitted slash command without executing side effects.
///
/// # Errors
///
/// Returns an error when dynamic skill discovery fails.
pub async fn resolve(
    client: &BcodeClient,
    session_id: Option<bcode_session_models::SessionId>,
    message: &str,
) -> Result<SlashResolution, bcode_client::ClientError> {
    let Some(command) = slash_command_name(message) else {
        return Ok(SlashResolution::Unknown);
    };
    if let Some(builtin) = builtin_command(command) {
        return Ok(SlashResolution::Builtin(builtin));
    }
    let contributions = client.plugin_contributions().await?;
    if let Some(contribution) = contributions
        .command_contributions
        .into_iter()
        .find(|candidate| candidate.matches_slash_name(command))
    {
        return Ok(SlashResolution::PluginCommand(Box::new(contribution)));
    }
    let skills = client.list_skills(session_id).await?;
    let Some(skill) = skills
        .skills
        .into_iter()
        .find(|skill| skill.id.as_str() == command && is_non_conflicting_skill_alias(&skill.id))
    else {
        return Ok(SlashResolution::Unknown);
    };
    Ok(SlashResolution::SkillAlias {
        skill_id: skill.id,
        arguments: slash_command_arguments(message),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goal_is_available_to_plugin_command_resolution() {
        assert!(builtin_command("goal").is_none());
        assert!(!is_builtin_command_name("goal"));
        assert!(static_completions().all(|completion| completion.command() != "/goal"));
    }

    #[test]
    fn monitor_is_discoverable_and_resolves_to_builtin() {
        assert_eq!(
            builtin_command("monitor").unwrap().id(),
            BuiltinCommandId::Monitor
        );
        assert!(static_completions().any(|completion| completion.command() == "/monitor"));
        assert!(!is_non_conflicting_skill_alias(&SkillId::new("monitor")));
    }

    #[test]
    fn search_is_discoverable_and_reserved_as_a_builtin() {
        assert!(static_completions().any(|completion| {
            completion.command() == "/search"
                && completion.description().contains("session transcripts")
        }));
        assert!(is_builtin_command_name("search"));
        assert!(!is_non_conflicting_skill_alias(&SkillId::new("search")));
    }

    #[test]
    fn fork_and_clone_are_not_host_builtins() {
        assert!(!is_builtin_command_name("fork"));
        assert!(!is_builtin_command_name("clone"));
        assert!(
            static_completions()
                .all(|completion| !matches!(completion.command(), "/fork" | "/clone"))
        );
    }

    #[test]
    fn every_builtin_name_is_discoverable_and_unique() {
        let mut names = std::collections::BTreeSet::new();
        for spec in BUILTIN_COMMANDS {
            assert!(
                !spec.completions.is_empty(),
                "builtin {:?} has no slash completion",
                spec.id
            );
            for name in spec.names {
                assert!(names.insert(*name), "duplicate builtin slash name: {name}");
                assert!(
                    spec.completions.iter().any(|completion| {
                        completion
                            .command()
                            .trim_start_matches('/')
                            .split_whitespace()
                            .next()
                            == Some(*name)
                    }),
                    "builtin slash name is not discoverable: {name}"
                );
                assert_eq!(
                    builtin_command(name).map(BuiltinSlashCommand::id),
                    Some(spec.id)
                );
            }
        }
    }

    #[test]
    fn cwd_opens_an_interactive_command() {
        assert!(static_completions().any(|completion| {
            completion.command() == "/cwd" && completion.description().contains("working directory")
        }));
        assert_eq!(
            builtin_command("cwd").map(BuiltinSlashCommand::id),
            Some(BuiltinCommandId::Cwd)
        );
    }

    #[test]
    fn version_is_discoverable() {
        assert!(static_completions().any(|completion| {
            completion.command() == "/version"
                && completion.description().contains("build information")
        }));
    }
}
