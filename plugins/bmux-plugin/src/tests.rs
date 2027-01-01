use std::collections::BTreeMap;
#[cfg(unix)]
use std::path::PathBuf;
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use bcode_plugin_sdk::prompt_contribution::{PromptContributionRequest, PromptSection};
use bcode_tool::{
    ToolInvocationDescriptor, ToolInvocationRequest, ToolInvocationResult, ToolPreparationRequest,
};
use bmux_plugin_sdk::ServiceCancellation;
use serde_json::json;

use crate::context::{BmuxRuntime, RuntimeError, detect_environment_from, validate_selector};
#[cfg(unix)]
use crate::context::{MAX_CLI_OUTPUT_BYTES, MAX_SESSIONS, path_exists};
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

fn uncancelled() -> ServiceCancellation {
    ServiceCancellation::default()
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
fn blank_selectors_are_rejected_through_helper_prepare_direct_invoke_and_service() {
    let cancel = uncancelled();
    let runtime = BmuxRuntime::fixed(
        BTreeMap::new(),
        "/nonexistent/bmux",
        Duration::from_millis(200),
    );

    for invalid in [
        "",
        "   ",
        "\t",
        "-flag",
        "--session",
        "bad\nname",
        "bad\x07bell",
    ] {
        assert!(
            validate_selector("session", invalid).is_err(),
            "expected rejection for {invalid:?}"
        );
        assert!(
            validate_selector("target", invalid).is_err(),
            "expected rejection for {invalid:?}"
        );
    }
    let too_long = "a".repeat(200);
    assert!(validate_selector("target", &too_long).is_err());
    assert_eq!(
        validate_selector("session", " dev-main ").unwrap(),
        "dev-main"
    );

    // Blank values must never be stripped into default scope through prepare or direct invoke.
    for args in [
        json!({"session": ""}),
        json!({"session": "   "}),
        json!({"target": ""}),
        json!({"target": "   "}),
        json!({"include_live": true, "session": "   "}),
        json!({"include_live": true, "target": ""}),
    ] {
        let prep_req = ToolPreparationRequest {
            invocation: ToolInvocationDescriptor {
                invocation_id: "inv-blank".to_owned(),
                tool_name: BMUX_CONTEXT_TOOL.to_owned(),
                arguments: args.clone(),
            },
            host_context: Vec::new(),
        };
        assert!(
            prepare(&prep_req).is_err(),
            "prepare must reject blank selector {args}"
        );

        let direct_invoke = invoke(
            &runtime,
            &ToolInvocationRequest {
                tool_call_id: "call-blank".to_owned(),
                name: BMUX_CONTEXT_TOOL.to_owned(),
                arguments: args.clone(),
                preparation_descriptor: json!(null),
            },
            &cancel,
        );
        assert!(
            direct_invoke.is_error,
            "direct invoke must reject blank selector {args}: {}",
            direct_invoke.output
        );
    }

    // Service methods must also reject blank selectors.
    assert!(matches!(
        runtime.detect_context(false, Some("   "), &cancel),
        Err(RuntimeError::InvalidRequest(_))
    ));
    assert!(matches!(
        runtime.list_sessions(Some(""), &cancel),
        Err(RuntimeError::InvalidRequest(_))
    ));
    assert!(matches!(
        runtime.list_tabs(Some("  "), None, &cancel),
        Err(RuntimeError::InvalidRequest(_))
    ));
    assert!(matches!(
        runtime.list_tabs(None, Some(""), &cancel),
        Err(RuntimeError::InvalidRequest(_))
    ));
    assert!(matches!(
        runtime.list_pane_agents(Some("  "), &cancel),
        Err(RuntimeError::InvalidRequest(_))
    ));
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

fn assert_platform_unavailable_reason(reason: Option<&str>, context: &str) {
    #[cfg(unix)]
    assert!(
        reason.is_some_and(|text| text.contains("not installed") || text.contains("PATH")),
        "expected missing-CLI reason for {context}, got {reason:?}"
    );
    #[cfg(not(unix))]
    assert!(
        reason.is_some_and(|text| text.contains("only supported on Unix")),
        "expected non-Unix unsupported reason for {context}, got {reason:?}"
    );
}

#[test]
fn missing_bmux_cli_degrades_gracefully_for_service() {
    let cancel = uncancelled();
    let runtime = BmuxRuntime::fixed(
        BTreeMap::new(),
        "/nonexistent/bmux-binary-that-does-not-exist",
        Duration::from_millis(500),
    );

    let ctx = runtime
        .detect_context(true, None, &cancel)
        .expect("detect context without CLI");
    assert!(!ctx.environment.detected);
    let avail = ctx.availability.expect("availability probed");
    assert!(!avail.cli_available);
    assert!(!avail.server_running);
    assert!(ctx.capabilities.context_detection);
    assert_eq!(ctx.capabilities.list_sessions, cfg!(unix));
    assert_eq!(ctx.capabilities.list_tabs, cfg!(unix));
    assert_eq!(ctx.capabilities.list_pane_agents, cfg!(unix));
    assert_eq!(ctx.capabilities.tui_status_reporting, cfg!(feature = "tui"));
    assert_platform_unavailable_reason(avail.unavailable_reason.as_deref(), "detect_context");

    let sessions = runtime.list_sessions(None, &cancel).expect("list sessions");
    assert!(!sessions.availability.cli_available);
    assert!(!sessions.availability.server_running);
    assert_eq!(sessions.sessions, Vec::new());
    #[cfg(unix)]
    assert_eq!(sessions.query_error, None);
    #[cfg(not(unix))]
    assert_platform_unavailable_reason(sessions.query_error.as_deref(), "list_sessions");

    let tabs = runtime.list_tabs(None, None, &cancel).expect("list tabs");
    assert!(!tabs.availability.cli_available);
    assert_eq!(tabs.tabs, Vec::new());
    assert_platform_unavailable_reason(tabs.query_error.as_deref(), "list_tabs");

    let agents = runtime
        .list_pane_agents(None, &cancel)
        .expect("list pane agents");
    assert!(!agents.availability.cli_available);
    assert_eq!(agents.panes, Vec::new());
    assert_platform_unavailable_reason(agents.query_error.as_deref(), "list_pane_agents");
}

#[test]
fn missing_bmux_cli_degrades_gracefully_for_tool() {
    let cancel = uncancelled();
    let runtime = BmuxRuntime::fixed(
        BTreeMap::new(),
        "/nonexistent/bmux-binary-that-does-not-exist",
        Duration::from_millis(500),
    );

    let invocation = ToolInvocationRequest {
        tool_call_id: "call-1".to_owned(),
        name: BMUX_CONTEXT_TOOL.to_owned(),
        arguments: json!({"include_live": true}),
        preparation_descriptor: json!(null),
    };
    let response = invoke(&runtime, &invocation, &cancel);
    assert!(!response.is_error, "{}", response.output);
    let snapshot: BmuxContextSnapshot =
        serde_json::from_str(&response.output).expect("snapshot json");
    assert!(!snapshot.environment.detected);
    assert_eq!(snapshot.capabilities.list_sessions, cfg!(unix));
    assert_eq!(snapshot.capabilities.list_tabs, cfg!(unix));
    assert_eq!(snapshot.capabilities.list_pane_agents, cfg!(unix));
    let snapshot_avail = snapshot
        .availability
        .as_ref()
        .expect("snapshot availability");
    assert!(!snapshot_avail.cli_available);
    assert!(!snapshot_avail.server_running);
    assert_platform_unavailable_reason(
        snapshot_avail.unavailable_reason.as_deref(),
        "snapshot availability",
    );
    assert_eq!(snapshot.partial_failure, !cfg!(unix));
    #[cfg(unix)]
    assert_eq!(snapshot.sessions.error, None);
    #[cfg(not(unix))]
    assert_platform_unavailable_reason(snapshot.sessions.error.as_deref(), "snapshot sessions");
    assert_eq!(snapshot.sessions.items, Vec::new());
    assert_eq!(snapshot.tabs.items, Vec::new());
    assert_eq!(snapshot.pane_agents.items, Vec::new());
    match response.result {
        Some(ToolInvocationResult::Artifact { artifact }) => {
            assert_eq!(artifact.schema, BMUX_CONTEXT_ARTIFACT_SCHEMA);
            assert_eq!(artifact.schema_version, 1);
            assert_eq!(artifact.producer_plugin_id, crate::PLUGIN_ID);
            assert_eq!(artifact.metadata["partial_failure"], json!(!cfg!(unix)));
            #[cfg(not(unix))]
            assert_platform_unavailable_reason(
                artifact.metadata["sessions"]["error"].as_str(),
                "artifact sessions",
            );
        }
        other => panic!("expected artifact result, got {other:?}"),
    }
}

#[test]
fn tool_preparation_keeps_env_detection_read_only_and_gates_live_inspection() {
    let list = list_tools();
    assert!(list.is_runtime_stable());
    assert_eq!(list.tools.len(), 1);
    assert_eq!(list.tools[0].name, BMUX_CONTEXT_TOOL);
    assert!(list.discovery[BMUX_CONTEXT_TOOL].allows(true, false));

    // Default (include_live omitted -> false) prepares as read-only without permission.
    let default_prepared = prepare(&ToolPreparationRequest {
        invocation: ToolInvocationDescriptor {
            invocation_id: "inv-default".to_owned(),
            tool_name: BMUX_CONTEXT_TOOL.to_owned(),
            arguments: json!({}),
        },
        host_context: Vec::new(),
    })
    .expect("default preparation");
    assert_eq!(
        default_prepared.descriptor,
        json!({"include_live": false, "session": null, "target": null})
    );
    let default_fact = default_prepared
        .authorization
        .iter()
        .find(|fact| fact.resource.as_deref() == Some(BMUX_CONTEXT_TOOL))
        .expect("authorization fact");
    assert_eq!(
        default_fact.metadata.get("requires_permission"),
        Some(&json!(false))
    );

    // Explicit include_live: true requires permission and is marked mutating.
    let live_prepared = prepare(&ToolPreparationRequest {
        invocation: ToolInvocationDescriptor {
            invocation_id: "inv-live".to_owned(),
            tool_name: BMUX_CONTEXT_TOOL.to_owned(),
            arguments: json!({"include_live": true, "session": "dev"}),
        },
        host_context: Vec::new(),
    })
    .expect("live preparation");
    assert_eq!(
        live_prepared.descriptor,
        json!({"include_live": true, "session": "dev", "target": null})
    );
    let live_fact = live_prepared
        .authorization
        .iter()
        .find(|fact| fact.resource.as_deref() == Some(BMUX_CONTEXT_TOOL))
        .expect("live authorization fact");
    assert_eq!(
        live_fact.metadata.get("requires_permission"),
        Some(&json!(true))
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
fn live_probe_never_invokes_server_status_and_preserves_stale_runtime_files() {
    let cancel = uncancelled();
    let runtime_dir = tempfile::tempdir().expect("runtime tempdir");
    let pid_file = runtime_dir.path().join("server.pid");
    let meta_file = runtime_dir.path().join("server-runtime.json");
    std::fs::write(&pid_file, "999999\n").expect("write stale pid");
    std::fs::write(&meta_file, "{\"stale\":true}\n").expect("write stale metadata");

    let script_dir = tempfile::tempdir().expect("script tempdir");
    let script = write_fake_bmux(
        script_dir.path(),
        r#"
if [ "$1" = "server" ]; then
    echo "server status must not be called" >&2
    exit 99
fi
echo "bmux server is not running (IPC endpoint unavailable)" >&2
exit 1
"#,
    );
    let vars = env_map(&[(
        "BMUX_RUNTIME_DIR",
        runtime_dir.path().to_str().expect("utf8 path"),
    )]);
    let runtime = BmuxRuntime::fixed(vars.clone(), script, Duration::from_secs(2));
    let ctx = runtime
        .detect_context(true, None, &cancel)
        .expect("detect context");
    let avail = ctx.availability.expect("availability");
    assert!(avail.cli_available);
    assert!(!avail.server_running);
    assert_eq!(
        avail.unavailable_reason.as_deref(),
        Some("BMUX server is not running")
    );
    assert_eq!(std::fs::read_to_string(&pid_file).unwrap(), "999999\n");
    assert_eq!(
        std::fs::read_to_string(&meta_file).unwrap(),
        "{\"stale\":true}\n"
    );

    // If the real `bmux` binary is installed in PATH, also verify it leaves stale files untouched.
    if std::process::Command::new("bmux")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
    {
        let real_runtime = BmuxRuntime::fixed(vars, "bmux", Duration::from_secs(2));
        let real_ctx = real_runtime
            .detect_context(true, None, &cancel)
            .expect("real bmux detect_context");
        let real_avail = real_ctx.availability.expect("real availability");
        assert!(real_avail.cli_available);
        assert!(!real_avail.server_running);
        assert_eq!(
            std::fs::read_to_string(&pid_file).unwrap(),
            "999999\n",
            "stale server.pid must not be deleted by non-mutating probe"
        );
        assert_eq!(
            std::fs::read_to_string(&meta_file).unwrap(),
            "{\"stale\":true}\n",
            "stale server-runtime.json must not be deleted by non-mutating probe"
        );
    }
}

#[cfg(unix)]
#[test]
fn cli_failure_strips_shell_marker_and_never_discloses_stream_secrets() {
    let cancel = uncancelled();
    let secret_marker = "SECRET-MARKER-999111";
    let stdout_secret = "SECRET-STDOUT-TOKEN-AAA";
    let stderr_secret = "SECRET-STDERR-TOKEN-BBB";

    let tmp = tempfile::tempdir().expect("tempdir");
    let marker_seen_file = tmp.path().join("marker-seen.txt");
    let log_file = tmp.path().join("invocations.log");
    let script = write_fake_bmux(
        tmp.path(),
        &format!(
            r#"
echo "$*" >> '{}'
if [ -n "${{BMUX_SHELL_MARKER:-}}" ]; then
    printf '%s' "$BMUX_SHELL_MARKER" > '{}'
fi
echo "stdout leak: {stdout_secret}"
echo "stderr leak: {stderr_secret}" >&2
exit 42
"#,
            log_file.display(),
            marker_seen_file.display()
        ),
    );
    let vars = env_map(&[("BMUX_PANE", "1"), ("BMUX_SHELL_MARKER", secret_marker)]);
    let runtime = BmuxRuntime::fixed(vars, script, Duration::from_secs(2));

    let sessions = runtime.list_sessions(None, &cancel).expect("sessions");
    let tabs = runtime.list_tabs(None, None, &cancel).expect("tabs");
    let agents = runtime.list_pane_agents(None, &cancel).expect("agents");

    // Clear log before tool invocation so we verify failed initial probe skips follow-up commands.
    std::fs::write(&log_file, "").expect("clear log");
    let tool_res = invoke(
        &runtime,
        &ToolInvocationRequest {
            tool_call_id: "call-secret".to_owned(),
            name: BMUX_CONTEXT_TOOL.to_owned(),
            arguments: json!({"include_live": true}),
            preparation_descriptor: json!(null),
        },
        &cancel,
    );

    // Child process must never receive BMUX_SHELL_MARKER.
    assert!(
        !marker_seen_file.exists(),
        "BMUX_SHELL_MARKER leaked into child process environment"
    );

    // Unrecognized exit 42 must NOT report server_running=true and must NOT launch follow-up queries.
    assert!(sessions.availability.cli_available);
    assert!(!sessions.availability.server_running);
    let tool_snap: BmuxContextSnapshot =
        serde_json::from_str(&tool_res.output).expect("tool snapshot");
    assert!(!tool_snap.availability.as_ref().unwrap().server_running);
    assert!(tool_snap.partial_failure);
    assert!(
        tool_snap
            .sessions
            .error
            .as_deref()
            .is_some_and(|r| r.contains("exit status 42")),
        "{tool_snap:?}"
    );
    let tool_log = std::fs::read_to_string(&log_file).expect("read tool log");
    assert!(tool_log.contains("list-sessions"), "log: {tool_log}");
    assert!(
        !tool_log.contains("list-tabs") && !tool_log.contains("agents"),
        "failed initial probe must not launch follow-up commands: {tool_log}"
    );

    let combined = format!(
        "{}\n{}\n{}\n{}\n{}",
        serde_json::to_string(&sessions).unwrap(),
        serde_json::to_string(&tabs).unwrap(),
        serde_json::to_string(&agents).unwrap(),
        tool_res.output,
        serde_json::to_string(&tool_res.result).unwrap(),
    );
    for forbidden in [secret_marker, stdout_secret, stderr_secret] {
        assert!(
            !combined.contains(forbidden),
            "forbidden secret {forbidden} appeared in diagnostics: {combined}"
        );
    }
    assert!(
        sessions
            .availability
            .unavailable_reason
            .as_deref()
            .is_some_and(|r| r.contains("exit status 42")),
        "{:?}",
        sessions.availability
    );
}

#[cfg(unix)]
#[test]
fn cancellation_mid_list_stops_inspection_reaps_descendants_and_skips_later_commands() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let log_file = tmp.path().join("invocations.log");
    let started_file = tmp.path().join("tabs-started");
    let child_pid_file = tmp.path().join("descendant.pid");
    let script = write_fake_bmux(
        tmp.path(),
        &format!(
            r#"
echo "$*" >> '{}'
case "$1" in
    list-sessions)
        echo '[{{"id":"sess-1","name":"dev","client_count":1}}]'
        ;;
    list-tabs)
        sleep 30 &
        desc_pid=$!
        echo "$desc_pid" > '{}'
        touch '{}'
        wait "$desc_pid"
        ;;
    agents)
        echo '{{"panes":[],"revision":1}}'
        ;;
esac
"#,
            log_file.display(),
            child_pid_file.display(),
            started_file.display(),
        ),
    );
    let runtime = BmuxRuntime::fixed(BTreeMap::new(), script, Duration::from_secs(10));
    let cancellation = ServiceCancellation::default();
    let cancel_trigger = cancellation.clone();
    let started_watch = started_file;

    let trigger_thread = std::thread::spawn(move || {
        let wait_deadline = Instant::now() + Duration::from_secs(3);
        while !started_watch.exists() && Instant::now() < wait_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(started_watch.exists(), "list-tabs never started");
        cancel_trigger.cancel();
    });

    let start = Instant::now();
    let response = invoke(
        &runtime,
        &ToolInvocationRequest {
            tool_call_id: "call-cancel".to_owned(),
            name: BMUX_CONTEXT_TOOL.to_owned(),
            arguments: json!({"include_live": true}),
            preparation_descriptor: json!(null),
        },
        &cancellation,
    );
    let elapsed = start.elapsed();
    trigger_thread.join().expect("trigger thread");

    assert!(response.is_error, "expected cancelled error response");
    assert!(
        response.output.contains("cancelled"),
        "unexpected output: {}",
        response.output
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "cancellation took too long: {elapsed:?}"
    );

    let log = std::fs::read_to_string(&log_file).expect("read log");
    assert!(log.contains("list-sessions"), "log: {log}");
    assert!(log.contains("list-tabs"), "log: {log}");
    assert!(
        !log.contains("agents"),
        "agents status must not run after cancellation: {log}"
    );

    // Give the OS a brief moment to complete process-group termination and verify descendant exited.
    let desc_pid: i32 = std::fs::read_to_string(&child_pid_file)
        .expect("descendant pid")
        .trim()
        .parse()
        .expect("parse pid");
    let kill_deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < kill_deadline {
        // SAFETY: signal 0 only checks process existence without delivering a signal.
        let alive = unsafe { libc::kill(desc_pid, 0) } == 0;
        if !alive {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // SAFETY: signal 0 only checks process existence.
    assert_ne!(
        unsafe { libc::kill(desc_pid, 0) },
        0,
        "descendant holding pipes must be terminated on cancellation"
    );
}

#[cfg(unix)]
#[test]
fn live_bmux_cli_inspection_parses_sessions_tabs_and_pane_agents() {
    let cancel = uncancelled();
    let tmp = tempfile::tempdir().expect("tempdir");
    let script = write_fake_bmux(
        tmp.path(),
        r#"
if [ "$1" = "--target" ]; then
    shift 2
fi
case "$1" in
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

    let ctx = runtime
        .detect_context(true, None, &cancel)
        .expect("context");
    assert!(ctx.environment.in_pane);
    assert!(ctx.environment.has_shell_marker);
    let avail = ctx.availability.expect("availability");
    assert!(avail.cli_available);
    assert!(avail.server_running);
    assert_eq!(avail.unavailable_reason, None);

    let sessions = runtime.list_sessions(None, &cancel).expect("sessions");
    assert_eq!(sessions.sessions.len(), 1);
    assert_eq!(sessions.sessions[0].id, "sess-1");
    assert_eq!(sessions.sessions[0].name.as_deref(), Some("dev"));
    assert_eq!(sessions.sessions[0].client_count, 2);
    assert!(!sessions.truncated);
    assert!(!sessions.output_truncated);
    assert_eq!(sessions.query_error, None);

    let filtered_tabs = runtime
        .list_tabs(Some("dev"), None, &cancel)
        .expect("filtered tabs");
    assert_eq!(filtered_tabs.tabs.len(), 1);
    assert_eq!(filtered_tabs.tabs[0].name, "editor");
    assert!(filtered_tabs.tabs[0].active);

    let agents = runtime.list_pane_agents(None, &cancel).expect("agents");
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
        &cancel,
    );
    assert!(!response.is_error, "{}", response.output);
    assert!(!response.output.contains("secret-token-xyz"));
    let snapshot: BmuxContextSnapshot = serde_json::from_str(&response.output).expect("snapshot");
    assert!(!snapshot.partial_failure);
    assert_eq!(snapshot.sessions.items.len(), 1);
    assert_eq!(snapshot.tabs.items.len(), 1);
    assert_eq!(snapshot.pane_agents.items.len(), 1);
}

#[cfg(unix)]
#[test]
fn failed_list_is_distinguished_from_valid_empty_result() {
    let cancel = uncancelled();

    // Case A: valid empty tabs list alongside healthy sessions and pane agents.
    let empty_dir = tempfile::tempdir().expect("empty dir");
    let empty_script = write_fake_bmux(
        empty_dir.path(),
        r#"
case "$1" in
    list-sessions) echo '[{"id":"sess-1","name":"dev","client_count":1}]' ;;
    list-tabs) echo '{"tabs":[]}' ;;
    agents) echo '{"panes":[],"revision":1}' ;;
esac
"#,
    );
    let empty_runtime = BmuxRuntime::fixed(BTreeMap::new(), empty_script, Duration::from_secs(2));
    let empty_res = invoke(
        &empty_runtime,
        &ToolInvocationRequest {
            tool_call_id: "call-empty".to_owned(),
            name: BMUX_CONTEXT_TOOL.to_owned(),
            arguments: json!({"include_live": true}),
            preparation_descriptor: json!(null),
        },
        &cancel,
    );
    assert!(!empty_res.is_error);
    let empty_snap: BmuxContextSnapshot =
        serde_json::from_str(&empty_res.output).expect("empty snap");
    assert!(!empty_snap.partial_failure);
    assert_eq!(empty_snap.sessions.items.len(), 1);
    assert_eq!(empty_snap.tabs.items, Vec::new());
    assert_eq!(empty_snap.tabs.error, None);
    assert!(!empty_snap.tabs.output_truncated);
    assert_eq!(empty_snap.pane_agents.items, Vec::new());
    assert_eq!(empty_snap.pane_agents.error, None);
    match empty_res.result {
        Some(ToolInvocationResult::Artifact { artifact }) => {
            assert_eq!(
                artifact.metadata.get("partial_failure"),
                Some(&json!(false))
            );
            assert_eq!(artifact.metadata["tabs"]["error"], json!(null));
            assert_eq!(artifact.metadata["pane_agents"]["error"], json!(null));
        }
        other => panic!("expected artifact, got {other:?}"),
    }

    // Case B: list-tabs fails (missing session) while sessions and pane agents succeed.
    let partial_dir = tempfile::tempdir().expect("partial dir");
    let partial_script = write_fake_bmux(
        partial_dir.path(),
        r#"
case "$1" in
    list-sessions) echo '[{"id":"sess-1","name":"dev","client_count":1}]' ;;
    list-tabs)
        echo "unknown session: ghost" >&2
        exit 1
        ;;
    agents) echo '{"panes":[{"session_id":"sess-1","pane_id":"pane-1","agent":"bcode","state":"idle","source":"report"}],"revision":2}' ;;
esac
"#,
    );
    let partial_runtime =
        BmuxRuntime::fixed(BTreeMap::new(), partial_script, Duration::from_secs(2));
    let partial_res = invoke(
        &partial_runtime,
        &ToolInvocationRequest {
            tool_call_id: "call-partial".to_owned(),
            name: BMUX_CONTEXT_TOOL.to_owned(),
            arguments: json!({"include_live": true, "session": "ghost"}),
            preparation_descriptor: json!(null),
        },
        &cancel,
    );
    assert!(!partial_res.is_error);
    let partial_snap: BmuxContextSnapshot =
        serde_json::from_str(&partial_res.output).expect("partial snap");
    assert!(partial_snap.partial_failure);
    assert_eq!(partial_snap.sessions.items.len(), 1);
    assert_eq!(partial_snap.sessions.error, None);
    assert_eq!(partial_snap.tabs.items, Vec::new());
    assert!(
        partial_snap
            .tabs
            .error
            .as_deref()
            .is_some_and(|err| err.contains("not found")),
        "{partial_snap:?}"
    );
    assert_eq!(partial_snap.pane_agents.items.len(), 1);
    assert_eq!(partial_snap.pane_agents.error, None);
    // Artifact metadata preserves the exact same failure details.
    match partial_res.result {
        Some(ToolInvocationResult::Artifact { artifact }) => {
            assert_eq!(artifact.metadata.get("partial_failure"), Some(&json!(true)));
            assert!(
                artifact.metadata["tabs"]["error"]
                    .as_str()
                    .is_some_and(|err| err.contains("not found"))
            );
        }
        other => panic!("expected artifact, got {other:?}"),
    }
}

#[cfg(unix)]
#[test]
fn missing_cli_after_initial_probe_reports_errors_and_partial_failure() {
    let cancel = uncancelled();
    let vanishing_dir = tempfile::tempdir().expect("vanishing dir");
    let vanished_path = vanishing_dir.path().join("fake-bmux.gone");
    let vanishing_script = write_fake_bmux(
        vanishing_dir.path(),
        &format!(
            r#"
case "$1" in
    list-sessions)
        mv "$0" '{}'
        echo '[{{"id":"sess-1","name":"dev","client_count":1}}]'
        ;;
    *)
        echo "unexpected follow-up execution after self-rename" >&2
        exit 99
        ;;
esac
"#,
            vanished_path.display()
        ),
    );
    let vanishing_runtime =
        BmuxRuntime::fixed(BTreeMap::new(), &vanishing_script, Duration::from_secs(2));
    let vanishing_res = invoke(
        &vanishing_runtime,
        &ToolInvocationRequest {
            tool_call_id: "call-vanished".to_owned(),
            name: BMUX_CONTEXT_TOOL.to_owned(),
            arguments: json!({"include_live": true}),
            preparation_descriptor: json!(null),
        },
        &cancel,
    );
    assert!(!vanishing_res.is_error, "{}", vanishing_res.output);
    assert!(!path_exists(&vanishing_script));
    assert!(path_exists(&vanished_path));

    let vanishing_snap: BmuxContextSnapshot =
        serde_json::from_str(&vanishing_res.output).expect("vanishing snap");
    assert!(vanishing_snap.partial_failure);
    assert_eq!(vanishing_snap.sessions.items.len(), 1);
    assert_eq!(vanishing_snap.sessions.error, None);
    assert_eq!(vanishing_snap.tabs.items, Vec::new());
    assert_platform_unavailable_reason(vanishing_snap.tabs.error.as_deref(), "vanished tabs");
    assert_eq!(vanishing_snap.pane_agents.items, Vec::new());
    assert_platform_unavailable_reason(
        vanishing_snap.pane_agents.error.as_deref(),
        "vanished pane_agents",
    );
    // Diagnostics must stay strictly allowlisted (never echo filesystem paths).
    let temp_dir_str = vanishing_dir.path().to_string_lossy();
    assert!(!vanishing_res.output.contains(temp_dir_str.as_ref()));

    match vanishing_res.result {
        Some(ToolInvocationResult::Artifact { artifact }) => {
            assert_eq!(artifact.metadata["partial_failure"], json!(true));
            assert_eq!(artifact.metadata["sessions"]["error"], json!(null));
            assert_platform_unavailable_reason(
                artifact.metadata["tabs"]["error"].as_str(),
                "artifact vanished tabs",
            );
            assert_platform_unavailable_reason(
                artifact.metadata["pane_agents"]["error"].as_str(),
                "artifact vanished pane_agents",
            );
        }
        other => panic!("expected artifact, got {other:?}"),
    }

    // Subsequent initial probe on the now-missing CLI still degrades gracefully without error.
    let graceful_again = vanishing_runtime
        .list_sessions(None, &cancel)
        .expect("graceful missing sessions");
    assert!(!graceful_again.availability.cli_available);
    assert_eq!(graceful_again.query_error, None);
}

#[cfg(unix)]
#[test]
fn output_byte_limit_is_reported_in_output_and_artifact() {
    let cancel = uncancelled();
    let big_dir = tempfile::tempdir().expect("big dir");
    let big_file = big_dir.path().join("huge.json");
    let oversized = "x".repeat(MAX_CLI_OUTPUT_BYTES + 4096);
    std::fs::write(&big_file, oversized).expect("write oversized payload");
    let big_script = write_fake_bmux(
        big_dir.path(),
        &format!(
            r#"
case "$1" in
    list-sessions) echo '[{{"id":"sess-1","name":"dev","client_count":1}}]' ;;
    list-tabs) cat '{}' ;;
    agents) echo '{{"panes":[],"revision":1}}' ;;
esac
"#,
            big_file.display()
        ),
    );
    let big_runtime = BmuxRuntime::fixed(BTreeMap::new(), big_script, Duration::from_secs(2));
    let big_res = invoke(
        &big_runtime,
        &ToolInvocationRequest {
            tool_call_id: "call-big".to_owned(),
            name: BMUX_CONTEXT_TOOL.to_owned(),
            arguments: json!({"include_live": true}),
            preparation_descriptor: json!(null),
        },
        &cancel,
    );
    assert!(!big_res.is_error);
    let big_snap: BmuxContextSnapshot = serde_json::from_str(&big_res.output).expect("big snap");
    assert!(big_snap.partial_failure);
    assert!(big_snap.tabs.truncated);
    assert!(big_snap.tabs.output_truncated);
    assert!(
        big_snap
            .tabs
            .error
            .as_deref()
            .is_some_and(|err| err.contains("byte limit")),
        "{big_snap:?}"
    );
    match big_res.result {
        Some(ToolInvocationResult::Artifact { artifact }) => {
            assert_eq!(artifact.metadata["tabs"]["output_truncated"], json!(true));
            assert_eq!(artifact.metadata.get("partial_failure"), Some(&json!(true)));
        }
        other => panic!("expected artifact, got {other:?}"),
    }
}

#[cfg(unix)]
#[test]
fn stopped_server_and_timeout_and_truncation_are_handled_safely() {
    let cancel = uncancelled();
    let tmp = tempfile::tempdir().expect("tempdir");

    // 1. Stopped BMUX server.
    let stopped_script = write_fake_bmux(
        tmp.path(),
        r#"
echo "bmux server is not running (IPC endpoint unavailable)" >&2
exit 1
"#,
    );
    let stopped_runtime =
        BmuxRuntime::fixed(BTreeMap::new(), stopped_script, Duration::from_secs(2));
    let stopped_sessions = stopped_runtime
        .list_sessions(None, &cancel)
        .expect("stopped");
    assert!(stopped_sessions.availability.cli_available);
    assert!(!stopped_sessions.availability.server_running);
    assert_eq!(stopped_sessions.sessions, Vec::new());

    // 2. Hanging CLI times out within budget.
    let slow_dir = tempfile::tempdir().expect("slow dir");
    let slow_script = write_fake_bmux(slow_dir.path(), "sleep 5");
    let slow_runtime = BmuxRuntime::fixed(BTreeMap::new(), slow_script, Duration::from_millis(120));
    let avail = slow_runtime
        .probe_server_availability(None, &cancel)
        .expect("probe");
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
    let many_script = write_fake_bmux(many_dir.path(), &format!("cat '{}'", many_file.display()));
    let many_runtime = BmuxRuntime::fixed(BTreeMap::new(), many_script, Duration::from_secs(2));
    let bounded = many_runtime
        .list_sessions(None, &cancel)
        .expect("bounded sessions");
    assert_eq!(bounded.sessions.len(), MAX_SESSIONS);
    assert!(bounded.truncated);
    assert!(!bounded.output_truncated);
    assert_eq!(bounded.query_error, None);
}

#[cfg(unix)]
#[test]
fn sustained_output_stream_honors_cancellation_and_timeout() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let started_file = tmp.path().join("flood-started");
    let script = write_fake_bmux(
        tmp.path(),
        &format!(
            r#"
touch '{}'
exec yes "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
"#,
            started_file.display()
        ),
    );

    // 1. Timeout during continuous sustained pipe output terminates promptly.
    let timeout_runtime = BmuxRuntime::fixed(BTreeMap::new(), &script, Duration::from_millis(150));
    let start = Instant::now();
    let timed_out = timeout_runtime
        .list_sessions(None, &uncancelled())
        .expect("timed out result");
    let timeout_elapsed = start.elapsed();
    assert!(
        timeout_elapsed < Duration::from_secs(2),
        "sustained output starved timeout: {timeout_elapsed:?}"
    );
    assert!(!timed_out.availability.server_running);
    assert!(
        timed_out
            .availability
            .unavailable_reason
            .as_deref()
            .is_some_and(|r| r.contains("timed out")),
        "{:?}",
        timed_out.availability
    );

    // 2. Cancellation during continuous sustained pipe output terminates promptly.
    let _ = std::fs::remove_file(&started_file);
    let cancel_runtime = BmuxRuntime::fixed(BTreeMap::new(), script, Duration::from_secs(10));
    let cancellation = ServiceCancellation::default();
    let trigger = cancellation.clone();
    let watch = started_file;
    let trigger_thread = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !watch.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(watch.exists(), "sustained writer never started");
        std::thread::sleep(Duration::from_millis(30));
        trigger.cancel();
    });

    let cancel_start = Instant::now();
    let cancelled = cancel_runtime.list_sessions(None, &cancellation);
    let cancel_elapsed = cancel_start.elapsed();
    trigger_thread.join().expect("trigger thread");
    assert_eq!(cancelled, Err(RuntimeError::Cancelled));
    assert!(
        cancel_elapsed < Duration::from_secs(2),
        "sustained output starved cancellation: {cancel_elapsed:?}"
    );
}

#[cfg(unix)]
#[test]
fn malformed_tab_and_agent_listings_are_rejected_through_service_tool_and_artifact() {
    let cancel = uncancelled();

    // Malformed single tab entry (missing id) and mixed pane agents list (one missing pane_id).
    let tmp = tempfile::tempdir().expect("tempdir");
    let script = write_fake_bmux(
        tmp.path(),
        r#"
case "$1" in
    list-sessions) echo '[{"id":"sess-1","name":"dev","client_count":1}]' ;;
    list-tabs) echo '{"tabs":[{"name":"editor"}]}' ;;
    agents) echo '{"panes":[{"session_id":"sess-1","pane_id":"pane-1","agent":"bcode","state":"idle","source":"report"},{"agent":"bcode","state":"working"}],"revision":1}' ;;
esac
"#,
    );
    let runtime = BmuxRuntime::fixed(BTreeMap::new(), script, Duration::from_secs(2));

    let tabs_service = runtime
        .list_tabs(None, None, &cancel)
        .expect("tabs service");
    assert_eq!(tabs_service.tabs, Vec::new());
    assert!(
        tabs_service
            .query_error
            .as_deref()
            .is_some_and(|e| e.contains("malformed")),
        "{tabs_service:?}"
    );

    let agents_service = runtime
        .list_pane_agents(None, &cancel)
        .expect("agents service");
    assert_eq!(agents_service.panes, Vec::new());
    assert!(
        agents_service
            .query_error
            .as_deref()
            .is_some_and(|e| e.contains("malformed")),
        "{agents_service:?}"
    );

    let tool_res = invoke(
        &runtime,
        &ToolInvocationRequest {
            tool_call_id: "call-malformed".to_owned(),
            name: BMUX_CONTEXT_TOOL.to_owned(),
            arguments: json!({"include_live": true}),
            preparation_descriptor: json!(null),
        },
        &cancel,
    );
    assert!(!tool_res.is_error);
    let snap: BmuxContextSnapshot = serde_json::from_str(&tool_res.output).expect("snap");
    assert!(snap.partial_failure);
    assert_eq!(snap.sessions.items.len(), 1);
    assert_eq!(snap.tabs.items, Vec::new());
    assert!(
        snap.tabs
            .error
            .as_deref()
            .is_some_and(|e| e.contains("malformed"))
    );
    assert_eq!(snap.pane_agents.items, Vec::new());
    assert!(
        snap.pane_agents
            .error
            .as_deref()
            .is_some_and(|e| e.contains("malformed"))
    );
    match tool_res.result {
        Some(ToolInvocationResult::Artifact { artifact }) => {
            assert_eq!(artifact.metadata["partial_failure"], json!(true));
            assert!(
                artifact.metadata["tabs"]["error"]
                    .as_str()
                    .is_some_and(|e| e.contains("malformed"))
            );
            assert!(
                artifact.metadata["pane_agents"]["error"]
                    .as_str()
                    .is_some_and(|e| e.contains("malformed"))
            );
        }
        other => panic!("expected artifact, got {other:?}"),
    }
}

#[cfg(unix)]
#[test]
fn mixed_session_listing_fails_initial_probe_and_skips_follow_ups() {
    let cancel = uncancelled();
    let mixed_dir = tempfile::tempdir().expect("mixed dir");
    let mixed_log = mixed_dir.path().join("log.txt");
    let mixed_script = write_fake_bmux(
        mixed_dir.path(),
        &format!(
            r#"
echo "$*" >> '{}'
echo '[{{"id":"sess-1","name":"dev","client_count":1}},{{"id":"   "}}]'
"#,
            mixed_log.display()
        ),
    );
    let mixed_runtime = BmuxRuntime::fixed(BTreeMap::new(), mixed_script, Duration::from_secs(2));
    let mixed_tool = invoke(
        &mixed_runtime,
        &ToolInvocationRequest {
            tool_call_id: "call-mixed".to_owned(),
            name: BMUX_CONTEXT_TOOL.to_owned(),
            arguments: json!({"include_live": true}),
            preparation_descriptor: json!(null),
        },
        &cancel,
    );
    let mixed_snap: BmuxContextSnapshot =
        serde_json::from_str(&mixed_tool.output).expect("mixed snap");
    assert!(!mixed_snap.availability.as_ref().unwrap().server_running);
    assert!(mixed_snap.partial_failure);
    assert!(
        mixed_snap
            .sessions
            .error
            .as_deref()
            .is_some_and(|e| e.contains("malformed"))
    );
    let log = std::fs::read_to_string(&mixed_log).expect("read log");
    assert!(
        !log.contains("list-tabs") && !log.contains("agents"),
        "{log}"
    );
}

#[test]
fn contract_service_descriptor_matches_bmux_v1() {
    assert_eq!(crate::contract::INTERFACE_ID_STR, "bmux/v1");
    assert_eq!(crate::contract::SERVICE_DESCRIPTOR.interface_id, "bmux/v1");
    let _definition = crate::plugin_definition();
}
