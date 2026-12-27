//! What a session does and says when its permission configuration cannot be read.

use bcode_agent_profile::{AgentDecision, ToolPolicyAuthorizationMetadata, ToolPolicyOperation};
use bcode_session_models::SessionEventKind;

const TEST: &str =
    "permission_configuration_tests::an_unreadable_rule_makes_changes_ask_and_leaves_one_note";
const STATE: &str = "BCODE_PERMISSIONS_STATE";
const MARKER: &str = "BCODE_SERVER_ISOLATED_PERMISSION_CONFIGURATION";

#[tokio::test]
async fn an_unreadable_rule_makes_changes_ask_and_leaves_one_note() {
    if std::env::var_os(MARKER).is_none() {
        // The policy reads the state file that the environment names, so the test runs in a
        // process of its own.
        let home = tempfile::tempdir().expect("home");
        let output = std::process::Command::new(std::env::current_exe().expect("executable"))
            .args(["--exact", TEST, "--nocapture"])
            .env(MARKER, "1")
            .env("HOME", home.path())
            .env(STATE, home.path().join("permissions.toml"))
            .output()
            .expect("isolated test");
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let state_file = std::env::var_os(STATE).expect("state file");
    let fixture = crate::client_tools_tests::fixture_with_agents(
        true,
        "[agent.build.permission]\nwrite = { \"**\" = \"allow\", \"**/locked\" = \"deny\" }\n",
    );
    let session = fixture
        .state
        .sessions
        .create_session(None, fixture.workspace.path().to_path_buf())
        .await
        .expect("session")
        .id;
    let decide = |name: &str| {
        let path = fixture.workspace.path().join(name);
        let state = &fixture.state;
        async move {
            let call = bcode_model::ToolCall {
                id: "call".to_owned(),
                name: "filesystem.write".to_owned(),
                arguments: serde_json::json!({"path": path, "contents": ""}),
            };
            let metadata = ToolPolicyAuthorizationMetadata {
                requires_permission: true,
                aliases: Vec::new(),
                compatibility_aliases: Vec::new(),
                capabilities: Vec::new(),
                permission_category: Some("write".to_owned()),
                operation: ToolPolicyOperation::Write {
                    paths: vec![path.display().to_string()],
                    category: "write".to_owned(),
                },
                summary: None,
            };
            crate::evaluate_agent_tool_policy_with_metadata(
                state, session, "build", &call, &metadata, None,
            )
            .await
            .decision
        }
    };
    let broken = "[agent.build.permission]\nwrite = { \"**/secret\" = \"dney\" }\n";
    for (state, expected) in [
        ("", AgentDecision::Allow),
        (broken, AgentDecision::Ask),
        (broken, AgentDecision::Ask),
        ("", AgentDecision::Allow),
        ("not toml", AgentDecision::Ask),
    ] {
        std::fs::write(&state_file, state).expect("state");
        assert_eq!(decide("file").await, expected, "{state}");
        assert_eq!(decide("locked").await, AgentDecision::Deny, "{state}");
    }
    let history = fixture
        .state
        .sessions
        .session_history(session)
        .await
        .expect("history");
    drop(fixture);
    let notes = history
        .iter()
        .filter_map(|event| match &event.kind {
            SessionEventKind::PluginStatusNote { note_id, text, .. }
                if note_id == "permissions-load" =>
            {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert!(notes[0].contains("agent.build.permission.write.**/secret"));
    assert!(notes[1].contains("permissions.toml"));
}
