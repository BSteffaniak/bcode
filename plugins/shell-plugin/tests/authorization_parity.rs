#![cfg(feature = "native")]
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

use bcode_agent_profile::{ToolPolicyOperation, tool_policy_authorization_metadata};
use bcode_shell_plugin::ShellPlugin;
use bcode_tool::contract::v2::Tool as _;
use bcode_tool::{ToolInvocationDescriptor, ToolPreparationRequest, ToolPreparationResponse};
use bmux_plugin_sdk::author::Call;

/// The plugin's own preparation of one tool call.
fn prepare(tool_name: &str, arguments: serde_json::Value) -> ToolPreparationResponse {
    futures::executor::block_on(ShellPlugin.prepare_tool(
        &Call::detached(),
        ToolPreparationRequest {
            invocation: ToolInvocationDescriptor {
                invocation_id: "parity".to_owned(),
                tool_name: tool_name.to_owned(),
                arguments,
            },
            host_context: Vec::new(),
        },
    ))
    .expect("shell preparation")
}

fn preparation(source: &str) -> ToolPreparationResponse {
    prepare("shell.run", serde_json::json!({"command": source}))
}

#[test]
fn concurrent_entrypoint_produces_stable_authorization_facts() {
    for source in [
        "printf hello",
        "printf ok; rm generated",
        "cmd=printf; \"$cmd\" ok",
        "if true; then",
    ] {
        let first = preparation(source);
        let second = preparation(source);
        assert_eq!(first.authorization, second.authorization, "{source}");
        let metadata = tool_policy_authorization_metadata(&first.authorization, "shell.run")
            .expect("authorization metadata should decode");
        let ToolPolicyOperation::Command {
            command,
            working_directory: _,
            analysis,
            analysis_error,
        } = metadata.operation
        else {
            panic!("shell plugin must produce command policy");
        };
        assert_eq!(command.as_deref(), Some(source));
        assert_ne!(analysis.is_some(), analysis_error.is_some());
    }
}

#[test]
fn background_commands_are_authorized_exactly_like_foreground_commands() {
    for source in ["cargo test", "printf ok; rm generated", "if true; then"] {
        let foreground = prepare("shell.run", serde_json::json!({"command": source}));
        let background = prepare(
            "shell.run",
            serde_json::json!({"command": source, "background": true}),
        );
        assert_eq!(
            foreground.authorization, background.authorization,
            "{source}"
        );
    }
}

#[test]
fn shell_job_reads_need_no_permission_and_terminate_does() {
    for (action, mutates) in [
        ("status", false),
        ("output", false),
        ("wait", false),
        ("terminate", true),
    ] {
        let prepared = prepare(
            "shell.job",
            serde_json::json!({"job_id": "job-1", "action": action}),
        );
        let metadata = tool_policy_authorization_metadata(&prepared.authorization, "shell.job")
            .expect("authorization metadata should decode");
        assert_eq!(metadata.requires_permission, mutates, "{action}");
        assert_eq!(
            metadata.operation,
            if mutates {
                ToolPolicyOperation::Mutating
            } else {
                ToolPolicyOperation::ReadOnly
            },
            "{action}"
        );
    }
}
