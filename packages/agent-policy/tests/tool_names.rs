//! A tool is turned on or off by its own name before its aliases.

use bcode_agent_policy::{AgentConfig, evaluate_tool_call};
use bcode_agent_profile::{AgentDecision, EvaluateToolCallRequest, ToolPolicyOperation};
use std::path::Path;

fn decide(tool: &str, aliases: &[&str], tools: &[(&str, bool)]) -> AgentDecision {
    let mut config: AgentConfig = toml::from_str(
        "[permission]\ncommand = { \"*\" = \"allow\" }\nedit = { \"**\" = \"allow\" }\n",
    )
    .expect("rules");
    for (name, enabled) in tools {
        config.tools.insert((*name).to_owned(), *enabled);
    }
    let operation = if tool == "shell.run" {
        let request = bcode_shell_command_analysis_models::ShellAnalysisRequest::posix("ls");
        ToolPolicyOperation::Command {
            command: Some("ls".to_owned()),
            working_directory: None,
            analysis: bcode_shell_command_analysis::analyze(&request).ok(),
            analysis_error: None,
        }
    } else {
        ToolPolicyOperation::Write {
            paths: vec!["/work/a".to_owned()],
            category: "edit".to_owned(),
        }
    };
    let request = EvaluateToolCallRequest {
        client_profile: None,
        claimed: false,
        session_id: bcode_session_models::SessionId::new(),
        agent_id: "build".to_owned(),
        tool_name: tool.to_owned(),
        operation,
        aliases: aliases.iter().map(ToString::to_string).collect(),
        requires_permission: true,
        policy_profile: None,
        cwd: Some("/work".to_owned()),
        authorized_worktree: None,
        effective_config_toml: None,
    };
    evaluate_tool_call(&config, &request, Path::new("/work"))
        .response
        .decision
}

#[test]
fn the_name_of_a_tool_decides_before_its_aliases() {
    use AgentDecision::{Allow, Deny};
    // Aliases that sort before and after the name, so the order of names cannot matter.
    for (tool, aliases) in [
        ("shell.run", ["command", "zsh"]),
        ("filesystem.edit", ["edit", "write"]),
    ] {
        let [first, last] = aliases;
        for (tools, expected) in [
            (vec![(tool, false), (first, true), (last, true)], Deny),
            (vec![(tool, true), (first, false), (last, false)], Allow),
            (vec![(first, false)], Deny),
            (vec![(first, true), (last, false)], Deny),
            (vec![(first, false), (last, true)], Deny),
            (vec![(first, true), (last, true)], Allow),
        ] {
            assert_eq!(
                decide(tool, &aliases, &tools),
                expected,
                "{tool}: {tools:?}"
            );
        }
    }
}
