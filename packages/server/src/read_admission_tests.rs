//! `read-admission/v1` end to end: a search by the filesystem plugin, the daemon as its host, and
//! the rules of the default agents.

// The fixture owns the daemon state for the whole test on purpose.
#![allow(clippy::significant_drop_tightening)]

use crate::client_tools_tests::{Fixture, fixture_with_agents};
use crate::{
    ServerAuthorizationCoordinator, TurnCancelState, admit_plugin_reads,
    invoke_plugin_tool_transport, prepare_server_tool,
};
use bcode_agent_runtime::{
    RuntimePermissionContext, ToolAuthorizationDecision, ToolAuthorizationRequest, ToolSource,
};
use bcode_session_models::{SessionId, TurnPermissionMode, TurnToolPolicy};
use bcode_tool::admission::read_admission;
use bcode_tool::{ToolInvocationServiceRequest, ToolInvocationServiceResolution};
use serde_json::{Value, json};

const RULES: &str = r#"
[agent.build.permission]
read = { "**" = "allow", "**/.env" = "deny", "**/secret/**" = "deny", "**/*.key" = "ask" }
"#;

async fn session(fixture: &Fixture) -> SessionId {
    let root = fixture.workspace.path().join("work");
    for (path, contents) in [
        ("a.rs", "needle\n"),
        (".env", "needle\n"),
        ("b.key", "needle\n"),
        ("secret/deep/c.txt", "needle\n"),
    ] {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
        std::fs::write(path, contents).expect("file");
    }
    let session = fixture.state.sessions.create_session(None, root).await;
    session.expect("session").id
}

/// Search as the build agent, after the call itself was authorized. Gives the files found and the
/// whole result.
async fn search(
    fixture: &Fixture,
    session_id: SessionId,
    mode: TurnPermissionMode,
    path: &str,
) -> (Vec<String>, Value) {
    let state = &fixture.state;
    let call = bcode_model::ToolCall {
        id: "search".to_owned(),
        name: "filesystem.grep".to_owned(),
        arguments: json!({
            "path": path, "pattern": "needle", "mode": "files", "include_hidden": true
        }),
    };
    let (tool, preparation) = prepare_server_tool(state, session_id, &call)
        .await
        .expect("preparation");
    let facts = bcode_agent_profile::tool_policy_authorization_metadata(
        &preparation.authorization,
        &call.name,
    )
    .expect("facts");
    let cancel_state = TurnCancelState::default();
    let request = ToolAuthorizationRequest {
        index: 0,
        call: call.clone(),
        tool: tool.clone(),
        facts: preparation.authorization,
        context: RuntimePermissionContext {
            session_id,
            agent_id: "build".to_owned(),
        },
    };
    let decision = ServerAuthorizationCoordinator::new(
        state,
        session_id,
        &cancel_state,
        1,
        TurnToolPolicy::Enabled,
        mode,
        "build",
    )
    .authorize_one(&request, None)
    .await;
    assert_eq!(decision, ToolAuthorizationDecision::Allow, "{path}");
    let ToolSource::Plugin { plugin_id } = tool.source else {
        panic!("the search belongs to a plugin");
    };
    let response = invoke_plugin_tool_transport(
        state,
        session_id,
        &call,
        &plugin_id,
        &facts,
        preparation.descriptor,
        &cancel_state,
        None,
        false,
        None,
    )
    .await
    .unwrap_or_else(|failure| panic!("{}", failure.message));
    assert!(!response.is_error, "{}", response.output);
    let result: Value = serde_json::from_str(&response.output).expect("a JSON result");
    let files = result["files"].as_array().expect("files").iter();
    let files = files
        .map(|file| {
            let file = std::path::Path::new(file.as_str().expect("a path"));
            file.file_name().expect("name").to_string_lossy().into()
        })
        .collect();
    (files, result)
}

#[tokio::test]
async fn a_search_leaves_out_what_the_rules_deny_or_ask_about() {
    let fixture = fixture_with_agents(true, RULES);
    let session_id = session(&fixture).await;
    let enforce = TurnPermissionMode::Enforce;
    for path in [".", "../work"] {
        let (files, result) = search(&fixture, session_id, enforce, path).await;
        assert_eq!(files, ["a.rs"], "{path}");
        assert_eq!(result["skipped"], json!({"denied": 3}), "{path}");
        assert_eq!(result["partial"], true);
        for name in [".env", "b.key", "c.txt", "deep"] {
            assert!(!result.to_string().contains(name), "{result}");
        }
    }
    // `**/secret/**` does not match the directory itself, but all of its files.
    let (files, result) = search(&fixture, session_id, enforce, "secret").await;
    assert_eq!(files, Vec::<String>::new());
    assert_eq!(result["skipped"], json!({"denied": 1}));
}

#[tokio::test]
async fn a_search_reads_every_file_where_the_rules_do_not_apply() {
    let fixture = fixture_with_agents(true, RULES);
    let session_id = session(&fixture).await;
    let everything = [".env", "a.rs", "b.key", "c.txt"];
    let (files, _) = search(&fixture, session_id, TurnPermissionMode::Bypass, ".").await;
    assert_eq!(files, everything);
    // Without a policy provider there are no rules at all.
    let fixture = fixture_with_agents(false, RULES);
    let session_id = session(&fixture).await;
    let (files, _) = search(&fixture, session_id, TurnPermissionMode::Enforce, ".").await;
    assert_eq!(files, everything);
}

#[tokio::test]
async fn read_admission_answers_only_the_authorized_call_and_bounded_absolute_paths() {
    let fixture = fixture_with_agents(true, RULES);
    let session_id = session(&fixture).await;
    let call = bcode_model::ToolCall {
        id: "call".to_owned(),
        name: "filesystem.grep".to_owned(),
        arguments: Value::Null,
    };
    let facts = bcode_agent_profile::ToolPolicyAuthorizationMetadata {
        requires_permission: false,
        aliases: Vec::new(),
        compatibility_aliases: Vec::new(),
        capabilities: Vec::new(),
        permission_category: None,
        operation: bcode_agent_profile::ToolPolicyOperation::Read { paths: Vec::new() },
        summary: None,
    };
    let ask = async |cancel_state: &TurnCancelState, invocation: &str, paths: Vec<String>| {
        let request = ToolInvocationServiceRequest {
            invocation_id: invocation.to_owned(),
            request_id: "one".to_owned(),
            route_id: None,
            interface_id: read_admission::INTERFACE_ID_STR.to_owned(),
            operation: read_admission::OP_SELECT.as_str().to_owned(),
            payload: json!({ "paths": paths }),
        };
        admit_plugin_reads(
            &fixture.state,
            session_id,
            &call,
            &facts,
            &request,
            cancel_state,
        )
        .await
    };
    let failure = |resolution| match resolution {
        ToolInvocationServiceResolution::Failed { code, .. } => code,
        other => panic!("{other:?}"),
    };
    let path = || vec!["/work/secret/a".to_owned(), "/work/a".to_owned()];
    let cancel_state = TurnCancelState::default();
    // The call was never authorized, so no rules are known to apply to it.
    assert_eq!(
        failure(ask(&cancel_state, "call", path()).await),
        "read_scope_unavailable"
    );
    cancel_state
        .process_admission_agents
        .lock()
        .expect("agents")
        .insert("call".to_owned(), "build".to_owned());
    assert_eq!(
        ask(&cancel_state, "call", path()).await,
        ToolInvocationServiceResolution::Responded {
            payload: json!({"readable": [false, true]})
        }
    );
    for paths in [
        vec!["relative".to_owned()],
        vec!["/a".to_owned(); bcode_tool::READ_ADMISSION_MAX_PATHS + 1],
    ] {
        assert_eq!(
            failure(ask(&cancel_state, "call", paths).await),
            "invalid_request"
        );
    }
    assert_eq!(
        ask(&cancel_state, "another", path()).await,
        ToolInvocationServiceResolution::Cancelled
    );
}
