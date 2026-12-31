use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use bcode_plugin_sdk::prompt_contribution::{PromptContributionRequest, PromptSection};
use bcode_tool::{
    ToolInvocationDescriptor, ToolInvocationRequest, ToolInvocationResult, ToolPreparationRequest,
};
use serde_json::json;

use crate::context::{
    BmuxRuntime, MAX_SESSIONS, detect_environment_from, path_exists, validate_selector,
};
use crate::guidance::{HEADING, prompt_sections};
use crate::tools::{
    BMUX_CONTEXT_ARTIFACT_SCHEMA, BMUX_CONTEXT_TOOL, BmuxContextSnapshot, invoke, list_tools,
    prepare,
};

fn env_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn prompt_request(tools: &[&str]) -> PromptContributionRequest {
    PromptContributionRequest {
        session_id: "session-1".to_owned(),
        agent_id: Some("build".to_owned()),
        offered_tools: tools.iter().map(|tool| (*tool).to_owned()).collect(),
        working_directory: Some("/tmp/repo".to_owned()),
        ..Default::default()
    }
}

#[cfg(unix)]
fn write_fake_bmux(dir: &std::path::Path, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;

    let script = dir.join("fake-bmux");
    std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).expect("write fake bmux");
    let mut permissions = std::fs::metadata(&script).expect("metadata").permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&script, permissions).expect("chmod");
    assert!(path_exists(&script));
    script
}

#[test]
fn detects_absent_bmux_environment_cleanly() {
    let env = detect_environment_from(|_| None);
    assert!(!env.detected);
    assert!(!env.in_pane);
    assert!(!env.has_shell_marker);
    assert_eq!(env.pane_id, None);
    assert_eq!(env.term_program, None);
    assert_eq!(env.nested_multiplexer, None);
}

#[test]
fn detects_pane_environment_and_redacts_shell_marker() {
    let secret_marker = "super-secret-pane-token-987654";
    let vars = env_map(&[
        ("BMUX_PANE", "1"),
        ("BMUX_PANE_ID", "11111111-2222-3333-4444-555555555555"),
        ("BMUX_SHELL_MARKER", secret_marker),
        ("TERM_PROGRAM", "bmux"),
        ("TERM_PROGRAM_VERSION", "0.0.1-alpha.5"),
        ("BMUX_RUNTIME_NAME", "dev"),
        ("BMUX_TARGET", "local"),
        ("BMUX_SLOT_NAME", "nightly"),
        ("TMUX", "/tmp/tmux-1000/default,123,0"),
    ]);

    let env = detect_environment_from(|key| vars.get(key).cloned());
    assert!(env.detected);
    assert!(env.in_pane);
    assert!(env.has_shell_marker);
    assert_eq!(
        env.pane_id.as_deref(),
        Some("11111111-2222-3333-4444-555555555555")
    );
    assert_eq!(env.term_program.as_deref(), Some("bmux"));
    assert_eq!(env.term_program_version.as_deref(), Some("0.0.1-alpha.5"));
    assert_eq!(env.runtime_name.as_deref(), Some("dev"));
    assert_eq!(env.target.as_deref(), Some("local"));
    assert_eq!(env.slot_name.as_deref(), Some("nightly"));
    assert_eq!(env.nested_multiplexer.as_deref(), Some("tmux"));

    let serialized = serde_json::to_string(&env).expect("serialize env");
    assert!(
        !serialized.contains(secret_marker),
        "BMUX_SHELL_MARKER must never be exposed: {serialized}"
    );
}

#[test]
fn detects_runtime_only_environment_without_claiming_in_pane() {
    let vars = env_map(&[
        ("BMUX_PANE", "0"),
        ("BMUX_RUNTIME_DIR", "/run/user/1000/bmux"),
        ("TERM_PROGRAM", "WezTerm"),
        ("TERM_PROGRAM_VERSION", "2026"),
    ]);

    let env = detect_environment_from(|key| vars.get(key).cloned());
    assert!(env.detected);
    assert!(!env.in_pane);
    assert_eq!(env.runtime_dir.as_deref(), Some("/run/user/1000/bmux"));
    assert_eq!(env.term_program, None);
    assert_eq!(env.term_program_version, None);
}

#[test]
fn rejects_invalid_selectors_fail_closed() {
    for invalid in ["", "   ", "-flag", "--session", "bad\nname", "bad\x07bell"] {
        assert!(
            validate_selector("session", invalid).is_err(),
            "expected rejection for {invalid:?}"
        );
    }
    let too_long = "a".repeat(200);
    assert!(validate_selector("target", &too_long).is_err());
    assert_eq!(
        validate_selector("session", " dev-main ").unwrap(),
        "dev-main"
    );
}

#[test]
fn prompt_contribution_is_empty_without_bmux_and_cache_stable_inside_bmux() {
    let absent = detect_environment_from(|_| None);
    assert_eq!(
        prompt_sections(&prompt_request(&[BMUX_CONTEXT_TOOL]), &absent, true),
        Vec::<PromptSection>::new()
    );

    let secret_marker = "secret-marker-never-in-prompt";
    let vars = env_map(&[
        ("BMUX_PANE", "1"),
        ("BMUX_PANE_ID", "pane-abc"),
        ("BMUX_SHELL_MARKER", secret_marker),
        ("BMUX_RUNTIME_NAME", "work"),
    ]);
    let present = detect_environment_from(|key| vars.get(key).cloned());

    // Disabled by plugin config.
    assert_eq!(
        prompt_sections(&prompt_request(&[BMUX_CONTEXT_TOOL]), &present, false),
        Vec::<PromptSection>::new()
    );

    // Without bmux.context offered: environment facts only, no tool mention.
    let without_tool = prompt_sections(&prompt_request(&["shell.run"]), &present, true);
    assert_eq!(without_tool.len(), 1);
    assert_eq!(without_tool[0].heading, HEADING);
    assert!(without_tool[0].is_within_bounds());
    assert!(without_tool[0].text.contains("pane-abc"));
    assert!(without_tool[0].text.contains("runtime=work"));
    assert!(!without_tool[0].text.contains(BMUX_CONTEXT_TOOL));
    assert!(!without_tool[0].text.contains(secret_marker));

    // With bmux.context offered: includes tool mention and is deterministic.
    let with_tool_a = prompt_sections(&prompt_request(&[BMUX_CONTEXT_TOOL]), &present, true);
    let with_tool_b = prompt_sections(&prompt_request(&[BMUX_CONTEXT_TOOL]), &present, true);
    assert_eq!(with_tool_a, with_tool_b);
    assert_eq!(with_tool_a.len(), 1);
    assert!(with_tool_a[0].is_within_bounds());
    assert!(with_tool_a[0].text.contains(BMUX_CONTEXT_TOOL));
    assert!(!with_tool_a[0].text.contains(secret_marker));
}

#[test]
fn missing_bmux_cli_degrades_gracefully_for_service_and_tool() {
    let runtime = BmuxRuntime::fixed(
        BTreeMap::new(),
        "/nonexistent/bmux-binary-that-does-not-exist",
        Duration::from_millis(500),
    );

    let ctx = runtime
        .detect_context(true, None)
        .expect("detect context without CLI");
    assert!(!ctx.environment.detected);
    let avail = ctx.availability.expect("availability probed");
    assert!(!avail.cli_available);
    assert!(!avail.server_running);
    assert!(avail.unavailable_reason.is_some());
    assert!(ctx.capabilities.context_detection);
    assert!(ctx.capabilities.list_sessions);

    let sessions = runtime.list_sessions(None).expect("list sessions");
    assert!(!sessions.availability.cli_available);
    assert_eq!(sessions.sessions, Vec::new());

    let tabs = runtime.list_tabs(None, None).expect("list tabs");
    assert!(!tabs.availability.cli_available);
    assert_eq!(tabs.tabs, Vec::new());

    let agents = runtime.list_pane_agents(None).expect("list pane agents");
    assert!(!agents.availability.cli_available);
    assert_eq!(agents.panes, Vec::new());

    // Tool invocation also degrades gracefully without returning an error.
    let invocation = ToolInvocationRequest {
        tool_call_id: "call-1".to_owned(),
        name: BMUX_CONTEXT_TOOL.to_owned(),
        arguments: json!({}),
        preparation_descriptor: json!(null),
    };
    let response = invoke(&runtime, &invocation);
    assert!(!response.is_error, "{}", response.output);
    let snapshot: BmuxContextSnapshot =
        serde_json::from_str(&response.output).expect("snapshot json");
    assert!(!snapshot.environment.detected);
    assert!(!snapshot.availability.as_ref().unwrap().cli_available);
    assert_eq!(snapshot.sessions, Vec::new());
    assert_eq!(snapshot.tabs, Vec::new());
    assert_eq!(snapshot.pane_agents, Vec::new());
    match response.result {
        Some(ToolInvocationResult::Artifact { artifact }) => {
            assert_eq!(artifact.schema, BMUX_CONTEXT_ARTIFACT_SCHEMA);
            assert_eq!(artifact.schema_version, 1);
            assert_eq!(artifact.producer_plugin_id, crate::PLUGIN_ID);
        }
        other => panic!("expected artifact result, got {other:?}"),
    }
}

#[test]
fn tool_discovery_and_preparation_are_read_only_and_validate_arguments() {
    let list = list_tools();
    assert!(list.is_runtime_stable());
    assert_eq!(list.tools.len(), 1);
    assert_eq!(list.tools[0].name, BMUX_CONTEXT_TOOL);
    assert!(list.discovery[BMUX_CONTEXT_TOOL].allows(true, false));

    let valid_req = ToolPreparationRequest {
        invocation: ToolInvocationDescriptor {
            invocation_id: "inv-1".to_owned(),
            tool_name: BMUX_CONTEXT_TOOL.to_owned(),
            arguments: json!({"include_live": false, "session": "dev"}),
        },
        host_context: Vec::new(),
    };
    let prepared = prepare(&valid_req).expect("valid preparation");
    assert!(
        prepared
            .authorization
            .iter()
            .any(|fact| fact.resource.as_deref() == Some(BMUX_CONTEXT_TOOL)),
        "{:?}",
        prepared.authorization
    );
    assert_eq!(
        prepared.descriptor,
        json!({"include_live": false, "session": "dev", "target": null})
    );

    // Invalid selector fails closed during preparation.
    let invalid_req = ToolPreparationRequest {
        invocation: ToolInvocationDescriptor {
            invocation_id: "inv-2".to_owned(),
            tool_name: BMUX_CONTEXT_TOOL.to_owned(),
            arguments: json!({"session": "--evil-flag"}),
        },
        host_context: Vec::new(),
    };
    assert!(prepare(&invalid_req).is_err());

    // Unknown argument fails closed during preparation.
    let unknown_arg_req = ToolPreparationRequest {
        invocation: ToolInvocationDescriptor {
            invocation_id: "inv-3".to_owned(),
            tool_name: BMUX_CONTEXT_TOOL.to_owned(),
            arguments: json!({"unknown_field": true}),
        },
        host_context: Vec::new(),
    };
    assert!(prepare(&unknown_arg_req).is_err());
}

#[cfg(unix)]
#[test]
fn live_bmux_cli_inspection_parses_sessions_tabs_and_pane_agents() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let script = write_fake_bmux(
        tmp.path(),
        r#"
if [ "$1" = "--target" ]; then
    shift 2
fi
case "$1" in
    server)
        echo '{"running":true,"cli_build":"test-build-123"}'
        ;;
    list-sessions)
        echo '[{"id":"sess-1","name":"dev","client_count":2}]'
        ;;
    list-tabs)
        if [ "$2" = "--session" ] && [ "$3" = "dev" ]; then
            echo '{"tabs":[{"id":"tab-1","name":"editor","active":true,"workspace":"main","workspace_id":"ws-1"}]}'
        else
            echo '{"tabs":[{"id":"tab-1","name":"editor","active":true,"workspace":"main","workspace_id":"ws-1"},{"id":"tab-2","name":"logs","active":false,"workspace":"main","workspace_id":"ws-1"}]}'
        fi
        ;;
    agents)
        printf '{"panes":[{"session_id":"sess-1","pane_id":"pane-1","agent":"bcode","state":"working","source":"report","message":"hello\\nworld"}],"revision":4}\n'
        ;;
    *)
        echo "unexpected args: $*" >&2
        exit 1
        ;;
esac
"#,
    );

    let vars = env_map(&[
        ("BMUX_PANE", "1"),
        ("BMUX_PANE_ID", "pane-1"),
        ("BMUX_SHELL_MARKER", "secret-token-xyz"),
    ]);
    let runtime = BmuxRuntime::fixed(vars, script, Duration::from_secs(2));

    let ctx = runtime.detect_context(true, None).expect("context");
    assert!(ctx.environment.in_pane);
    assert!(ctx.environment.has_shell_marker);
    let avail = ctx.availability.expect("availability");
    assert!(avail.cli_available);
    assert!(avail.server_running);
    assert_eq!(avail.cli_build.as_deref(), Some("test-build-123"));
    assert_eq!(avail.unavailable_reason, None);

    let sessions = runtime.list_sessions(None).expect("sessions");
    assert_eq!(sessions.sessions.len(), 1);
    assert_eq!(sessions.sessions[0].id, "sess-1");
    assert_eq!(sessions.sessions[0].name.as_deref(), Some("dev"));
    assert_eq!(sessions.sessions[0].client_count, 2);
    assert!(!sessions.truncated);

    let filtered_tabs = runtime.list_tabs(Some("dev"), None).expect("filtered tabs");
    assert_eq!(filtered_tabs.tabs.len(), 1);
    assert_eq!(filtered_tabs.tabs[0].name, "editor");
    assert!(filtered_tabs.tabs[0].active);

    let agents = runtime.list_pane_agents(None).expect("agents");
    assert_eq!(agents.panes.len(), 1);
    assert_eq!(agents.panes[0].agent, "bcode");
    assert_eq!(agents.panes[0].state, "working");
    assert_eq!(agents.panes[0].message.as_deref(), Some("hello world"));

    // End-to-end tool invocation with include_live=true and session filter.
    let prep = prepare(&ToolPreparationRequest {
        invocation: ToolInvocationDescriptor {
            invocation_id: "inv-live".to_owned(),
            tool_name: BMUX_CONTEXT_TOOL.to_owned(),
            arguments: json!({"include_live": true, "session": "dev"}),
        },
        host_context: Vec::new(),
    })
    .expect("prepare");
    let response = invoke(
        &runtime,
        &ToolInvocationRequest {
            tool_call_id: "call-live".to_owned(),
            name: BMUX_CONTEXT_TOOL.to_owned(),
            arguments: json!({"include_live": true, "session": "dev"}),
            preparation_descriptor: prep.descriptor,
        },
    );
    assert!(!response.is_error, "{}", response.output);
    assert!(!response.output.contains("secret-token-xyz"));
    let snapshot: BmuxContextSnapshot = serde_json::from_str(&response.output).expect("snapshot");
    assert_eq!(snapshot.sessions.len(), 1);
    assert_eq!(snapshot.tabs.len(), 1);
    assert_eq!(snapshot.pane_agents.len(), 1);
}

#[cfg(unix)]
#[test]
fn stopped_server_and_timeout_and_truncation_are_handled_safely() {
    let tmp = tempfile::tempdir().expect("tempdir");

    // 1. Stopped BMUX server.
    let stopped_script = write_fake_bmux(
        tmp.path(),
        r#"
echo '{"running":false,"cli_build":"test-build-123"}'
"#,
    );
    let stopped_runtime =
        BmuxRuntime::fixed(BTreeMap::new(), stopped_script, Duration::from_secs(2));
    let stopped_sessions = stopped_runtime.list_sessions(None).expect("stopped");
    assert!(stopped_sessions.availability.cli_available);
    assert!(!stopped_sessions.availability.server_running);
    assert_eq!(stopped_sessions.sessions, Vec::new());

    // 2. Hanging CLI times out within budget.
    let slow_dir = tempfile::tempdir().expect("slow dir");
    let slow_script = write_fake_bmux(slow_dir.path(), "sleep 5");
    let slow_runtime = BmuxRuntime::fixed(BTreeMap::new(), slow_script, Duration::from_millis(120));
    let avail = slow_runtime.probe_server_availability(None);
    assert!(avail.cli_available);
    assert!(!avail.server_running);
    assert!(
        avail
            .unavailable_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("timed out")),
        "{avail:?}"
    );

    // 3. Oversized session list is bounded and sets truncated=true.
    let many_dir = tempfile::tempdir().expect("many dir");
    let many_sessions: Vec<_> = (0..=(MAX_SESSIONS + 5))
        .map(|i| json!({"id": format!("s-{i}"), "name": format!("n-{i}"), "client_count": 0}))
        .collect();
    let many_json = serde_json::to_string(&many_sessions).expect("many json");
    let many_file = many_dir.path().join("sessions.json");
    std::fs::write(&many_file, many_json).expect("write sessions json");
    let many_script = write_fake_bmux(
        many_dir.path(),
        &format!(
            r#"
if [ "$1" = "server" ]; then
    echo '{{"running":true}}'
else
    cat '{}'
fi
"#,
            many_file.display()
        ),
    );
    let many_runtime = BmuxRuntime::fixed(BTreeMap::new(), many_script, Duration::from_secs(2));
    let bounded = many_runtime.list_sessions(None).expect("bounded sessions");
    assert_eq!(bounded.sessions.len(), MAX_SESSIONS);
    assert!(bounded.truncated);
}

#[test]
fn contract_service_descriptor_matches_bmux_v1() {
    assert_eq!(crate::contract::INTERFACE_ID_STR, "bmux/v1");
    assert_eq!(crate::contract::SERVICE_DESCRIPTOR.interface_id, "bmux/v1");
    let _definition = crate::plugin_definition();
}
