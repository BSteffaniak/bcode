//! `read-admission/v1` end to end: the tools of the filesystem plugin that walk directories, the
//! daemon as their host, and the rules of the default agents.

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
use bcode_plugin_sdk::{NestedCall, ServiceOutcome, read_admission};
use bcode_session_models::{SessionId, TurnPermissionMode, TurnToolPolicy};
use bcode_tool::admission::read_admission::ReadSelection;
use bcode_tool::admission::read_admission::client::{SelectEndpoint, SelectRequest};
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
    let arguments = json!({
        "path": path, "pattern": "needle", "mode": "files", "include_hidden": true
    });
    let result = invoke(fixture, session_id, mode, "filesystem.grep", arguments).await;
    let files = result["files"].as_array().expect("files").iter();
    let files = files.map(file_name).collect();
    (files, result)
}

fn file_name(path: &Value) -> String {
    let path = std::path::Path::new(path.as_str().expect("a path"));
    let name = path.file_name().expect("name");
    name.to_string_lossy().into()
}

/// The result of a call of the build agent, after the call itself was authorized.
async fn invoke(
    fixture: &Fixture,
    session_id: SessionId,
    mode: TurnPermissionMode,
    tool: &str,
    arguments: Value,
) -> Value {
    let state = &fixture.state;
    let call = bcode_model::ToolCall {
        id: "search".to_owned(),
        name: tool.to_owned(),
        arguments,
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
    assert_eq!(decision, ToolAuthorizationDecision::Allow, "{call:?}");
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
    serde_json::from_str(&response.output).expect("a JSON result")
}

/// The names that `filesystem.list` and `filesystem.find` give for a directory, and both results.
async fn names(
    fixture: &Fixture,
    session_id: SessionId,
    mode: TurnPermissionMode,
    path: &str,
) -> [(Vec<String>, Value); 2] {
    let arguments = json!({"path": path, "recursive": true});
    let listed = invoke(fixture, session_id, mode, "filesystem.list", arguments).await;
    let arguments = json!({"path": path, "pattern": "*"});
    let found = invoke(fixture, session_id, mode, "filesystem.find", arguments).await;
    let sorted = |mut names: Vec<String>| {
        names.sort();
        names
    };
    let entries = listed["entries"].as_array().expect("entries").iter();
    let entries = entries.map(|entry| file_name(&entry["path"])).collect();
    let paths = found["paths"].as_array().expect("paths").iter();
    let paths = paths.map(file_name).collect();
    [(sorted(entries), listed), (sorted(paths), found)]
}

#[tokio::test]
async fn a_listing_leaves_out_names_that_the_rules_deny_or_ask_about() {
    let fixture = fixture_with_agents(true, RULES);
    let session_id = session(&fixture).await;
    let enforce = TurnPermissionMode::Enforce;
    for (path, expected, denied) in [
        (".", &["a.rs", "secret"][..], 4),
        ("../work/.//.", &["a.rs", "secret"], 4),
        ("secret", &[], 2),
    ] {
        for (names, result) in names(&fixture, session_id, enforce, path).await {
            assert_eq!(names, expected, "{result}");
            assert_eq!(result["skipped"], json!({"denied": denied}), "{result}");
            assert_eq!(result["partial"], true);
            for name in [".env", "b.key", "c.txt", "deep"] {
                assert!(!result.to_string().contains(name), "{result}");
            }
        }
    }
    let everything = [".env", "a.rs", "b.key", "c.txt", "deep", "secret"];
    let bypass = TurnPermissionMode::Bypass;
    for (names, result) in names(&fixture, session_id, bypass, ".").await {
        assert_eq!(names, everything);
        assert_eq!(result.get("skipped"), None);
    }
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
    let ask = async |cancel_state: &TurnCancelState, paths: Vec<String>| {
        let request = NestedCall::new::<SelectEndpoint>(&SelectRequest { paths }).expect("a call");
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
    let failure = |outcome| match outcome {
        ServiceOutcome::Failed { code, .. } => code,
        other => panic!("{other:?}"),
    };
    let path = || vec!["/work/secret/a".to_owned(), "/work/a".to_owned()];
    let cancel_state = TurnCancelState::default();
    // The call was never authorized, so no rules are known to apply to it.
    assert_eq!(
        failure(ask(&cancel_state, path()).await),
        "read_scope_unavailable"
    );
    cancel_state
        .process_admission_agents
        .lock()
        .expect("agents")
        .insert("call".to_owned(), "build".to_owned());
    assert_eq!(
        ask(&cancel_state, path()).await,
        ServiceOutcome::answer::<SelectEndpoint>(&ReadSelection {
            readable: vec![false, true]
        })
    );
    for paths in [
        vec!["relative".to_owned()],
        vec!["/a".to_owned(); read_admission::MAX_PATHS + 1],
    ] {
        assert_eq!(failure(ask(&cancel_state, paths).await), "invalid_request");
    }
    cancel_state.cancel().await;
    assert_eq!(ask(&cancel_state, path()).await, ServiceOutcome::Cancelled);
}

/// Rules that exist but give no answer may forbid any call, also one that only reads.
#[tokio::test]
async fn a_read_is_allowed_without_an_answer_only_when_there_are_no_rules() {
    use bcode_agent_profile::AgentDecision::{Allow, Ask, Deny};

    const FAILING_AGENTS: &str = "id='test.agents'\nname='Agents'\nversion='0.0.1'\n[[services]]\ninterface_id='agent-profile/v1'\nname='Agents'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n";
    let workspace = tempfile::tempdir().expect("workspace");
    let call = bcode_model::ToolCall {
        id: "read".to_owned(),
        name: "filesystem.read".to_owned(),
        arguments: json!({"path": "a"}),
    };
    let facts = bcode_agent_profile::ToolPolicyAuthorizationMetadata {
        requires_permission: false,
        aliases: Vec::new(),
        compatibility_aliases: Vec::new(),
        capabilities: Vec::new(),
        permission_category: None,
        operation: bcode_agent_profile::ToolPolicyOperation::Read {
            paths: vec!["a".to_owned()],
        },
        summary: None,
    };
    for (rules, unattended, expected) in [
        (false, false, Allow),
        (false, true, Allow),
        (true, false, Ask),
        (true, true, Deny),
    ] {
        let sessions = bcode_session::SessionManager::default();
        let session = sessions
            .create_session(None, workspace.path().to_path_buf())
            .await
            .expect("session");
        let mut state = crate::tests::test_server_state(sessions);
        state
            .startup_config
            .agent
            .entry("build".to_owned())
            .or_default()
            .permission
            .refuse_instead_of_asking = Some(unattended);
        if rules {
            state.plugins = crate::tests::load_test_plugins(
                &bcode_plugin::PluginSelection {
                    mode: bcode_plugin::PluginSelectionMode::Explicit,
                    enabled: std::iter::once("test.agents".to_owned()).collect(),
                    disabled: std::collections::BTreeSet::new(),
                },
                &[crate::tests::shared_test_plugin(FAILING_AGENTS, || {
                    crate::fixture_plugin::raw_definition(FAILING_AGENTS, |_, _| {
                        Box::pin(std::future::ready(Err(
                            bmux_plugin_sdk::author::Error::failed("the rules are gone"),
                        )))
                    })
                })],
            )
            .expect("load plugins");
        }
        let answer = crate::evaluate_agent_tool_policy_with_metadata(
            &state, session.id, "build", &call, &facts, None,
        )
        .await;
        assert_eq!(answer.decision, expected, "{rules} {unattended}");
        assert_eq!(answer.would_ask, expected == Deny);
        assert_eq!(
            answer
                .reason
                .is_some_and(|reason| reason.contains(crate::POLICY_UNAVAILABLE)),
            expected == Deny
        );
    }
}
