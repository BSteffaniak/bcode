#![cfg(feature = "native")]
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! What permission rules see of a `filesystem.grep` call.

use bcode_agent_policy::evaluate_tool_call;
use bcode_agent_policy_models::{Action, AgentConfig, PermissionConfig};
use bcode_agent_profile::{
    AgentDecision, EvaluateToolCallRequest, ToolPolicyOperation, tool_policy_authorization_metadata,
};
use bcode_filesystem_plugin::FilesystemPlugin;
use bcode_tool::contract::v2::Tool as _;
use bcode_tool::{ToolHostContextEntry, ToolInvocationDescriptor, ToolPreparationRequest};
use bmux_plugin_sdk::author::Call;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;

const TOOL: &str = "filesystem.grep";
const WORKSPACE: &str = if cfg!(windows) { r"C:\work" } else { "/work" };

/// The operation that the plugin declares for a call, before it runs.
fn operation(arguments: Value) -> (ToolPolicyOperation, Vec<String>, bool) {
    let request = ToolPreparationRequest {
        invocation: ToolInvocationDescriptor {
            invocation_id: "search".to_owned(),
            tool_name: TOOL.to_owned(),
            arguments,
        },
        host_context: vec![ToolHostContextEntry {
            schema: bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA.to_owned(),
            schema_version: bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION,
            payload: json!({"working_directory": WORKSPACE}),
        }],
    };
    let plugin = FilesystemPlugin::default();
    let call = Call::detached();
    let prepared = plugin.prepare_tool(&call, request);
    let prepared = futures::executor::block_on(prepared).expect("preparation");
    let metadata =
        tool_policy_authorization_metadata(&prepared.authorization, TOOL).expect("metadata");
    (
        metadata.operation,
        metadata.aliases,
        metadata.requires_permission,
    )
}

fn decide(arguments: Value) -> AgentDecision {
    let (operation, aliases, requires_permission) = operation(arguments);
    let config = AgentConfig {
        accent: None,
        tools: BTreeMap::from([(TOOL.to_owned(), true)]),
        permission: PermissionConfig {
            external_directory: Action::Deny,
            read: BTreeMap::from([
                ("**".to_owned(), Action::Allow),
                // The tools report absolute paths, so rules name them.
                (format!("{WORKSPACE}/secret/**"), Action::Deny),
            ]),
            ..PermissionConfig::default()
        },
    };
    let request = EvaluateToolCallRequest {
        client_profile: None,
        claimed: false,
        session_id: bcode_session_models::SessionId::new(),
        agent_id: "build".to_owned(),
        tool_name: TOOL.to_owned(),
        operation,
        aliases,
        requires_permission,
        policy_profile: None,
        cwd: Some(WORKSPACE.to_owned()),
        effective_config_toml: None,
    };
    evaluate_tool_call(&config, &request, Path::new(WORKSPACE))
        .response
        .decision
}

#[test]
fn an_excluded_path_stays_excluded_in_each_mode() {
    let variants = [
        json!({}),
        json!({"mode": "matches", "context": 3}),
        json!({"mode": "files"}),
        json!({"mode": "count"}),
        json!({"mode": "files", "regex": true, "whole_word": true, "smart_case": true}),
        json!({"mode": "count", "include_hidden": true, "include_ignored": true}),
        // No other argument can stand for a path that a rule would judge.
        json!({"glob": "src/**", "include": ["src/**/*.rs", "Cargo.toml"], "exclude": ["secret"], "types": ["rust"]}),
        json!({"patterns": ["x", "y"], "max_matches_per_file": 2}),
        json!({"cursor": "src/lib.rs:1"}),
    ];
    for (path, expected) in [
        ("src", AgentDecision::Allow),
        ("secret/keys", AgentDecision::Deny),
        ("secret/keys/private.pem", AgentDecision::Deny),
        ("../elsewhere", AgentDecision::Deny),
    ] {
        let plain = operation(json!({"path": path, "pattern": "x"}));
        for variant in &variants {
            let mut arguments = json!({"path": path});
            if variant.get("patterns").is_none() {
                arguments["pattern"] = json!("x");
            }
            arguments
                .as_object_mut()
                .expect("object")
                .extend(variant.as_object().expect("object").clone());
            assert_eq!(operation(arguments.clone()), plain, "{arguments}");
            assert_eq!(decide(arguments.clone()), expected, "{arguments}");
        }
    }
}
