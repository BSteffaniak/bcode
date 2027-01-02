#![cfg(feature = "app")]
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

use std::io::Read as _;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

#[path = "support/daemon_progress.rs"]
mod daemon_progress;
#[path = "cli_process/repository_plugins.rs"]
mod repository_plugins;

use daemon_progress::{
    ForegroundDaemon, ProgressWatch, STALL_WINDOW, file_len_reading, long_running_cpu_readings,
    process_cpu_reading,
};

fn capture_output(mut pipe: impl std::io::Read) -> std::io::Result<(Vec<u8>, bool)> {
    let mut retained = Vec::new();
    let mut truncated = false;
    let mut buffer = [0; 4096];
    loop {
        let count = pipe.read(&mut buffer)?;
        if count == 0 {
            return Ok((retained, truncated));
        }
        let keep = count.min(65_536_usize.saturating_sub(retained.len()));
        truncated |= keep != count;
        retained.extend_from_slice(&buffer[..keep]);
    }
}

#[test]
fn run_rejects_preexisting_state_before_metrics_or_daemon_initialization() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("existing-state");
    std::fs::create_dir(&state).unwrap();
    std::fs::write(state.join("sentinel"), "unchanged").unwrap();
    std::fs::write(
        root.path().join("trusted.toml"),
        "[metrics]\nstartup_reports = true\n",
    )
    .unwrap();
    let output = run_cli_at_root(
        root.path(),
        &[
            "--config-only",
            "trusted.toml",
            "--profile",
            "selected",
            "--state-root",
            state.to_str().unwrap(),
            "--json-errors",
            "run",
            "--cwd",
            ".",
            "--file",
            "missing-prompt.txt",
        ],
        Stdio::piped(),
        Stdio::null(),
    );
    assert!(!output.status.success());
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["observation"], "unverified");
    assert!(result["session_id"].is_null());
    assert!(result["receipt"].is_null());
    let entries: Vec<_> = std::fs::read_dir(&state)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries, vec![std::ffi::OsString::from("sentinel")]);
    assert_eq!(
        std::fs::read_to_string(state.join("sentinel")).unwrap(),
        "unchanged"
    );
}

#[test]
fn run_missing_explicit_selection_emits_unknown_without_admission() {
    let output = run_cli(&["run", "--cwd", ".", "--file", "missing-prompt.txt"]);
    assert!(!output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["observation"], "unverified");
    assert!(value["session_id"].is_null());
    assert!(value["receipt"].is_null());
    assert!(value["outcome"].is_null());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--state-root"));
}

#[test]
fn run_missing_prompt_fails_before_authentication_or_daemon_start() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("trusted.toml"), "").unwrap();
    let state = root.path().join("isolated-state");
    let output = run_cli_at_root(
        root.path(),
        &[
            "--config-only",
            "trusted.toml",
            "--profile",
            "selected",
            "--state-root",
            state.to_str().unwrap(),
            "run",
            "--cwd",
            ".",
            "--file",
            "missing-prompt.txt",
        ],
        Stdio::piped(),
        Stdio::null(),
    );
    assert!(!output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["observation"], "unverified");
    assert!(value["receipt"].is_null());
    assert_eq!(value["cancellation_requested"], false);
}

#[test]
fn run_json_errors_do_not_echo_prompt_path_or_payload() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("trusted.toml"), "").unwrap();
    let state = root.path().join("isolated-state");
    let output = run_cli_at_root(
        root.path(),
        &[
            "--config-only",
            "trusted.toml",
            "--profile",
            "selected",
            "--state-root",
            state.to_str().unwrap(),
            "--no-credential-discovery",
            "--json-errors",
            "run",
            "--cwd",
            ".",
            "--file",
            "SECRET_FIXTURE_MARKER-missing.txt",
            "--timeout-secs",
            "1",
        ],
        Stdio::piped(),
        Stdio::null(),
    );
    assert!(!output.status.success());
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["observation"], "unverified");
    assert!(result["receipt"].is_null());
    let diagnostic: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(diagnostic["schema_version"], 1);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("SECRET_FIXTURE_MARKER"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("SECRET_FIXTURE_MARKER"));
}

#[cfg(unix)]
#[test]
fn slow_daemon_start_reserves_stderr_for_one_json_error() {
    check_slow_daemon_start("worktree", false);
}

#[cfg(unix)]
#[test]
fn implicit_daemon_start_reserves_stderr_for_one_json_error() {
    check_slow_daemon_start("session", true);
}

#[cfg(unix)]
fn check_slow_daemon_start(command_name: &str, implicit: bool) {
    use std::os::unix::{fs::PermissionsExt as _, net::UnixListener};

    for json_errors in [false, true] {
        // Keep the socket path short and its ancestors private even with a permissive umask.
        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let root = directory.path().canonicalize().unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let state = root.join("bcode-state");
        std::fs::create_dir(&state).unwrap();
        // Let the real client connect but never answer its handshake. The connection
        // deadline and readiness probe take it past the notice. Block the startup
        // lock so acquisition then fails without launching a daemon.
        let socket = root.join("silent.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        std::fs::write(bcode_daemon_lifecycle::registry_dir(&state), b"blocked").unwrap();
        let mut command = isolated_cli(&root);
        command.env("BCODE_SOCKET", socket);
        if json_errors {
            command.arg("--json-errors");
        }
        let run = || {
            run_cli_command(
                command,
                &[command_name, "list", "--json"],
                Stdio::piped(),
                Stdio::null(),
            )
        };
        let start = Instant::now();
        let output = if implicit {
            // Reject only connect()'s first attempt so it enters auto-start. Leave
            // subsequent handshakes unanswered just as for an explicit ensure.
            listener.set_nonblocking(true).unwrap();
            std::thread::scope(|scope| {
                let cli = scope.spawn(run);
                while !cli.is_finished() {
                    match listener.accept() {
                        Ok(_) => break,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(error) => panic!("accept initial connection: {error}"),
                    }
                }
                cli.join().unwrap()
            })
        } else {
            run()
        };
        assert!(start.elapsed() >= Duration::from_secs(5));
        assert_eq!(output.status.code(), Some(1));
        assert!(
            output.stdout.is_empty(),
            "unexpected list on startup failure"
        );
        if json_errors {
            let diagnostic: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
            assert_eq!(diagnostic["schema_version"], 1);
            assert_eq!(diagnostic["code"], "daemon_start_failed");
            assert_eq!(diagnostic["phase"], "startup");
            assert!(
                diagnostic["message"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty())
            );
        } else {
            let stderr = std::str::from_utf8(&output.stderr).unwrap();
            assert_eq!(stderr.matches("daemon is still starting").count(), 1);
        }
    }
}

#[test]
fn run_stdin_budget_exits_without_waiting_for_eof() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("trusted.toml"), "").unwrap();
    let state = root.path().join("isolated-state");
    // The harness retains the stdin pipe without writing or closing it until exit.
    // Its 30-second watchdog allows bootstrap (outside the execution budget) while
    // still proving that the one-second input budget does not wait forever for EOF.
    let output = run_cli_at_root(
        root.path(),
        &[
            "--config-only",
            "trusted.toml",
            "--profile",
            "selected",
            "--state-root",
            state.to_str().unwrap(),
            "run",
            "--cwd",
            ".",
            "--stdin",
            "--timeout-secs",
            "1",
        ],
        Stdio::piped(),
        Stdio::piped(),
    );
    assert!(!output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["observation"], "unverified");
    assert!(value["receipt"].is_null());
    assert!(String::from_utf8_lossy(&output.stderr).contains("budget expired"));
}

#[test]
fn send_wait_input_failure_emits_unverified_process_result() {
    let session = "00000000-0000-0000-0000-000000000001";
    let output = run_cli(&["send", session, "--file", "missing-prompt.txt", "--wait"]);
    assert!(!output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout)
        .expect("one complete JSON result despite input failure");
    assert_eq!(
        value,
        serde_json::json!({
            "schema_version": 1,
            "session_id": session,
            "receipt": null,
            "outcome": null,
            "observation": "unverified",
            "cancellation_requested": false,
        })
    );
}

#[test]
fn send_wait_without_a_daemon_emits_unverified_process_result() {
    let session = "00000000-0000-0000-0000-000000000001";
    // The blocked state directory lets no daemon start.
    let output = run_cli_with_state(&["send", session, "hello", "--wait"], true);
    assert!(!output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout)
        .expect("one complete JSON result despite the missing daemon");
    assert_eq!(value["session_id"], session);
    assert_eq!(value["observation"], "unverified");
    assert!(value["receipt"].is_null());
}

#[cfg(unix)]
#[test]
fn send_wait_rejects_fifo_without_waiting_for_a_writer() {
    let session = "00000000-0000-0000-0000-000000000001";
    let output = run_cli_with_fixture(
        &["send", session, "--file", "prompt.fifo", "--wait"],
        true,
        Stdio::piped(),
        |root| {
            let status = Command::new("mkfifo")
                .arg(root.join("prompt.fifo"))
                .status()
                .expect("create FIFO fixture");
            assert!(status.success());
        },
    );
    assert!(!output.status.success());
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("FIFO rejection emits one complete result");
    assert_eq!(value["observation"], "unverified");
    assert!(value["receipt"].is_null());
    assert_eq!(value["cancellation_requested"], false);
    assert!(String::from_utf8_lossy(&output.stderr).contains("regular file"));
}

fn write_broken_configuration(root: &std::path::Path) {
    std::fs::write(root.join("bcode.toml"), "invalid TOML !!!").expect("broken repository config");
    std::fs::create_dir_all(root.join("config/bcode")).expect("user configuration directory");
    std::fs::write(root.join("config/bcode/bcode.toml"), "invalid TOML !!!")
        .expect("broken user config");
}

#[test]
fn version_answers_without_reading_broken_configuration() {
    let cases: &[&[&str]] = &[
        &["--version"],
        &["-V"],
        &["--profile", "missing", "--version"],
        &["--context", "missing", "--version"],
        &["--state-root", "/unused/state", "--version"],
        &["--config-only", "missing.toml", "--version"],
        &["--request-timeout-secs", "5", "--version"],
    ];
    for arguments in cases {
        let output =
            run_cli_with_fixture(arguments, true, Stdio::piped(), write_broken_configuration);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{arguments:?} failed: {stderr}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("bcode "), "{arguments:?}: {stdout}");
        assert!(
            stderr.is_empty(),
            "{arguments:?} unexpected stderr: {stderr}"
        );
    }
}

#[test]
fn help_answers_with_default_settings_when_configuration_cannot_be_read() {
    let cases: &[&[&str]] = &[
        &["--help"],
        &["-h"],
        &["help"],
        &["--profile", "missing", "--help"],
        &["--context", "missing", "--help"],
        &["--state-root", "/unused/state", "--help"],
        &["--config-only", "missing.toml", "--help"],
        &["--request-timeout-secs", "5", "--help"],
    ];
    for arguments in cases {
        let output =
            run_cli_with_fixture(arguments, false, Stdio::piped(), write_broken_configuration);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{arguments:?} failed: {stderr}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("Usage: bcode"), "{arguments:?}: {stdout}");
        assert!(
            stderr.contains("default settings"),
            "{arguments:?} missing fallback note on stderr: {stderr}"
        );
        assert!(!stdout.contains("invalid TOML"));
        assert!(!stderr.contains("invalid TOML"));
    }
}

#[test]
fn non_help_commands_still_report_broken_configuration() {
    let cases: &[&[&str]] = &[
        &["server", "run"],
        &["worktree", "list"],
        &["worktree"],
        &["unknown-command"],
        // No request for help: the word belongs to what follows.
        &["worktree", "list", "--", "--help"],
    ];
    for arguments in cases {
        let output =
            run_cli_with_fixture(arguments, false, Stdio::piped(), write_broken_configuration);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "{arguments:?} unexpectedly succeeded: stdout={stdout} stderr={stderr}"
        );
        assert!(
            stdout.is_empty(),
            "{arguments:?} unexpected stdout: {stdout}"
        );
        assert!(stderr.contains("config error"), "{arguments:?}: {stderr}");
        assert!(
            !stderr.contains("default settings"),
            "{arguments:?}: {stderr}"
        );
    }
}

#[cfg(unix)]
#[test]
fn session_permission_mode_reads_and_sets_a_sessions_runtime_mode() {
    let root = tempfile::tempdir().expect("isolated daemon directory");
    std::fs::write(
        root.path().join("bcode.toml"),
        "[plugins]\ndefault = \"none\"\n",
    )
    .unwrap();
    let log_path = root.path().join("daemon.log");
    let mut daemon = ForegroundDaemon::new(
        isolated_cli(root.path())
            .args(["server", "run"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log_path).unwrap())
            .spawn()
            .expect("start isolated daemon"),
    );
    daemon.wait_until_ready(&log_path, || {
        run_cli_at_root(
            root.path(),
            &["server", "status"],
            Stdio::piped(),
            Stdio::null(),
        )
    });
    let run =
        |arguments: &[&str]| run_cli_at_root(root.path(), arguments, Stdio::piped(), Stdio::null());
    let created = run(&["session", "create", "--json"]);
    assert!(
        created.status.success(),
        "create failed: {}",
        String::from_utf8_lossy(&created.stderr)
    );
    let created: serde_json::Value = serde_json::from_slice(&created.stdout).unwrap();
    let session = created["id"].as_str().unwrap().to_owned();

    let read = run(&["session", "permission-mode", &session]);
    assert!(
        read.status.success(),
        "read failed: {}",
        String::from_utf8_lossy(&read.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&read.stdout), "enforce\n");

    // Runtime permission-mode reads and writes are session operations, not model work: an
    // unverified provider-auth selection must not block them.
    std::fs::write(
        root.path().join("bcode.toml"),
        "[plugins]\ndefault = \"none\"\n[model]\nauth_pool = \"missing-auth-pool\"\n",
    )
    .unwrap();
    let read = run(&["session", "permission-mode", &session]);
    assert!(
        read.status.success(),
        "read with unverified provider auth failed: {}",
        String::from_utf8_lossy(&read.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&read.stdout), "enforce\n");

    let set = run(&["session", "permission-mode", &session, "bypass", "--json"]);
    assert!(
        set.status.success(),
        "set failed: {}",
        String::from_utf8_lossy(&set.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&set.stdout).unwrap();
    assert_eq!(value["session_id"], session);
    assert_eq!(value["permission_mode"], "bypass");

    let read = run(&["session", "permission-mode", &session, "--json"]);
    assert!(read.status.success());
    let value: serde_json::Value = serde_json::from_slice(&read.stdout).unwrap();
    assert_eq!(value["permission_mode"], "bypass");

    let set = run(&["session", "permission-mode", &session, "enforce"]);
    assert!(
        set.status.success(),
        "clear failed: {}",
        String::from_utf8_lossy(&set.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&set.stdout), "enforce\n");
    let read = run(&["session", "permission-mode", &session]);
    assert_eq!(String::from_utf8_lossy(&read.stdout), "enforce\n");

    let invalid = run(&["session", "permission-mode", &session, "always_ask"]);
    assert!(!invalid.status.success());
}

#[test]
fn native_send_execution_mode_is_per_turn_and_does_not_widen_the_session() {
    let root = tempfile::tempdir().expect("isolated native CLI directory");
    let daemon = start_graph_test_daemon_with_setup(&root, |plugins| {
        link_fixture_plugin(plugins, "FAKE_PROVIDER", "bcode.fake-provider");
        std::fs::write(
            root.path().join("bcode.toml"),
            "[plugins]\ndefault = \"none\"\nenabled = [\"bcode.default-agents\", \"bcode.fake-provider\"]\n[model]\nprovider_plugin_id = \"bcode.fake-provider\"\nmodel_id = \"fake-echo\"\n[model.prompt_cache]\nmode = \"off\"\n",
        )
        .unwrap();
    });
    let created = graph_cli_json(root.path(), &["session", "create", "per-turn", "--json"]);
    let session = created["id"].as_str().unwrap().to_owned();
    let first = graph_cli_json(
        root.path(),
        &[
            "send",
            &session,
            "bypass once",
            "--yolo",
            "--wait",
            "--json",
        ],
    );
    assert_eq!(first["outcome"], "completed", "{first}");
    let read = graph_cli_json(
        root.path(),
        &["session", "permission-mode", &session, "--json"],
    );
    assert_eq!(read["permission_mode"], "enforce");
    let second = graph_cli_json(
        root.path(),
        &["send", &session, "enforce next", "--wait", "--json"],
    );
    assert_eq!(second["outcome"], "completed", "{second}");
    let history: bcode_session_models::SessionHistoryPage = serde_json::from_value(graph_cli_json(
        root.path(),
        &["session", "history", &session, "--limit", "100", "--json"],
    ))
    .expect("canonical history");
    let modes: Vec<_> = history
        .events
        .iter()
        .filter_map(|event| match &event.kind {
            bcode_session_models::SessionEventKind::UserMessage { admission, .. } => {
                Some(admission.execution.permission_mode)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        modes,
        vec![
            bcode_session_models::TurnPermissionMode::Bypass,
            bcode_session_models::TurnPermissionMode::Enforce,
        ]
    );
    drop(daemon);
}

#[cfg(any(
    feature = "static-bundled-plugins",
    feature = "static-bundled-machines-plugin"
))]
#[test]
fn plugin_command_help_works_with_healthy_and_broken_configuration() {
    // Healthy configuration: top-level and plugin subcommand help include `machine` without a note.
    for (arguments, expected) in [
        (&["--help"][..], "machine"),
        (&["machine", "--help"][..], "Usage: bcode machine"),
        (&["help", "machine"][..], "Usage: bcode machine"),
    ] {
        let output = run_cli(arguments);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{arguments:?} failed: {stderr}");
        assert!(stdout.contains(expected), "{arguments:?}: {stdout}");
        assert!(
            stderr.is_empty(),
            "{arguments:?} unexpected stderr: {stderr}"
        );
    }

    // Execution-mode flags apply only to local turn-entry commands, so machine provisioning,
    // task submission, and built-in non-turn commands must not advertise them.
    for arguments in [
        &["machine", "--help"][..],
        &["machine", "create", "--help"],
        &["machine", "task", "--help"],
        &["session", "--help"],
        &["session", "start", "--help"],
        &["session", "permission-mode", "--help"],
        &["server", "--help"],
    ] {
        let output = run_cli(arguments);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{arguments:?} failed: {stderr}");
        assert!(stderr.is_empty(), "{arguments:?}: {stderr}");
        for flag in [
            "--dangerously-bypass-all-permissions",
            "--yolo",
            "--disable-all-tools",
            "--no-tools",
        ] {
            assert!(
                !stdout.contains(flag),
                "{arguments:?} must not advertise {flag}: {stdout}"
            );
        }
    }
    // The root and local turn command help still advertise the options with local-only scope.
    for arguments in [&["--help"][..], &["send", "--help"]] {
        let help = run_cli(arguments);
        assert!(help.status.success(), "{arguments:?}");
        let help = String::from_utf8_lossy(&help.stdout);
        assert!(
            help.contains("--dangerously-bypass-all-permissions")
                && help.contains("--disable-all-tools"),
            "{arguments:?}: {help}"
        );
        assert!(
            help.contains("Local turn mode") && help.contains("bcode session permission-mode"),
            "{arguments:?}: {help}"
        );
    }
    // Passing them to machine provisioning fails before daemon or provider work, with a
    // diagnostic that names all supported routes.
    for arguments in [
        &["--yolo", "machine", "create", "probe"][..],
        &["machine", "create", "probe", "--yolo"],
        &["--disable-all-tools", "machine", "task", "probe", "do it"],
        &["machine", "task", "probe", "do it", "--no-tools"],
    ] {
        let root = tempfile::tempdir().expect("isolated CLI directory");
        let output = run_cli_at_root(root.path(), arguments, Stdio::piped(), Stdio::null());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "{arguments:?} unexpectedly succeeded"
        );
        assert_eq!(output.stdout, [] as [u8; 0], "{arguments:?}");
        assert!(
            stderr.contains("execution-mode flags are not supported by `bcode machine`")
                && stderr.contains("local turn commands")
                && stderr.contains("plugin commands that admit turns")
                && stderr.contains("bcode session permission-mode"),
            "{arguments:?}: {stderr}"
        );
        assert!(
            !root.path().join("bcode-state/sessions").exists(),
            "{arguments:?} created session state before rejecting execution-mode flags"
        );
    }
    // Built-in non-turn commands reject the flags before resolving or creating an explicit state
    // root.
    let root = tempfile::tempdir().expect("isolated CLI directory");
    let explicit = root.path().join("explicit-state");
    let output = run_cli_at_root(
        root.path(),
        &[
            "--state-root",
            explicit.to_str().unwrap(),
            "session",
            "start",
            "hi",
            "--yolo",
        ],
        Stdio::piped(),
        Stdio::null(),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert_eq!(output.stdout, [] as [u8; 0]);
    assert!(
        stderr.contains("execution-mode flags are supported only for local turn commands")
            && stderr.contains("plugin commands that admit turns")
            && stderr.contains("bcode session permission-mode"),
        "{stderr}"
    );
    assert!(
        !explicit.exists(),
        "explicit state root was created before rejecting execution-mode flags"
    );

    // Healthy configuration disabling default plugins hides `machine` from `--help`.
    let disabled = run_cli_with_fixture(&["--help"], false, Stdio::piped(), |root| {
        std::fs::write(root.join("bcode.toml"), "[plugins]\ndefault = \"none\"\n")
            .expect("valid config disabling plugins");
    });
    assert!(
        disabled.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&disabled.stderr)
    );
    assert_eq!(disabled.stderr, [] as [u8; 0]);
    let disabled_stdout = String::from_utf8_lossy(&disabled.stdout);
    assert!(
        !disabled_stdout
            .lines()
            .any(|line| line.trim_start().starts_with("machine ")),
        "disabled plugin command should be omitted from help: {disabled_stdout}"
    );

    // Broken configuration: help falls back to bundled plugins and notes default settings.
    for (arguments, expected) in [
        (&["--help"][..], "machine"),
        (&["machine", "--help"][..], "Usage: bcode machine"),
        (&["help", "machine"][..], "Usage: bcode machine"),
    ] {
        let output =
            run_cli_with_fixture(arguments, false, Stdio::piped(), write_broken_configuration);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{arguments:?} failed: {stderr}");
        assert!(stdout.contains(expected), "{arguments:?}: {stdout}");
        assert!(
            stderr.contains("default settings"),
            "{arguments:?} missing fallback note: {stderr}"
        );
        assert!(!stderr.contains("invalid TOML"));
    }

    // Non-help invocation of a plugin command beside broken configuration reports the config error.
    let broken_exec = run_cli_with_fixture(
        &["machine", "list"],
        false,
        Stdio::piped(),
        write_broken_configuration,
    );
    assert!(!broken_exec.status.success());
    assert_eq!(broken_exec.stdout, [] as [u8; 0]);
    assert!(String::from_utf8_lossy(&broken_exec.stderr).contains("config error"));
}

#[cfg(any(
    feature = "static-bundled-plugins",
    feature = "static-bundled-worktree-plugin"
))]
#[test]
fn worktree_help_uses_bundled_plugin_with_healthy_and_broken_configuration() {
    for broken in [false, true] {
        let setup = |root: &std::path::Path| {
            if broken {
                write_broken_configuration(root);
            }
        };
        for arguments in [&["worktree", "--help"][..], &["help", "worktree"][..]] {
            let output = run_cli_with_fixture(arguments, false, Stdio::piped(), setup);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success(),
                "broken={broken} {arguments:?} failed: {stderr}"
            );
            assert!(
                stdout.contains("attach"),
                "broken={broken} {arguments:?} should show plugin worktree subcommands: {stdout}"
            );
            assert!(
                !stdout.contains("--cwd"),
                "broken={broken} {arguments:?} showed outdated legacy worktree help: {stdout}"
            );
            if broken {
                assert!(
                    stderr.contains("default settings"),
                    "{arguments:?} missing fallback note: {stderr}"
                );
            } else {
                assert!(
                    stderr.is_empty(),
                    "{arguments:?} unexpected stderr: {stderr}"
                );
            }
        }

        let create = run_cli_with_fixture(
            &["worktree", "create", "--help"],
            false,
            Stdio::piped(),
            setup,
        );
        let stderr = String::from_utf8_lossy(&create.stderr);
        let stdout = String::from_utf8_lossy(&create.stdout);
        assert!(
            create.status.success(),
            "broken={broken} worktree create --help failed: {stderr}"
        );
        assert!(stdout.contains("--repo"), "broken={broken}: {stdout}");
        assert!(stdout.contains("--revision"), "broken={broken}: {stdout}");
        assert!(!stdout.contains("--cwd"), "broken={broken}: {stdout}");
        assert!(
            !stdout.contains("--attach-session-id"),
            "broken={broken}: {stdout}"
        );
        if broken {
            assert!(stderr.contains("default settings"), "{stderr}");
        } else {
            assert!(stderr.is_empty(), "{stderr}");
        }
    }
}

#[test]
fn config_only_bypasses_malformed_repository_config_in_process() {
    let session = "00000000-0000-0000-0000-000000000001";
    let output = run_cli_with_fixture(
        &[
            "--config-only",
            "trusted.toml",
            "send",
            session,
            "--file",
            "missing-prompt.txt",
            "--wait",
        ],
        false,
        Stdio::piped(),
        |root| {
            std::fs::write(root.join("trusted.toml"), "").expect("trusted config");
            std::fs::write(root.join("bcode.toml"), "invalid TOML !!!").expect("untrusted config");
        },
    );
    assert!(!output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout)
        .expect("command reached input handling without parsing repository config");
    assert_eq!(value["observation"], "unverified");
    assert!(value["receipt"].is_null());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("invalid TOML"));
}

#[test]
fn config_only_rejects_missing_or_malformed_trusted_file_without_fallback() {
    for trusted_contents in [
        None,
        Some("invalid TOML !!!"),
        Some("credential = \"private-config-canary"),
        Some("[model]\nmax_tool_rounds = \"private-config-canary\"\n"),
        Some("[composition]\nactive_profile = \"private-config-canary\"\n"),
    ] {
        let root = tempfile::tempdir().expect("isolated configuration directory");
        // Discovered configuration would otherwise permit daemon startup.
        std::fs::write(
            root.path().join("bcode.toml"),
            "[plugins]\ndefault = \"none\"\n",
        )
        .unwrap();
        if let Some(contents) = trusted_contents {
            std::fs::write(root.path().join("trusted.toml"), contents).unwrap();
        }
        let output = run_cli_at_root(
            root.path(),
            &["--config-only", "trusted.toml", "server", "run"],
            Stdio::piped(),
            Stdio::null(),
        );
        assert!(
            !output.status.success(),
            "invalid trusted config was accepted"
        );
        assert_eq!(output.stdout, [] as [u8; 0]);
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        assert!(diagnostic.contains("invalid exclusive configuration"));
        assert!(!diagnostic.contains("private-config-canary"));
        assert!(
            !root.path().join("bcode-state").exists(),
            "configuration rejection must precede daemon state creation"
        );
    }
}

#[cfg(unix)]
#[test]
fn config_only_rejects_fifo_without_waiting_for_writer() {
    let output = run_cli_with_fixture(
        &["--config-only", "trusted.fifo", "server", "run"],
        false,
        Stdio::piped(),
        |root| {
            assert!(
                Command::new("mkfifo")
                    .arg(root.join("trusted.fifo"))
                    .status()
                    .expect("create configuration FIFO")
                    .success()
            );
        },
    );
    assert!(!output.status.success());
    assert_eq!(output.stdout, [] as [u8; 0]);
    assert!(String::from_utf8_lossy(&output.stderr).contains("regular file"));
}

#[test]
fn broker_daemon_clients_do_not_autostart_a_missing_server() {
    for arguments in [
        vec!["server", "startup-probe"],
        vec!["plugin", "call", "auth-broker/v1", "serve", "--daemon"],
    ] {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("trusted.toml"), "").unwrap();
        let output = run_cli_at_root(
            root.path(),
            &[
                &[
                    "--config-only",
                    "trusted.toml",
                    "--request-timeout-secs",
                    "2",
                ][..],
                &arguments,
            ]
            .concat(),
            Stdio::piped(),
            Stdio::null(),
        );
        assert!(!output.status.success());
        assert!(!root.path().join("bcode-state/daemon-images").exists());
    }
}

#[test]
fn config_only_ignores_malformed_environment_configuration_in_process() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("trusted.toml"), "").unwrap();
    let mut command = isolated_cli(root.path());
    command
        .env("BCODE_CONFIG_TOML", "private-environment-canary = [invalid")
        .env(
            "BCODE_CONFIG",
            root.path().join("missing-environment-config.toml"),
        );
    let output = run_cli_command(
        command,
        &[
            "--config-only",
            "trusted.toml",
            "send",
            "00000000-0000-0000-0000-000000000001",
            "--file",
            "missing-prompt.txt",
            "--wait",
        ],
        Stdio::piped(),
        Stdio::null(),
    );
    assert!(!output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout)
        .expect("exclusive configuration reaches bounded prompt validation");
    assert_eq!(value["observation"], "unverified");
    assert!(value["receipt"].is_null());
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert!(!diagnostic.contains("private-environment-canary"));
    assert!(!diagnostic.contains("invalid exclusive configuration"));
}

#[test]
fn config_only_starts_daemon_without_parsing_repository_config() {
    let root = tempfile::tempdir().expect("isolated daemon directory");
    std::fs::write(
        root.path().join("trusted.toml"),
        "[plugins]\ndefault = \"none\"\n",
    )
    .unwrap();
    std::fs::write(root.path().join("bcode.toml"), "invalid TOML !!!").unwrap();
    let log_path = root.path().join("daemon.log");
    let mut daemon = ForegroundDaemon::new(
        isolated_cli(root.path())
            .env(
                "BCODE_CONFIG_TOML",
                "private-daemon-config-canary = [invalid",
            )
            .env("BCODE_CONFIG", root.path().join("bcode.toml"))
            .args(["--config-only", "trusted.toml", "server", "run"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log_path).unwrap())
            .spawn()
            .expect("start exclusively configured daemon"),
    );
    daemon.wait_until_ready(&log_path, || {
        run_cli_at_root(
            root.path(),
            &["--config-only", "trusted.toml", "server", "status"],
            Stdio::piped(),
            Stdio::null(),
        )
    });
    drop(daemon);
    let log = std::fs::read_to_string(&log_path).unwrap();
    assert!(!log.contains("private-daemon-config-canary"));
    assert!(!log.contains("invalid exclusive configuration"));
}

#[cfg(unix)]
#[test]
fn daemon_admits_sessions_from_clients_selecting_another_config_file() {
    let root = tempfile::tempdir().expect("isolated daemon directory");
    let providers = root.path().join("config/bcode/providers");
    let store = root.path().join("store");
    std::fs::create_dir_all(&providers).unwrap();
    std::fs::create_dir_all(&store).unwrap();
    // Generated configuration is commonly symlinked into the user config directory, with
    // a shared auth pool referenced relative to the selected file.
    std::fs::write(
        store.join("auth-pools.toml"),
        "schema_version = 1\n[auth.pools.accounts]\nprofiles = [\"one\"]\n",
    )
    .unwrap();
    std::os::unix::fs::symlink(
        store.join("auth-pools.toml"),
        root.path().join("config/bcode/auth-pools.toml"),
    )
    .unwrap();
    for (name, prefix) in [("daemon", "daemon/"), ("client", "client/")] {
        let target = store.join(format!("{name}.toml"));
        std::fs::write(
            &target,
            format!(
                "auth_pool_config = \"../auth-pools.toml\"\n[worktree]\nbranch_prefix = \"{prefix}\"\n"
            ),
        )
        .unwrap();
        std::os::unix::fs::symlink(&target, providers.join(format!("{name}.toml"))).unwrap();
    }
    std::fs::write(
        store.join("outside.toml"),
        "[worktree]\nbranch_prefix = \"outside/\"\n",
    )
    .unwrap();
    let repository = root.path().join("repository");
    std::fs::create_dir_all(repository.join(".git")).unwrap();
    std::fs::write(
        repository.join("bcode.toml"),
        "[worktree]\nroot = \"../worktrees\"\n",
    )
    .unwrap();
    let log_path = root.path().join("daemon.log");
    let mut daemon = ForegroundDaemon::new(
        isolated_cli(root.path())
            .env("BCODE_CONFIG", providers.join("daemon.toml"))
            .args(["server", "run"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log_path).unwrap())
            .spawn()
            .expect("start daemon"),
    );
    let client = |config: &std::path::Path, arguments: &[&str]| {
        let mut command = isolated_cli(root.path());
        command.env("BCODE_CONFIG", config).current_dir(&repository);
        run_cli_command(command, arguments, Stdio::piped(), Stdio::null())
    };
    daemon.wait_until_ready(&log_path, || {
        client(&providers.join("daemon.toml"), &["server", "status"])
    });
    for config in ["daemon.toml", "client.toml"] {
        let config = providers.join(config);
        let created = client(&config, &["session", "create"]);
        assert!(
            created.status.success(),
            "session for {config:?} was refused: {}",
            String::from_utf8_lossy(&created.stderr)
        );
        let session = String::from_utf8_lossy(&created.stdout).trim().to_owned();
        let sent = client(&config, &["send", &session, "hello"]);
        assert!(
            sent.status.success(),
            "turn for {config:?} was refused: {}",
            String::from_utf8_lossy(&sent.stderr)
        );
    }
    // Files outside the daemon's own config directory remain unverifiable.
    let created = client(&store.join("outside.toml"), &["session", "create"]);
    assert!(!created.status.success());
    assert!(String::from_utf8_lossy(&created.stderr).contains("managed_configuration_unavailable"));
}

fn run_cli(arguments: &[&str]) -> Output {
    run_cli_with_state(arguments, false)
}

fn run_cli_with_state(arguments: &[&str], blocked_state: bool) -> Output {
    run_cli_with_output(arguments, blocked_state, Stdio::piped())
}

fn run_cli_with_output(arguments: &[&str], blocked_state: bool, stdout: Stdio) -> Output {
    run_cli_with_fixture(arguments, blocked_state, stdout, |_| {})
}

fn run_cli_with_fixture(
    arguments: &[&str],
    blocked_state: bool,
    stdout: Stdio,
    setup: impl FnOnce(&std::path::Path),
) -> Output {
    run_cli_with_stdio(arguments, blocked_state, stdout, Stdio::null(), setup)
}

fn run_cli_with_stdio(
    arguments: &[&str],
    blocked_state: bool,
    stdout: Stdio,
    stdin: Stdio,
    setup: impl FnOnce(&std::path::Path),
) -> Output {
    let root = tempfile::tempdir().expect("isolated CLI directory");
    setup(root.path());
    if blocked_state {
        std::fs::write(root.path().join("bcode-state"), b"not a directory")
            .expect("blocked state fixture");
    }
    run_cli_at_root(root.path(), arguments, stdout, stdin)
}

/// The CLI, isolated in `root`, ready to time: the executable has run once before.
fn isolated_cli(root: &std::path::Path) -> Command {
    warm_cli_executable();
    cli_in(root)
}

fn cli_in(root: &std::path::Path) -> Command {
    let executable = std::path::Path::new(env!("CARGO_BIN_EXE_bcode"));
    let mut command = Command::new(executable);
    command
        .env_clear()
        // The executable's own resource trees (`target/debug/plugins`, where
        // `install-bundled-plugins` and plugin rebuilds install) are shared by
        // every build of this checkout, not this test's: run it as an artifact
        // that ships none, naming an absent snapshot beside it. Plugins come only
        // from the test's own roots, and a daemon it starts snapshots nothing.
        .env(
            bcode_plugin_sdk::artifact_resources::BCODE_ARTIFACT_RESOURCES_ENV,
            executable
                .parent()
                .expect("executable directory")
                .join("cli-process-tests-ship-no-resources"),
        )
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("BCODE_STATE_DIR", root.join("bcode-state"))
        .current_dir(root);
    command
}

fn run_cli_at_root(
    root: &std::path::Path,
    arguments: &[&str],
    stdout: Stdio,
    stdin: Stdio,
) -> Output {
    run_cli_command(isolated_cli(root), arguments, stdout, stdin)
}

fn run_cli_command(command: Command, arguments: &[&str], stdout: Stdio, stdin: Stdio) -> Output {
    run_cli_command_observed(command, arguments, stdout, stdin, String::new)
}

fn run_cli_command_observed(
    mut command: Command,
    arguments: &[&str],
    stdout: Stdio,
    stdin: Stdio,
    mut diagnostic: impl FnMut() -> String,
) -> Output {
    let mut child = command
        .args(arguments)
        .stdin(stdin)
        .stdout(stdout)
        .stderr(Stdio::piped())
        .spawn()
        .expect("CLI subprocess");
    // Drain concurrently so output cannot fill a pipe and stall process completion.
    let stdout = child.stdout.take().map(LiveCliCapture::start);
    let stderr = LiveCliCapture::start(child.stderr.take().expect("stderr pipe"));
    // No duration limit: the command, or a daemon it waits on, may be slow on a
    // loaded machine. It fails as hung only once neither it, its output nor any
    // of the test's long-running processes has progressed for STALL_WINDOW.
    let pid = child.id();
    let mut progress = ProgressWatch::new();
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll CLI") {
            break status;
        }
        if progress.stalled(|| {
            let mut readings = long_running_cpu_readings();
            readings.extend([
                process_cpu_reading(pid),
                stdout.as_ref().map(LiveCliCapture::len_reading),
                Some(stderr.len_reading()),
            ]);
            readings
        }) {
            let kill = child.kill();
            let reaped = child.wait();
            panic!(
                "CLI hung: no progress for {STALL_WINDOW:?}: argument_count={}; pid={pid}; kill={kill:?}; reaped={reaped:?}; stdout={}; stderr={}; {}",
                arguments.len(),
                stdout
                    .as_ref()
                    .map_or_else(|| "not captured".to_owned(), LiveCliCapture::diagnostic,),
                stderr.diagnostic(),
                diagnostic(),
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    // The command has exited, so its pipes close as soon as their readers drain
    // what is buffered, unless a process it started inherited one and keeps it
    // open. That never ends by waiting, so this bound only catches such a leak.
    let pipes_closed_by = Instant::now() + Duration::from_secs(30);
    let mut collect = |capture: LiveCliCapture| {
        let remaining = pipes_closed_by.saturating_duration_since(Instant::now());
        let completed = capture.done.recv_timeout(remaining);
        assert!(
            completed.is_ok(),
            "CLI output pipe stayed open after the CLI exited: status={status}; {}; {}",
            capture.diagnostic(),
            diagnostic(),
        );
        completed.unwrap().expect("read CLI output");
        let state = capture.state.lock().unwrap();
        assert!(!state.truncated, "CLI output exceeded 64 KiB capture limit");
        state.bytes.clone()
    };
    let stdout = stdout.map_or_else(Vec::new, &mut collect);
    let stderr = collect(stderr);
    Output {
        status,
        stdout,
        stderr,
    }
}

#[derive(Default)]
struct CliCaptureState {
    bytes: Vec<u8>,
    truncated: bool,
}

struct LiveCliCapture {
    state: std::sync::Arc<std::sync::Mutex<CliCaptureState>>,
    done: std::sync::mpsc::Receiver<std::io::Result<()>>,
}

impl LiveCliCapture {
    fn start(mut pipe: impl std::io::Read + Send + 'static) -> Self {
        let state = std::sync::Arc::new(std::sync::Mutex::new(CliCaptureState::default()));
        let retained = state.clone();
        let (sender, done) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let result = (|| -> std::io::Result<()> {
                let mut buffer = [0; 4096];
                loop {
                    let count = pipe.read(&mut buffer)?;
                    if count == 0 {
                        return Ok(());
                    }
                    let mut state = retained.lock().unwrap();
                    let keep = count.min(65_536_usize.saturating_sub(state.bytes.len()));
                    state.truncated |= keep != count;
                    state.bytes.extend_from_slice(&buffer[..keep]);
                }
            })();
            let _ = sender.send(result);
        });
        Self { state, done }
    }

    fn diagnostic(&self) -> String {
        let state = self.state.lock().unwrap();
        capture_diagnostic(&state.bytes, state.truncated)
    }

    /// How much has been captured, as a [`ProgressWatch`] reading.
    fn len_reading(&self) -> String {
        let (len, truncated) = {
            let state = self.state.lock().unwrap();
            (state.bytes.len(), state.truncated)
        };
        format!("{len} {truncated}")
    }
}

// Never place arbitrary subprocess output in timeout panics: it can contain config
// values, provider data or credentials. Retain bytes in memory, reporting only
// lengths and fixed, recognized startup markers.
fn capture_diagnostic(bytes: &[u8], truncated: bool) -> String {
    let text = String::from_utf8_lossy(bytes);
    let markers = [
        "daemon: running",
        "artifact identity:",
        "executable identity:",
        "client executable identity:",
        "registry identity:",
        "connected clients:",
        "instance:",
        "startup deadline",
        "permission denied",
        "Permission denied",
        "Address already in use",
        "panicked at",
    ]
    .into_iter()
    .filter(|marker| text.contains(marker))
    .collect::<Vec<_>>();
    format!(
        "retained_bytes={}; truncated={truncated}; recognized_markers={markers:?}; raw_output=withheld",
        bytes.len(),
    )
}

fn graph_cli_json(root: &std::path::Path, arguments: &[&str]) -> serde_json::Value {
    let output = run_cli_at_root(root, arguments, Stdio::piped(), Stdio::null());
    assert!(
        output.status.success(),
        "{arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("one complete JSON result")
}

/// Execute the CLI once, before any of its runs is timed.
///
/// The first execution of a freshly linked (or copied) debug executable waits while
/// the operating system inspects it: about 20 s on macOS for the 950 MB image, past
/// 30 s on a loaded machine, printing nothing. That is not the CLI's work and must not
/// count against a CLI call's or a daemon startup's deadline, so the first test to
/// reach the CLI runs `--version`, untimed, and every other test waits for it, also
/// untimed, before timing anything.
///
/// Nextest runs each test in its own process, so the warm-up is shared through a lock
/// file beside the executable, which records the identity of the file it warmed;
/// a relink or copy changes that identity and warms again.
fn warm_cli_executable() {
    static WARM: std::sync::Once = std::sync::Once::new();
    WARM.call_once(|| {
        use std::io::{Seek as _, Write as _};
        let executable = std::path::Path::new(env!("CARGO_BIN_EXE_bcode"));
        let metadata = std::fs::metadata(executable).expect("CLI executable");
        #[cfg(unix)]
        let inode = std::os::unix::fs::MetadataExt::ino(&metadata);
        #[cfg(not(unix))]
        let inode = 0_u64;
        let identity = format!(
            "{inode} {} {:?}",
            metadata.len(),
            metadata.modified().expect("executable modification time")
        );
        let mut lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(
                executable
                    .parent()
                    .expect("executable directory")
                    .join("cli-process-tests-warm.lock"),
            )
            .expect("warm-up lock file");
        // Held until `lock` drops: one process warms, the others wait for it.
        lock.lock().expect("warm-up lock");
        let mut warmed = String::new();
        lock.read_to_string(&mut warmed).expect("read warm-up lock");
        if warmed == identity {
            return;
        }
        let root = tempfile::tempdir().expect("warm-up directory");
        let output = cli_in(root.path())
            .arg("--version")
            .stdin(Stdio::null())
            .output()
            .expect("CLI subprocess");
        assert!(output.status.success(), "{output:?}");
        lock.set_len(0).expect("truncate warm-up lock");
        lock.rewind().expect("rewind warm-up lock");
        lock.write_all(identity.as_bytes()).expect("record warm-up");
    });
}

fn start_graph_test_daemon(root: &tempfile::TempDir) -> ForegroundDaemon {
    start_graph_test_daemon_with_setup(root, |_| {})
}

fn start_graph_test_daemon_with_setup(
    root: &tempfile::TempDir,
    setup: impl FnOnce(&std::path::Path),
) -> ForegroundDaemon {
    let plugins = root.path().join("config/bcode/plugins");
    link_fixture_plugin(&plugins, "DEFAULT_AGENTS", "bcode.default-agents");
    std::fs::write(
        root.path().join("bcode.toml"),
        "[plugins]\ndefault = \"none\"\nenabled = [\"bcode.default-agents\"]\n",
    )
    .unwrap();
    setup(&plugins);
    eprintln!("graph fixture phase: daemon_spawn_begin");
    let log_path = root.path().join("daemon.log");
    let mut daemon = ForegroundDaemon::new(
        isolated_cli(root.path())
            .args(["server", "run"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log_path).unwrap())
            .spawn()
            .unwrap(),
    );
    // Probe without autostart: `server status` would start a second daemon
    // (loading every plugin) if this one had not bound its endpoint.
    daemon.wait_until_ready(&log_path, || {
        run_cli_at_root(
            root.path(),
            &["server", "startup-probe"],
            Stdio::piped(),
            Stdio::null(),
        )
    });
    eprintln!("graph fixture phase: daemon_status_ready");
    daemon
}

#[test]
fn auth_pool_daemon_status_returns_json_from_real_host() {
    let root = tempfile::tempdir().unwrap();
    let daemon = start_graph_test_daemon(&root);
    let pools = graph_cli_json(root.path(), &["auth", "pool", "daemon-status"]);
    assert!(pools.is_array());
    drop(daemon);
}

#[test]
fn auth_pool_preference_failure_is_secret_safe_through_real_host() {
    let root = tempfile::tempdir().unwrap();
    let daemon = start_graph_test_daemon(&root);
    let output = run_cli_at_root(
        root.path(),
        &[
            "session",
            "set-auth-pool",
            "private-pool-marker",
            "--profile",
            "private-profile-marker",
            "--json",
        ],
        Stdio::piped(),
        Stdio::null(),
    );
    drop(daemon);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stdout, [] as [u8; 0]);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("auth_pool_preference"));
    assert!(error.contains("could not be saved"));
    assert!(!error.contains("private-pool-marker"));
    assert!(!error.contains("private-profile-marker"));
}

#[test]
fn auth_pool_preference_set_and_clear_preserves_configuration() {
    let root = tempfile::tempdir().unwrap();
    let daemon = start_graph_test_daemon(&root);
    let path = root.path().join("bcode.toml");
    let config = format!(
        "{}\n[auth.profiles.first]\nbackend = \"sshenv\"\nscheme = \"chatgpt\"\n[auth.profiles.second]\nbackend = \"sshenv\"\nscheme = \"chatgpt\"\n[auth.pools.test]\nprofiles = [\"first\", \"second\"]\nstrategy = \"failover\"\n",
        std::fs::read_to_string(&path).unwrap()
    );
    std::fs::write(&path, &config).unwrap();
    let set = graph_cli_json(
        root.path(),
        &[
            "session",
            "set-auth-pool",
            "test",
            "--profile",
            "second",
            "--json",
        ],
    );
    assert_eq!(set["status"], "auth_pool_preference_set");
    let pools = graph_cli_json(root.path(), &["auth", "pool", "daemon-status"]);
    let pool = pools
        .as_array()
        .unwrap()
        .iter()
        .find(|pool| pool["pool"] == "test")
        .unwrap();
    assert_eq!(pool["preferred_profile"], "second");
    assert_eq!(pool["preference_source"], "interactive_state");
    graph_cli_json(
        root.path(),
        &["session", "set-auth-pool", "test", "--clear", "--json"],
    );
    let pools = graph_cli_json(root.path(), &["auth", "pool", "daemon-status"]);
    let pool = pools
        .as_array()
        .unwrap()
        .iter()
        .find(|pool| pool["pool"] == "test")
        .unwrap();
    assert_eq!(pool["preferred_profile"], "first");
    assert_eq!(pool["preference_source"], "pool_order");
    assert_eq!(std::fs::read_to_string(path).unwrap(), config);
    drop(daemon);
}

#[test]
fn auth_pool_daemon_status_reports_connection_failure_without_json() {
    let output = run_cli_with_state(&["auth", "pool", "daemon-status"], true);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stdout, [] as [u8; 0]);
    assert_ne!(output.stderr, [] as [u8; 0]);
}

#[test]
fn plugin_contributions_returns_daemon_schema_without_invocation() {
    let root = tempfile::tempdir().unwrap();
    let daemon = start_graph_test_daemon(&root);
    let value = graph_cli_json(root.path(), &["plugin", "contributions"]);
    assert!(value["commands"].is_array());
    assert!(value["command_contributions"].is_array());
    assert!(value["config_extensions"].is_array());
    assert!(value["composer_contributions"].is_array());
    assert_eq!(
        value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>(),
        std::collections::BTreeSet::from([
            "commands",
            "command_contributions",
            "config_extensions",
            "composer_contributions",
        ])
    );
    let contributions: bcode_plugin_sdk::PluginContributions =
        serde_json::from_value(value.clone()).expect("typed daemon contributions");
    assert_eq!(serde_json::to_value(contributions).unwrap(), value);
    drop(daemon);
}

#[test]
fn composer_draft_cli_reads_sets_and_clears_live_daemon() {
    let root = tempfile::tempdir().unwrap();
    let daemon = start_graph_test_daemon(&root);
    let directory = root.path().to_str().unwrap();
    let base = [
        "session",
        "composer-draft",
        "--launch-working-directory",
        directory,
    ];
    assert_eq!(graph_cli_json(root.path(), &base), serde_json::Value::Null);
    let path = root.path().join("draft.txt");
    let text = "draft with Unicode λ\nand a trailing newline\n";
    std::fs::write(&path, text).unwrap();
    let mut set = base.to_vec();
    set.extend(["--set-file", path.to_str().unwrap()]);
    assert_eq!(graph_cli_json(root.path(), &set), serde_json::Value::Null);
    assert_eq!(graph_cli_json(root.path(), &base), serde_json::json!(text));
    let session = graph_cli_json(root.path(), &["session", "create", "draft-test", "--json"]);
    let session_scope = [
        "session",
        "composer-draft",
        "--session-id",
        session["id"].as_str().unwrap(),
    ];
    assert_eq!(
        graph_cli_json(root.path(), &session_scope),
        serde_json::Value::Null
    );
    std::fs::write(&path, "session-only draft").unwrap();
    let mut session_set = session_scope.to_vec();
    session_set.extend(["--set-file", path.to_str().unwrap()]);
    assert_eq!(
        graph_cli_json(root.path(), &session_set),
        serde_json::Value::Null
    );
    assert_eq!(
        graph_cli_json(root.path(), &session_scope),
        serde_json::json!("session-only draft")
    );
    assert_eq!(graph_cli_json(root.path(), &base), serde_json::json!(text));
    let mut session_clear = session_scope.to_vec();
    session_clear.push("--clear");
    assert_eq!(
        graph_cli_json(root.path(), &session_clear),
        serde_json::Value::Null
    );
    assert_eq!(
        graph_cli_json(root.path(), &session_scope),
        serde_json::Value::Null
    );
    assert_eq!(graph_cli_json(root.path(), &base), serde_json::json!(text));
    let mut clear = base.to_vec();
    clear.push("--clear");
    assert_eq!(graph_cli_json(root.path(), &clear), serde_json::Value::Null);
    assert_eq!(graph_cli_json(root.path(), &base), serde_json::Value::Null);
    drop(daemon);
}

#[test]
#[allow(clippy::too_many_lines)] // One ordered journey; splitting it would hide the sequence.
fn waited_prompt_reports_unavailable_provider_through_live_daemon() {
    let root = tempfile::tempdir().unwrap();
    let daemon = start_graph_test_daemon(&root);
    let session = graph_cli_json(root.path(), &["session", "create", "wait-target", "--json"]);
    let id = session["id"].as_str().unwrap();
    std::fs::write(
        root.path().join("prompt.txt"),
        "Arbitrary prompt: $(touch should-not-exist) 🦀",
    )
    .unwrap();
    let arguments = [
        "send",
        id,
        "--file",
        "prompt.txt",
        "--wait",
        "--timeout-secs",
        "10",
        "--producer",
        "ci.regression",
        "--idempotency-key",
        "same-job",
    ];
    let output = run_cli_at_root(root.path(), &arguments, Stdio::piped(), Stdio::null());
    assert_eq!(
        output.status.code(),
        Some(2),
        "initial terminal status={} stdout={} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).expect("terminal JSON");
    assert_eq!(result["schema_version"], 1);
    assert_eq!(result["session_id"], id);
    assert!(result["receipt"]["turn_id"].as_str().is_some());
    assert_eq!(result["outcome"], "provider_unavailable");
    let history = graph_cli_json(root.path(), &["session", "history", id, "--json"]);
    // The same prompt over standard input, which can be read only once, is the same job.
    let mut from_stdin = vec!["send", id, "--stdin"];
    from_stdin.extend(&arguments[4..]);
    let repeated = run_cli_at_root(
        root.path(),
        &from_stdin,
        Stdio::piped(),
        Stdio::from(std::fs::File::open(root.path().join("prompt.txt")).unwrap()),
    );
    assert_eq!(
        repeated.status.code(),
        Some(2),
        "repeated terminal status={} stdout={} stderr={}",
        repeated.status,
        String::from_utf8_lossy(&repeated.stdout),
        String::from_utf8_lossy(&repeated.stderr)
    );
    let repeated: serde_json::Value =
        serde_json::from_slice(&repeated.stdout).expect("repeated terminal JSON");
    assert_eq!(repeated["receipt"], result["receipt"]);
    assert_eq!(repeated["session_id"], result["session_id"]);
    assert_eq!(repeated, result);
    assert_eq!(
        graph_cli_json(root.path(), &["session", "history", id, "--json"]),
        history
    );
    std::fs::write(
        root.path().join("prompt.txt"),
        "Different prompt for the same job",
    )
    .unwrap();
    // Queued admission binds producer/key to immutable prompt and execution facts.
    // A changed request must be rejected; an unverified envelope is not evidence
    // of the original terminal outcome. Check rejection and unchanged canonical
    // history, then replay the original request to verify its settled receipt.
    let changed_prompt_replay =
        run_cli_at_root(root.path(), &arguments, Stdio::piped(), Stdio::null());
    assert_eq!(
        changed_prompt_replay.status.code(),
        Some(1),
        "changed admission status={} stdout={} stderr={}",
        changed_prompt_replay.status,
        String::from_utf8_lossy(&changed_prompt_replay.stdout),
        String::from_utf8_lossy(&changed_prompt_replay.stderr)
    );
    // The owner's conflicting queued identity error is normalized by the session
    // application boundary, not the generic request-error boundary.
    assert!(
        String::from_utf8_lossy(&changed_prompt_replay.stderr).contains("session_unavailable"),
        "changed immutable admission must be rejected by the owner: status={} stdout={} stderr={}",
        changed_prompt_replay.status,
        String::from_utf8_lossy(&changed_prompt_replay.stdout),
        String::from_utf8_lossy(&changed_prompt_replay.stderr)
    );
    assert_eq!(
        graph_cli_json(root.path(), &["session", "history", id, "--json"]),
        history
    );
    std::fs::write(
        root.path().join("prompt.txt"),
        "Arbitrary prompt: $(touch should-not-exist) 🦀",
    )
    .unwrap();
    eprintln!("waited prompt phase: original_replay_begin");
    let original_replay = run_cli_at_root(root.path(), &arguments, Stdio::piped(), Stdio::null());
    assert_eq!(
        original_replay.status.code(),
        Some(2),
        "original replay status={} stdout={} stderr={}",
        original_replay.status,
        String::from_utf8_lossy(&original_replay.stdout),
        String::from_utf8_lossy(&original_replay.stderr)
    );
    let original_replay: serde_json::Value =
        serde_json::from_slice(&original_replay.stdout).expect("verified original terminal JSON");
    assert_eq!(original_replay, result);
    assert_eq!(
        graph_cli_json(root.path(), &["session", "history", id, "--json"]),
        history
    );
    assert!(!root.path().join("should-not-exist").exists());
    drop(daemon);
}

#[test]
fn targeted_cancellation_cli_reports_live_daemon_acknowledgement() {
    let root = tempfile::tempdir().unwrap();
    let daemon = start_graph_test_daemon(&root);
    let session = graph_cli_json(
        root.path(),
        &["session", "create", "cancel-target", "--json"],
    );
    let id = session["id"].as_str().unwrap();
    let result = graph_cli_json(
        root.path(),
        &["cancel", id, "--turn-id", "stale-具体", "--json"],
    );
    assert_eq!(
        result,
        serde_json::json!({
            "kind": "turn", "cancellation_requested": false,
        })
    );
    let conflict = run_cli_at_root(
        root.path(),
        &[
            "cancel",
            id,
            "--turn-id",
            "stale-具体",
            "--clear-queue",
            "--json",
        ],
        Stdio::piped(),
        Stdio::null(),
    );
    assert!(!conflict.status.success());
    assert_eq!(conflict.stdout, [] as [u8; 0]);
    drop(daemon);
}

#[test]
fn derivation_cli_executes_and_observes_live_daemon() {
    let root = tempfile::tempdir().unwrap();
    let daemon = start_graph_test_daemon(&root);
    let session = graph_cli_json(
        root.path(),
        &["session", "create", "derivation-source", "--json"],
    );
    let id = session["id"].as_str().unwrap();
    let source = graph_cli_json(root.path(), &["session", "derivation-snapshot", id]);
    let generation = source["generation"].to_string();
    let page = graph_cli_json(
        root.path(),
        &[
            "session",
            "derivation-prompts",
            id,
            "--generation",
            &generation,
            "--limit",
            "1",
        ],
    );
    assert_eq!(page["generation"], source["generation"]);
    assert_eq!(page["candidates"], serde_json::json!([]));
    let operation_id = "00000000-0000-0000-0000-000000000042";
    let request = serde_json::json!({
        "version": source["version"], "operation_id": operation_id,
        "idempotency_key": "cli-derivation-test", "source": source,
        "cutoff_sequence": 0, "destination_name": "derived-test",
        "initial_draft": "derived draft",
        "lineage": {"producer": "cli-test", "operation_kind": "test"}
    });
    let path = root.path().join("derive.json");
    std::fs::write(&path, serde_json::to_vec(&request).unwrap()).unwrap();
    let args = ["session", "derive", "--request", path.to_str().unwrap()];
    let outcome = graph_cli_json(root.path(), &args);
    assert_eq!(outcome["status"], "succeeded");
    assert_ne!(outcome["session"]["id"], session["id"]);
    assert_eq!(graph_cli_json(root.path(), &args), outcome);
    let status = graph_cli_json(root.path(), &["session", "derivation-status", operation_id]);
    assert_eq!(status["outcome"], outcome);
    assert_eq!(
        graph_cli_json(root.path(), &["session", "cancel-derivation", operation_id]),
        false
    );
    assert_eq!(
        graph_cli_json(
            root.path(),
            &[
                "session",
                "composer-draft",
                "--session-id",
                outcome["session"]["id"].as_str().unwrap()
            ]
        ),
        "derived draft"
    );
    drop(daemon);
}

#[test]
fn presentation_note_cli_appends_without_submitting_turn() {
    let root = tempfile::tempdir().unwrap();
    let daemon = start_graph_test_daemon(&root);
    let session = graph_cli_json(root.path(), &["session", "create", "note-test", "--json"]);
    let id = session["id"].as_str().unwrap();
    let path = root.path().join("note.txt");
    let text = "**note λ**\n";
    std::fs::write(&path, text).unwrap();
    assert_eq!(
        graph_cli_json(
            root.path(),
            &[
                "session",
                "append-presentation-note",
                id,
                "--source-id",
                "cli-test",
                "--note-id",
                "note-1",
                "--text-file",
                path.to_str().unwrap(),
                "--format",
                "markdown"
            ]
        ),
        serde_json::Value::Null
    );
    let page = graph_cli_json(root.path(), &["session", "history", id, "--json"]);
    let serialized = serde_json::to_string(&page).unwrap();
    assert!(serialized.contains("plugin_status_note"), "{page}");
    assert!(serialized.contains("presentation_only"), "{page}");
    assert!(serialized.contains("note-1"), "{page}");
    assert!(!serialized.contains("user_message"), "{page}");
    drop(daemon);
}

#[test]
fn derivation_commands_validate_identity_and_reach_daemon() {
    for command in [
        "derivation-snapshot",
        "derivation-status",
        "cancel-derivation",
    ] {
        let invalid = run_cli_with_state(&["session", command, "not-an-id"], true);
        assert_eq!(invalid.status.code(), Some(2));
        assert_eq!(invalid.stdout, [] as [u8; 0]);
        let failed = run_cli_with_state(
            &["session", command, "00000000-0000-0000-0000-000000000001"],
            true,
        );
        assert_eq!(failed.status.code(), Some(1));
        assert_eq!(failed.stdout, [] as [u8; 0]);
        assert_ne!(failed.stderr, [] as [u8; 0]);
    }
}

#[test]
fn composer_draft_requires_one_scope_and_reports_daemon_failure() {
    let missing = run_cli_with_state(&["session", "composer-draft"], true);
    assert_eq!(missing.status.code(), Some(2));
    assert_eq!(missing.stdout, [] as [u8; 0]);
    let conflicting = run_cli_with_state(
        &[
            "session",
            "composer-draft",
            "--session-id",
            "00000000-0000-0000-0000-000000000001",
            "--launch-working-directory",
            "/unused",
        ],
        true,
    );
    assert_eq!(conflicting.status.code(), Some(2));
    assert_eq!(conflicting.stdout, [] as [u8; 0]);
    let failed = run_cli_with_state(
        &[
            "session",
            "composer-draft",
            "--launch-working-directory",
            "/unused",
        ],
        true,
    );
    assert_eq!(failed.status.code(), Some(1));
    assert_eq!(failed.stdout, [] as [u8; 0]);
    assert_ne!(failed.stderr, [] as [u8; 0]);
}

#[test]
fn plugin_contributions_rejects_local_roots_and_reports_daemon_failure() {
    let invalid = run_cli_with_state(&["plugin", "contributions", "--root", "unused"], true);
    assert_eq!(invalid.status.code(), Some(2));
    assert_eq!(invalid.stdout, [] as [u8; 0]);
    let failed = run_cli_with_state(&["plugin", "contributions"], true);
    assert_eq!(failed.status.code(), Some(1));
    assert_eq!(failed.stdout, [] as [u8; 0]);
    assert_ne!(failed.stderr, [] as [u8; 0]);
}

#[test]
fn live_capture_retains_partial_output_before_pipe_closes() {
    struct GatedOutput {
        first: bool,
        ready: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    }
    impl std::io::Read for GatedOutput {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if self.first {
                self.first = false;
                let bytes = b"startup deadline: private-canary";
                buffer[..bytes.len()].copy_from_slice(bytes);
                return Ok(bytes.len());
            }
            let _ = self.ready.send(());
            let _ = self.release.recv();
            Ok(0)
        }
    }
    let (ready, observed) = std::sync::mpsc::channel();
    let (release, gate) = std::sync::mpsc::channel();
    let capture = LiveCliCapture::start(GatedOutput {
        first: true,
        ready,
        release: gate,
    });
    observed.recv_timeout(Duration::from_secs(1)).unwrap();
    let diagnostic = capture.diagnostic();
    assert!(diagnostic.contains("startup deadline"));
    assert!(!diagnostic.contains("private-canary"));
    assert!(matches!(
        capture.done.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    release.send(()).unwrap();
    capture
        .done
        .recv_timeout(Duration::from_secs(1))
        .unwrap()
        .unwrap();
    assert_eq!(
        capture.state.lock().unwrap().bytes,
        b"startup deadline: private-canary"
    );
}

#[test]
fn live_capture_bounds_storage_and_drains_output() {
    let capture = LiveCliCapture::start(std::io::repeat(b'x').take(100_000));
    capture
        .done
        .recv_timeout(Duration::from_secs(1))
        .unwrap()
        .unwrap();
    let state = capture.state.lock().unwrap();
    let (retained, truncated) = (state.bytes.len(), state.truncated);
    drop(state);
    assert_eq!(retained, 65_536);
    assert!(truncated);
}

#[test]
fn timeout_diagnostics_do_not_echo_untrusted_output() {
    let diagnostic = capture_diagnostic(
        b"panicked at secret-path\nAuthorization: Bearer private-canary\nartifact identity: secret-value",
        true,
    );
    assert!(diagnostic.contains("panicked at"));
    assert!(diagnostic.contains("artifact identity:"));
    assert!(diagnostic.contains("truncated=true"));
    assert!(!diagnostic.contains("private-canary"));
    assert!(!diagnostic.contains("secret-path"));
    assert!(!diagnostic.contains("secret-value"));
}

#[test]
fn output_capture_reports_truncation_and_drains_remaining_bytes() {
    for size in [0, 65_536, 65_537, 100_000] {
        let mut input = std::io::repeat(b'x').take(size);
        let (bytes, truncated) = capture_output(&mut input).expect("capture output");
        assert_eq!(bytes.len() as u64, size.min(65_536));
        assert_eq!(truncated, size > 65_536);
        assert_eq!(input.limit(), 0);
    }
}

#[test]
fn complete_backfill_rejects_ignored_cursor_before_startup() {
    for command in ["search-backfill", "search-backfill-start"] {
        assert_usage_error(
            &[
                "session",
                command,
                "--cursor",
                "1:00000000-0000-0000-0000-000000000001",
                "--json",
            ],
            "--cursor is unsupported for complete backfill",
        );
    }
}

#[test]
fn interaction_help_distinguishes_input_and_resolution_limits() {
    let output = run_cli(&["interaction", "respond", "--help"]);
    assert!(output.status.success());
    assert_eq!(output.stderr, [] as [u8; 0]);
    let text = String::from_utf8(output.stdout).expect("help UTF-8");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(text.contains("Input is capped at 256 KiB"), "{text}");
    assert!(text.contains("encoded resolution to 64 KiB"), "{text}");
    assert!(text.contains("including envelope and escaping"), "{text}");
}

#[test]
fn complete_backfill_help_describes_cursor_and_slice_limits() {
    for command in ["search-backfill", "search-backfill-start"] {
        let output = run_cli(&["session", command, "--help"]);
        assert!(output.status.success());
        assert_eq!(output.stderr, [] as [u8; 0]);
        let text = String::from_utf8(output.stdout).expect("help UTF-8");
        assert!(text.contains("Unsupported legacy option"), "{text}");
        assert!(text.contains("not a total operation timeout"), "{text}");
    }
}

fn assert_usage_error(arguments: &[&str], diagnostic: &str) {
    let output = run_cli(arguments);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(output.stdout.is_empty(), "unexpected machine output");
    assert!(stderr.contains(diagnostic), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
}

#[test]
fn conflicting_history_cursors_fail_before_daemon_access() {
    for command in ["history", "inspect"] {
        let mut arguments = vec!["session", command, "00000000-0000-0000-0000-000000000001"];
        if command == "inspect" {
            arguments.push("terminal-outcomes");
        }
        arguments.extend(["--after", "1", "--before", "2", "--json"]);
        assert_usage_error(
            &arguments,
            "session history accepts only one of --after or --before",
        );
    }
}

#[cfg(unix)]
#[test]
fn model_ignore_mutations_preserve_unreadable_state_targets() {
    for missing in [false, true] {
        let fixture = tempfile::tempdir().expect("state target fixture");
        let target = fixture.path().join("ignores.toml");
        if !missing {
            std::fs::write(&target, b"invalid [toml").unwrap();
        }
        for command in ["ignore", "unignore"] {
            for json in [false, true] {
                let mut arguments =
                    vec!["model", command, "example", "--provider", "custom-provider"];
                if json {
                    arguments.push("--json");
                }
                let output = run_cli_with_fixture(&arguments, false, Stdio::piped(), |root| {
                    let state = root.join("bcode-state");
                    std::fs::create_dir_all(&state).unwrap();
                    std::os::unix::fs::symlink(&target, state.join("model-ignores.toml")).unwrap();
                });
                assert_eq!(
                    output.status.code(),
                    Some(1),
                    "{arguments:?}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(
                    output.stdout.is_empty(),
                    "unexpected receipt: {arguments:?}"
                );
                if missing {
                    assert!(!target.exists(), "must not create dangling symlink target");
                } else {
                    assert_eq!(std::fs::read(&target).unwrap(), b"invalid [toml");
                }
            }
        }
    }
}

#[test]
fn model_ignore_diagnostics_do_not_disclose_state_contents() {
    for contents in [
        "secret-token-123 = [",
        "[providers.first]\nmodels = [\"secret-token-123\", 42]",
    ] {
        for command in ["ignored", "ignore", "unignore"] {
            for json in [false, true] {
                let mut arguments = vec!["model", command];
                if command != "ignored" {
                    arguments.extend(["example", "--provider", "custom-provider"]);
                }
                if json {
                    arguments.push("--json");
                }
                let output = run_cli_with_fixture(&arguments, false, Stdio::piped(), |root| {
                    let state = root.join("bcode-state");
                    std::fs::create_dir_all(&state).unwrap();
                    std::fs::write(state.join("model-ignores.toml"), contents).unwrap();
                });
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert_eq!(output.status.code(), Some(1), "{arguments:?}: {stderr}");
                assert!(
                    output.stdout.is_empty(),
                    "unexpected receipt: {arguments:?}"
                );
                assert!(
                    stderr.contains("invalid TOML or ignore-rule schema"),
                    "{stderr}"
                );
                assert!(!stderr.contains("secret-token-123"), "{stderr}");
            }
        }
    }
}

#[test]
fn ignored_models_json_filters_provider_rules() {
    for provider in [None, Some("first"), Some("missing")] {
        let mut arguments = vec!["model", "ignored", "--json"];
        if let Some(provider) = provider {
            arguments.extend(["--provider", provider]);
        }
        let output = run_cli_with_fixture(&arguments, false, Stdio::piped(), |root| {
            let state = root.join("bcode-state");
            std::fs::create_dir_all(&state).unwrap();
            std::fs::write(state.join("model-ignores.toml"), "[providers.first]\nmodels = [\"one\"]\npatterns = [\"test-*\"]\n[providers.second]\nmodels = [\"two\"]\n").unwrap();
        });
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            value.as_object().unwrap().len(),
            match provider {
                None => 2,
                Some("first") => 1,
                _ => 0,
            }
        );
        if provider != Some("missing") {
            assert_eq!(value["first"]["models"], serde_json::json!(["one"]));
            assert_eq!(value["first"]["patterns"], serde_json::json!(["test-*"]));
        }
        assert_eq!(output.stderr, [] as [u8; 0]);
    }
}

#[test]
fn model_ignore_mutations_return_json_receipts() {
    for (command, operation) in [("ignore", "model_ignored"), ("unignore", "model_unignored")] {
        let arguments = [
            "model",
            command,
            "example",
            "--provider",
            "custom-provider",
            "--json",
        ];
        let output = run_cli(&arguments);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let receipt: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(receipt["operation"], operation);
        assert_eq!(receipt["provider"], "custom-provider");
        assert_eq!(receipt["model_id"], "example");
        assert!(
            receipt["state_path"]
                .as_str()
                .unwrap()
                .ends_with("model-ignores.toml")
        );
        assert_eq!(output.stderr, [] as [u8; 0]);
        let failed = run_cli_with_state(&arguments, true);
        assert_eq!(failed.status.code(), Some(1));
        assert_eq!(failed.stdout, [] as [u8; 0]);
    }
}

#[test]
fn explicit_model_ignore_provider_does_not_require_a_configured_default() {
    for command in ["ignore", "unignore"] {
        let output = run_cli(&["model", command, "example", "--provider", "custom-provider"]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{command}: {stderr}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("example"), "{stdout}");
        assert!(stdout.contains("custom-provider"), "{stdout}");
        assert!(output.stderr.is_empty(), "{stderr}");
    }
}

#[test]
fn model_inspection_commands_report_daemon_failure_without_results() {
    for command in ["list", "status", "diagnostics", "capabilities", "validate"] {
        for json in [false, true] {
            let mut arguments = vec!["model", command];
            if json {
                arguments.push("--json");
            }
            let output = run_cli_with_state(&arguments, true);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(1), "{arguments:?}: {stderr}");
            assert!(output.stdout.is_empty(), "unexpected result: {arguments:?}");
            assert!(stderr.starts_with("error:"), "{arguments:?}: {stderr}");
            assert!(!stderr.contains("panicked"), "{arguments:?}: {stderr}");
        }
    }
}

#[test]
fn model_set_alias_accepts_machine_output_and_reports_daemon_failure() {
    for prefix in [vec!["model", "set"], vec!["session", "set-model"]] {
        for json in [false, true] {
            let mut arguments = prefix.clone();
            arguments.extend([
                "00000000-0000-0000-0000-000000000001",
                "example",
                "--provider",
                "provider",
            ]);
            if json {
                arguments.push("--json");
            }
            let output = run_cli_with_state(&arguments, true);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(1), "{arguments:?}: {stderr}");
            assert!(
                output.stdout.is_empty(),
                "unexpected success receipt: {arguments:?}"
            );
            assert!(stderr.starts_with("error:"), "{stderr}");
            assert!(!stderr.contains("panicked"), "{stderr}");
        }
    }
}

#[test]
fn permission_commands_report_daemon_failure_without_success_receipts() {
    for arguments in [
        vec!["permission", "status"],
        vec!["permission", "list"],
        vec!["permission", "approve", "pending"],
        vec!["permission", "approve", "pending", "--remember"],
        vec!["permission", "deny", "pending"],
        vec!["permission", "resolve-batch", "batch", "--approve"],
        vec!["permission", "resolve-batch", "batch", "--deny"],
        vec![
            "permission",
            "add",
            "--agent",
            "build",
            "--category",
            "read",
            "--pattern",
            "*",
            "--action",
            "ask",
        ],
    ] {
        for json in [false, true] {
            let mut args = arguments.clone();
            if json {
                args.push("--json");
            }
            let output = run_cli_with_state(&args, true);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
            assert!(
                output.stdout.is_empty(),
                "unexpected success receipt: {args:?}"
            );
            assert!(stderr.starts_with("error:"), "{args:?}: {stderr}");
            assert!(!stderr.contains("panicked"), "{args:?}: {stderr}");
        }
    }
}

#[test]
fn worktree_commands_report_daemon_failure_without_json() {
    for arguments in [
        vec!["worktree", "list", "--json"],
        vec!["worktree", "create", "test-worktree", "--json"],
        vec!["worktree", "remove", "test-worktree", "--yes", "--json"],
    ] {
        let output = run_cli_with_state(&arguments, true);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{arguments:?}: {stderr}");
        assert!(output.stdout.is_empty(), "unexpected result: {arguments:?}");
        assert!(stderr.starts_with("error:"), "{stderr}");
        assert!(!stderr.contains("panicked"), "{stderr}");
        assert!(!stderr.contains("requires --yes"), "{stderr}");
    }
}

/// The daemon runs in a directory where the caller's relative paths name other places.
#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)] // One ordered journey; splitting it would start more daemons.
fn worktree_commands_act_where_the_caller_is_not_where_the_daemon_runs() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let repo = root.join("work/repo");
    let daemon_directory = root.join("daemon/home");
    let bin = root.join("bin");
    for directory in [&repo, &daemon_directory, &bin] {
        std::fs::create_dir_all(directory).unwrap();
    }
    let git = |arguments: &[&str]| {
        let output = Command::new("git")
            .args([
                "-c",
                "user.name=Bcode Test",
                "-c",
                "user.email=bcode@example.test",
            ])
            .args(arguments)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(output.status.success(), "{arguments:?}: {output:?}");
    };
    git(&["init", "--quiet", "--initial-branch", "main"]);
    git(&["commit", "--quiet", "--allow-empty", "-m", "initial"]);

    let plugins = if cfg!(any(
        feature = "static-bundled-plugins",
        feature = "static-bundled-worktree-plugin"
    )) {
        "[plugins]\ndefault = \"none\"\nenabled = [\"bcode.worktree\"]\n"
    } else {
        "[plugins]\ndefault = \"none\"\n"
    };
    std::fs::write(daemon_directory.join("bcode.toml"), plugins).unwrap();
    std::fs::write(
        repo.join("bcode.toml"),
        format!("{plugins}[worktree.setup]\ndirenv_allow = true\n"),
    )
    .unwrap();
    // A stand-in for direnv records what it is asked to trust.
    let trusted = root.join("trusted.log");
    std::fs::write(
        bin.join("direnv"),
        format!("#!/bin/sh\necho \"$1 $2\" >> '{}'\n", trusted.display()),
    )
    .unwrap();
    std::fs::set_permissions(bin.join("direnv"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(root.join(".envrc"), "above every worktree\n").unwrap();

    let command = |directory: &std::path::Path| {
        let mut command = isolated_cli(&root);
        command.current_dir(directory).env(
            "PATH",
            format!("{}:/usr/local/bin:/usr/bin:/bin", bin.display()),
        );
        command
    };
    let log_path = root.join("daemon.log");
    let mut daemon = ForegroundDaemon::new(
        command(&daemon_directory)
            .args(["server", "run"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log_path).unwrap())
            .spawn()
            .unwrap(),
    );
    daemon.wait_until_ready(&log_path, || {
        run_cli_command(
            command(&repo),
            &["server", "startup-probe"],
            Stdio::piped(),
            Stdio::null(),
        )
    });
    let run = |directory: &std::path::Path, arguments: &[&str]| {
        let output = run_cli_command(command(directory), arguments, Stdio::piped(), Stdio::null());
        assert!(
            output.status.success(),
            "{arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };

    // From the daemon's directory, `../feature` is this other worktree.
    let other = root.join("daemon/feature");
    git(&[
        "worktree",
        "add",
        "--quiet",
        "-b",
        "other",
        other.to_str().unwrap(),
    ]);
    let feature = root.join("work/feature");
    let created = run(
        &repo,
        &[
            "worktree",
            "create",
            "feature",
            "--path",
            "../feature",
            "--json",
        ],
    );
    assert_eq!(created["path"], serde_json::json!(feature));
    assert!(feature.join(".git").is_file());

    let listed = run(
        &root.join("work"),
        &[
            "worktree",
            "list",
            if cfg!(any(
                feature = "static-bundled-plugins",
                feature = "static-bundled-worktree-plugin"
            )) {
                "--repo"
            } else {
                "--cwd"
            },
            "repo",
            "--json",
        ],
    );
    assert_eq!(listed["worktrees"].as_array().unwrap().len(), 3, "{listed}");

    let removed = run(
        &repo,
        &["worktree", "remove", "../feature", "--yes", "--json"],
    );
    assert_eq!(removed["path"], serde_json::json!(feature));
    assert!(!feature.exists());
    assert!(other.join(".git").is_file(), "the other worktree stays");

    // So does the registration of a worktree whose directory is already gone.
    let gone = root.join("work/gone");
    run(
        &repo,
        &["worktree", "create", "gone", "--path", "../gone", "--json"],
    );
    assert!(repo.join(".git/worktrees/gone").exists());
    std::fs::remove_dir_all(&gone).unwrap();
    let removed = run(&repo, &["worktree", "remove", "../gone", "--yes", "--json"]);
    assert_eq!(removed["path"], serde_json::json!(gone));
    assert!(!repo.join(".git/worktrees/gone").exists());

    // Names without Latin letters get their own directory, and their session starts there.
    let mut paths = std::collections::BTreeSet::new();
    for name in ["修正", "設定", "---"] {
        let created = run(
            &repo,
            &["worktree", "create", "--new-session", "--json", "--", name],
        );
        let path = std::path::PathBuf::from(created["path"].as_str().unwrap());
        assert_eq!(path.parent(), Some(repo.join(".bcode/worktrees").as_path()));
        assert_eq!(created["session"]["working_directory"], created["path"]);
        assert!(paths.insert(path), "{name}: {created}");
    }
    assert!(
        !trusted.exists(),
        "no .envrc above a worktree is trusted: {}",
        std::fs::read_to_string(&trusted).unwrap_or_default()
    );

    // Setup shares the main worktree's ignored .envrc through a link.
    let envrc = repo.join(".envrc");
    let setup = repo.join("worktree.config.toml");
    std::fs::write(&envrc, "the repository's own\n").unwrap();
    std::fs::write(&setup, "symlinks = [\".envrc\"]\n").unwrap();
    let linked = run(&repo, &["worktree", "create", "linked", "--json"]);
    let linked_envrc = std::path::Path::new(linked["path"].as_str().unwrap()).join(".envrc");
    assert_eq!(std::fs::read_link(&linked_envrc).unwrap(), envrc);
    std::fs::remove_file(&setup).unwrap();

    git(&["add", ".envrc"]);
    git(&["commit", "--quiet", "-m", "environment"]);
    let own = run(&repo, &["worktree", "create", "with environment", "--json"]);
    let allowed = format!(
        "allow {}\nallow {}/.envrc\n",
        linked_envrc.display(),
        own["path"].as_str().unwrap()
    );
    assert_eq!(std::fs::read_to_string(&trusted).unwrap(), allowed);
    assert_eq!(own.get("warnings"), None);

    // A committed link to another file is not trusted, and the user is told.
    std::fs::remove_file(&envrc).unwrap();
    std::os::unix::fs::symlink(root.join(".envrc"), &envrc).unwrap();
    git(&["add", ".envrc"]);
    git(&["commit", "--quiet", "-m", "link"]);
    let elsewhere = run(&repo, &["worktree", "create", "elsewhere", "--json"]);
    assert_eq!(std::fs::read_to_string(&trusted).unwrap(), allowed);
    let warning = elsewhere["warnings"][0].as_str().unwrap();
    assert!(warning.contains("direnv allow"), "{warning}");
    // Without JSON too, beside the path on standard output.
    let plain = run_cli_command(
        command(&repo),
        &["worktree", "create", "elsewhere too"],
        Stdio::piped(),
        Stdio::null(),
    );
    assert!(plain.status.success(), "{plain:?}");
    let warning = String::from_utf8_lossy(&plain.stderr);
    assert!(warning.contains("direnv allow"), "{warning}");
    drop(daemon);
}

/// From the main checkout, a removal sees the sessions of the worktree, also those below it.
#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)] // One ordered journey; splitting it would start more daemons.
fn worktree_removal_from_the_main_checkout_sees_the_sessions_of_the_worktree() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let hold = root.path().join("hold-turn");
    std::fs::write(&hold, "").unwrap();
    for arguments in [
        &["init", "--quiet", "--initial-branch", "main"][..],
        &["commit", "--quiet", "--allow-empty", "-m", "initial"][..],
    ] {
        let output = Command::new("git")
            .args([
                "-c",
                "user.name=Bcode Test",
                "-c",
                "user.email=bcode@example.test",
            ])
            .args(arguments)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(output.status.success(), "{arguments:?}: {output:?}");
    }
    let _daemon = start_graph_test_daemon_with_setup(&root, |plugins| {
        link_fixture_plugin(plugins, "FAKE_PROVIDER", "bcode.fake-provider");
        let enabled = if cfg!(any(
            feature = "static-bundled-plugins",
            feature = "static-bundled-worktree-plugin"
        )) {
            "[\"bcode.default-agents\", \"bcode.fake-provider\", \"bcode.worktree\"]"
        } else {
            "[\"bcode.default-agents\", \"bcode.fake-provider\"]"
        };
        let config = format!(
            "[plugins]\ndefault = \"none\"\nenabled = {enabled}\n\
             [model]\nprovider_plugin_id = \"bcode.fake-provider\"\nmodel_id = \"fake-echo\"\n\
             [model.prompt_cache]\nmode = \"off\"\n\
             [model.settings]\nfake_turn_hold_file = '{}'\nfake_turn_hold_marker = \"hold\"\n",
            hold.display()
        );
        std::fs::write(root.path().join("bcode.toml"), &config).unwrap();
        std::fs::write(repo.join("bcode.toml"), &config).unwrap();
    });
    let in_repo = |arguments: &[&str]| {
        let mut command = isolated_cli(root.path());
        command
            .current_dir(&repo)
            .env("PATH", "/usr/local/bin:/usr/bin:/bin");
        run_cli_command(command, arguments, Stdio::piped(), Stdio::null())
    };
    let created = in_repo(&["worktree", "create", "feature", "--path", "../feature"]);
    assert!(created.status.success(), "{created:?}");
    let feature = root.path().join("feature");
    let below = feature.join("below");
    std::fs::create_dir(&below).unwrap();
    let session = |title: &str, directory: &std::path::Path, more: &[&str]| {
        let mut arguments = vec![
            "session",
            "create",
            title,
            "--json",
            "--cwd",
            directory.to_str().unwrap(),
        ];
        arguments.extend(more);
        graph_cli_json(root.path(), &arguments)["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let idle = session("idle one", &below, &[]);
    let elsewhere = session("elsewhere", &repo, &[]);
    let child = session("finished child", &feature, &["--parent", &elsewhere]);
    graph_cli_json(
        root.path(),
        &["send", &child, "say something", "--wait", "--json"],
    );
    let working = session("busy one", &below, &[]);
    graph_cli_json(root.path(), &["send", &working, "hold this", "--json"]);

    for force in [&[][..], &["--force"][..]] {
        let arguments = [&["worktree", "remove", "../feature", "--yes"][..], force].concat();
        let refused = in_repo(&arguments);
        assert!(!refused.status.success(), "{refused:?}");
        let message = String::from_utf8_lossy(&refused.stderr);
        assert!(message.contains("busy one"), "{message}");
        assert!(
            message.contains(&format!("bcode cancel {working}")),
            "{message}"
        );
        assert!(!message.contains("finished child"), "{message}");
        assert!(!message.contains("elsewhere"), "{message}");
        assert!(below.is_dir());
    }

    // The turn ends, and nothing is left that needs the directory.
    std::fs::remove_file(&hold).unwrap();
    graph_cli_json(
        root.path(),
        &["send", &working, "one more", "--wait", "--json"],
    );
    if cfg!(any(
        feature = "static-bundled-plugins",
        feature = "static-bundled-worktree-plugin"
    )) {
        // Without a terminal, the worktree plugin asks the daemon first and requires `--yes`
        // when idle sessions would lose their directory.
        let unconfirmed = in_repo(&["worktree", "remove", "../feature"]);
        assert!(!unconfirmed.status.success(), "{unconfirmed:?}");
        let message = String::from_utf8_lossy(&unconfirmed.stderr);
        assert!(message.contains("--yes"), "{message}");
        assert!(feature.exists());
    }
    let removed = in_repo(&["worktree", "remove", "../feature", "--yes"]);
    assert!(removed.status.success(), "{removed:?}");
    assert!(!feature.exists());
    let message = String::from_utf8_lossy(&removed.stderr);
    for lost in [&idle, &child, &working] {
        assert!(message.contains(lost.as_str()), "{message}");
    }
    assert!(!message.contains(&elsewhere), "{message}");
}

#[cfg(not(any(
    feature = "static-bundled-plugins",
    feature = "static-bundled-worktree-plugin"
)))]
#[test]
fn worktree_removal_requires_confirmation_before_daemon_access() {
    let fixture = tempfile::tempdir().expect("worktree fixture");
    let marker = fixture.path().join("keep.txt");
    std::fs::write(&marker, b"must remain").expect("marker");
    for json in [true, false] {
        let mut args = vec![
            "worktree",
            "remove",
            fixture.path().to_str().expect("fixture UTF-8"),
            "--force",
        ];
        if json {
            args.push("--json");
        }
        let output = run_cli_with_state(&args, true);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{stderr}");
        assert!(
            stderr.contains("worktree removal requires --yes"),
            "{stderr}"
        );
        assert_eq!(output.stdout, [] as [u8; 0]);
        assert!(!stderr.contains("panicked"), "{stderr}");
        assert_eq!(
            std::fs::read(&marker).expect("marker retained"),
            b"must remain"
        );
    }
}

#[test]
fn unusable_state_returns_runtime_error_without_machine_output() {
    let output = run_cli_with_state(&["session", "list", "--json"], true);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(output.stdout.is_empty(), "unexpected machine output");
    assert!(stderr.starts_with("error:"), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
}

#[test]
fn scoped_catalog_commands_report_daemon_failure_without_success_output() {
    for arguments in [
        vec!["session", "create", "named", "--cwd", "workspace", "--json"],
        vec![
            "session",
            "list",
            "--cwd",
            "workspace",
            "--with-status",
            "--json",
        ],
        vec![
            "session",
            "refresh",
            "--cwd",
            "workspace",
            "--source",
            "native",
            "--json",
        ],
        vec!["session", "refresh", "--source", "native"],
    ] {
        let output = run_cli_with_fixture(&arguments, true, Stdio::piped(), |root| {
            std::fs::create_dir(root.join("workspace")).expect("workspace fixture");
        });
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{arguments:?}: {stderr}");
        assert!(
            output.stdout.is_empty(),
            "unexpected success output: {arguments:?}"
        );
        assert!(stderr.starts_with("error:"), "{stderr}");
        assert!(!stderr.contains("panicked"), "{stderr}");
    }
}

#[test]
fn catalog_status_requires_json_before_daemon_access() {
    let output = run_cli_with_state(&["session", "list", "--with-status"], true);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert_eq!(output.stdout, [] as [u8; 0]);
    assert!(stderr.starts_with("error:"), "{stderr}");
    assert!(stderr.contains("--json"), "{stderr}");
    assert!(!stderr.contains("daemon"), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
}

#[test]
fn model_queries_report_daemon_access_failure_without_json() {
    for command in ["list", "status"] {
        let output = run_cli_with_state(&["model", command, "--json"], true);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{command}: {stderr}");
        assert!(output.stdout.is_empty(), "unexpected machine output");
        assert!(stderr.starts_with("error:"), "{stderr}");
        assert!(!stderr.contains("panicked"), "{stderr}");
    }
}

#[test]
fn server_queries_report_daemon_access_failure_without_json() {
    for arguments in [
        vec!["server", "metrics", "--json"],
        vec!["server", "metrics", "--report"],
        vec!["server", "diagnose", "--json"],
    ] {
        let output = run_cli_with_state(&arguments, true);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{arguments:?}: {stderr}");
        assert!(output.stdout.is_empty(), "unexpected machine output");
        assert!(stderr.starts_with("error:"), "{stderr}");
        assert!(!stderr.contains("panicked"), "{stderr}");
    }
}

#[test]
fn import_queries_accept_json_and_fail_without_machine_output() {
    for command in ["sources", "discover"] {
        let output = run_cli_with_state(&["session", "import", command, "--json"], true);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{command}: {stderr}");
        assert!(output.stdout.is_empty(), "unexpected machine output");
        assert!(stderr.starts_with("error:"), "{stderr}");
        assert!(!stderr.contains("panicked"), "{stderr}");
    }
}

/// A machine gets a key this way. Its own one stays, and only the same one is taken back.
#[cfg(feature = "static-bundled-plugins")]
#[test]
fn a_provider_key_from_standard_input_is_saved_and_taken_back() {
    let root = tempfile::tempdir().expect("isolated CLI directory");
    let run = |key: &str, more: &[&str]| {
        let file = root.path().join("key");
        std::fs::write(&file, key).expect("key");
        let stdin = std::fs::File::open(&file).expect("key").into();
        let mut arguments = vec!["auth", "import", "xai", "--profile", "work", "--stdin"];
        arguments.extend(more);
        let output = run_cli_at_root(root.path(), &arguments, Stdio::piped(), stdin);
        let told = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!told.contains("test-key") && !stderr.contains("test-key"));
        (output.status.success(), format!("{told}{stderr}"))
    };
    for (key, more, expected) in [
        ("test-key-one\n", &[][..], "is saved in profile work"),
        ("test-key-one", &[], "has this key already"),
        ("test-key-two", &[], "has another key, which stays"),
        ("test-key-two", &["--undo"], "does not have this key"),
        ("test-key-one", &["--undo"], "is removed from profile work"),
        ("test-key-one", &["--undo"], "does not have this key"),
        ("test-key-two", &[], "is saved in profile work"),
    ] {
        let (success, told) = run(key, more);
        assert!(success && told.contains(expected), "{expected}: {told}");
    }
    let (success, told) = run("", &[]);
    assert!(!success && told.contains("no key"), "{told}");
}

#[test]
fn state_locations_closed_pipe_returns_io_error_without_panic() {
    let (reader, writer) = std::io::pipe().expect("output pipe");
    drop(reader);
    let output = run_cli_with_output(
        &["state", "locations", "--json"],
        false,
        Stdio::from(writer),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.starts_with("error: I/O error:"), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
}

#[test]
fn state_locations_emits_one_json_document_without_diagnostics() {
    let output = run_cli(&["state", "locations", "--json"]);
    assert!(output.status.success(), "{:?}", output.stderr);
    assert!(output.stderr.is_empty(), "unexpected diagnostics");
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("one complete JSON document");
    let locations = value["locations"].as_array().expect("location array");
    assert_eq!(locations.len(), 1);
    let location = &locations[0];
    assert_eq!(location["primary"], true);
    assert_eq!(location["available"], false);
    let root = std::path::Path::new(location["root"].as_str().expect("root path"));
    assert!(root.is_absolute());
    assert!(root.ends_with("bcode-state"));
    assert_eq!(
        std::path::Path::new(location["sessions_root"].as_str().expect("sessions path")),
        root.join("sessions")
    );
}

fn auth_security_fixture(root: &std::path::Path) {
    let auth = root.join("bcode-state/auth");
    std::fs::create_dir_all(&auth).expect("auth fixture directory");
    let registry = serde_json::json!({"profiles": {"test-profile": {
        "provider_id": "xai", "owner_plugin_id": "bcode.xai",
        "backend": "sshenv", "scheme": "api_key",
        "storage_profile": "test-profile", "vault": auth.join("missing-vault"),
        "device_seal": "required"
    }}});
    std::fs::write(
        auth.join("subscriptions.json"),
        serde_json::to_vec(&registry).unwrap(),
    )
    .expect("auth metadata fixture");
}

#[test]
fn auth_security_emits_compact_status_and_handles_closed_pipe() {
    let args = ["auth", "security", "--profile", "test-profile"];
    let output = run_cli_with_fixture(&args, false, Stdio::piped(), auth_security_fixture);
    assert!(output.status.success(), "{:?}", output.stderr);
    assert_eq!(output.stderr, [] as [u8; 0]);
    let text = String::from_utf8(output.stdout).expect("security UTF-8");
    assert_eq!(text.lines().count(), 1);
    let value: serde_json::Value = serde_json::from_str(&text).expect("security JSON");
    assert_eq!(value["profile"], "test-profile");
    assert_eq!(value["vault_exists"], false);
    assert!(!text.contains("api_key"));
    let (reader, writer) = std::io::pipe().expect("output pipe");
    drop(reader);
    let output = run_cli_with_fixture(&args, false, Stdio::from(writer), auth_security_fixture);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.starts_with("error: I/O error:"), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
}

#[test]
fn auth_security_rejects_provider_and_backend_mismatches_without_json() {
    for (option, value, diagnostic) in [
        (
            "--provider",
            "other-provider",
            "does not belong to provider",
        ),
        (
            "--require-backend",
            "required-test-backend",
            "required 'required-test-backend'",
        ),
    ] {
        let output = run_cli_with_fixture(
            &[
                "auth",
                "security",
                "--profile",
                "test-profile",
                option,
                value,
            ],
            false,
            Stdio::piped(),
            auth_security_fixture,
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(output.stdout.is_empty(), "unexpected security result");
        assert!(stderr.contains(diagnostic), "{stderr}");
        assert!(!stderr.contains("panicked"), "{stderr}");
    }
}

#[test]
fn auth_security_missing_profile_fails_without_machine_output() {
    let output = run_cli(&["auth", "security", "--profile", "missing-test-profile"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(output.stdout.is_empty(), "unexpected security result");
    assert!(
        stderr.contains("not declared or registered in runtime state"),
        "{stderr}"
    );
    assert!(!stderr.contains("panicked"), "{stderr}");
}

#[test]
fn missing_interaction_payload_is_io_failure_not_interrupt() {
    let output = run_cli(&[
        "interaction",
        "respond",
        "test-exchange",
        "--payload",
        "missing-payload.json",
        "--json",
    ]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(output.stdout.is_empty(), "unexpected machine output");
    assert!(stderr.starts_with("error: I/O error:"), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
}

#[test]
fn invocation_input_process_rejects_invalid_envelopes_before_daemon_access() {
    for json in [false, true] {
        for (contents, diagnostic) in [
            (
                br#"{"schema_version":"private-sentinel"}"#.to_vec(),
                "invalid invocation input envelope",
            ),
            (b"{} {}".to_vec(), "trailing characters"),
            (
                vec![b' '; 256 * 1024 + 1],
                "interaction JSON exceeds 262144 bytes",
            ),
        ] {
            let mut arguments = vec![
                "interaction",
                "input",
                "00000000-0000-4000-8000-000000000001",
                "--payload",
                "payload.json",
            ];
            if json {
                arguments.push("--json");
            }
            let output = run_cli_with_fixture(&arguments, true, Stdio::piped(), |root| {
                std::fs::write(root.join("payload.json"), contents).unwrap();
            });
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(2), "{stderr}");
            assert_eq!(output.stdout, [] as [u8; 0]);
            assert!(stderr.contains(diagnostic), "{stderr}");
            assert!(!stderr.contains("private-sentinel"), "{stderr}");
            assert!(!stderr.contains("panicked"), "{stderr}");
        }
    }
}

#[test]
fn invocation_input_process_stdin_preserves_bounds_and_envelope_validation() {
    use std::io::{Seek as _, Write as _};
    let mut valid = br#"{
        "invocation_id":"call", "input_id":"input", "producer_id":"plugin",
        "schema":"plugin.input", "schema_version":1, "payload":"private-sentinel"
    }"#
    .to_vec();
    valid.resize(256 * 1024, b' ');
    for (contents, code, diagnostic) in [
        (valid, 1, "error:"),
        (
            vec![b' '; 256 * 1024 + 1],
            2,
            "interaction JSON exceeds 262144 bytes",
        ),
        (
            br#"{"schema_version":"private-sentinel"}"#.to_vec(),
            2,
            "invalid invocation input envelope",
        ),
    ] {
        let mut input = tempfile::tempfile().unwrap();
        input.write_all(&contents).unwrap();
        input.rewind().unwrap();
        let output = run_cli_with_stdio(
            &[
                "interaction",
                "input",
                "00000000-0000-4000-8000-000000000001",
                "--payload",
                "-",
                "--json",
            ],
            true,
            Stdio::piped(),
            Stdio::from(input),
            |_| {},
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(code), "{stderr}");
        assert_eq!(output.stdout, [] as [u8; 0]);
        assert!(stderr.contains(diagnostic), "{stderr}");
        assert!(!stderr.contains("private-sentinel"), "{stderr}");
        assert!(!stderr.contains("panicked"), "{stderr}");
    }
}

#[test]
fn invocation_input_process_reports_daemon_failure_without_acceptance() {
    for json in [false, true] {
        let mut arguments = vec![
            "interaction",
            "input",
            "00000000-0000-4000-8000-000000000001",
            "--payload",
            "payload.json",
        ];
        if json {
            arguments.push("--json");
        }
        let output = run_cli_with_fixture(&arguments, true, Stdio::piped(), |root| {
            std::fs::write(
                root.join("payload.json"),
                br#"{
                "invocation_id":"call", "input_id":"input", "producer_id":"plugin",
                "schema":"plugin.input", "schema_version":1, "payload":"private-sentinel"
            }"#,
            )
            .unwrap();
        });
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert_eq!(output.stdout, [] as [u8; 0]);
        assert!(stderr.starts_with("error:"), "{stderr}");
        assert!(
            !stderr.contains("invalid invocation input envelope"),
            "{stderr}"
        );
        assert!(!stderr.contains("private-sentinel"), "{stderr}");
        assert!(!stderr.contains("panicked"), "{stderr}");
    }
}

#[test]
fn plugin_payload_files_reject_oversize_and_invalid_utf8_before_dispatch() {
    for route in [
        vec!["plugin", "invoke", "example", "example/v1", "run"],
        vec!["plugin", "call", "example/v1", "run"],
        vec!["plugin", "publish", "example.topic"],
    ] {
        for (bytes, diagnostic) in [
            (
                vec![b'x'; 1024 * 1024 + 1],
                "plugin service payload exceeds",
            ),
            (vec![0xff], "plugin service payload must be UTF-8"),
        ] {
            let mut arguments = route.clone();
            arguments.extend(["--daemon", "--json", "--payload-file", "payload.txt"]);
            let output = run_cli_with_fixture(&arguments, true, Stdio::piped(), |root| {
                std::fs::write(root.join("payload.txt"), &bytes).unwrap();
            });
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(2), "{stderr}");
            assert_eq!(output.stdout, [] as [u8; 0]);
            assert!(stderr.contains(diagnostic), "{stderr}");
        }
    }
}

#[test]
fn plugin_payload_stdin_is_bounded_before_dispatch() {
    use std::io::{Seek as _, Write as _};
    let mut input = tempfile::tempfile().unwrap();
    input.write_all(&vec![b'x'; 1024 * 1024 + 1]).unwrap();
    input.rewind().unwrap();
    let output = run_cli_with_stdio(
        &[
            "plugin",
            "invoke",
            "example",
            "example/v1",
            "run",
            "--daemon",
            "--json",
            "--payload-file",
            "-",
        ],
        true,
        Stdio::piped(),
        Stdio::from(input),
        |_| {},
    );
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(output.stdout, [] as [u8; 0]);
    assert!(String::from_utf8_lossy(&output.stderr).contains("plugin service payload exceeds"));
}

#[test]
fn session_spawn_request_rejects_oversize_and_malformed_before_dispatch() {
    for (bytes, diagnostic) in [
        (vec![b' '; 1024 * 1024 + 1], "session spawn request exceeds"),
        (
            br#"{"version":1,"private-canary":true}"#.to_vec(),
            "invalid session spawn request",
        ),
    ] {
        let output = run_cli_with_fixture(
            &["session", "spawn", "--request", "spawn.json"],
            true,
            Stdio::piped(),
            |root| {
                std::fs::write(root.join("spawn.json"), &bytes).unwrap();
            },
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{stderr}");
        assert_eq!(output.stdout, [] as [u8; 0]);
        assert!(stderr.contains(diagnostic), "{stderr}");
        assert!(!stderr.contains("private-canary"));
    }
}

#[test]
fn session_spawn_prints_live_preparation_failure_receipt() {
    let root = tempfile::tempdir().unwrap();
    let daemon = start_graph_test_daemon(&root);
    let parent = graph_cli_json(
        root.path(),
        &["session", "create", "spawn parent", "--json"],
    );
    let child_id = bcode_session_models::SessionId::new();
    let request = bcode_session_models::SessionSpawnRequest {
        delegation: None,
        version: 99,
        creation: bcode_session_models::SessionChildCreateRequest {
            child_id,
            parent_id: serde_json::from_value(parent["id"].clone()).unwrap(),
            name: Some("not created".to_owned()),
            working_directory: root.path().canonicalize().unwrap(),
        },
        worktree_directory: None,
        input: "must not execute".to_owned(),
        admission: bcode_session_models::TurnAdmissionMetadata::default(),
        auth_profile: None,
        managed: None,
    };
    std::fs::write(
        root.path().join("spawn.json"),
        serde_json::to_vec(&request).unwrap(),
    )
    .unwrap();
    let output = run_cli_at_root(
        root.path(),
        &["session", "spawn", "--request", "spawn.json"],
        Stdio::piped(),
        Stdio::null(),
    );
    assert_eq!(output.status.code(), Some(1));
    let result: bcode_session_models::SessionSpawnResult =
        serde_json::from_slice(&output.stdout).unwrap();
    result.validate().unwrap();
    assert!(result.session.is_none());
    assert!(result.admission.is_none());
    let failure = result.failure.unwrap();
    assert_eq!(
        failure.stage,
        bcode_session_models::SessionSpawnStage::Preparation
    );
    assert_ne!(failure.code, "");
    let absent = run_cli_at_root(
        root.path(),
        &[
            "session",
            "inspect",
            &child_id.to_string(),
            "selection-changes",
            "--json",
        ],
        Stdio::piped(),
        Stdio::null(),
    );
    assert!(!absent.status.success());
    assert_eq!(absent.stdout, [] as [u8; 0]);
    for (auth_profile, worktree_directory) in [
        (Some("missing-auth-profile-reference".to_owned()), None),
        (None, Some(root.path().join("unregistered-worktree"))),
    ] {
        let mut invalid = request.clone();
        invalid.version = 1;
        invalid.creation.child_id = bcode_session_models::SessionId::new();
        invalid.auth_profile = auth_profile;
        invalid.worktree_directory = worktree_directory;
        std::fs::write(
            root.path().join("spawn.json"),
            serde_json::to_vec(&invalid).unwrap(),
        )
        .unwrap();
        let output = run_cli_at_root(
            root.path(),
            &["session", "spawn", "--request", "spawn.json"],
            Stdio::piped(),
            Stdio::null(),
        );
        assert_eq!(output.status.code(), Some(1));
        let result: bcode_session_models::SessionSpawnResult =
            serde_json::from_slice(&output.stdout).unwrap();
        result.validate().unwrap();
        assert!(result.session.is_none());
        assert!(result.admission.is_none());
        assert_eq!(
            result.failure.unwrap().stage,
            bcode_session_models::SessionSpawnStage::Preparation
        );
        let absent = run_cli_at_root(
            root.path(),
            &["session", "summary", &invalid.creation.child_id.to_string()],
            Stdio::piped(),
            Stdio::null(),
        );
        assert!(!absent.status.success());
        assert_eq!(absent.stdout, [] as [u8; 0]);
    }
    drop(daemon);
}

#[test]
fn interaction_controller_missing_exchange_reports_typed_failure() {
    let root = tempfile::tempdir().unwrap();
    let daemon = start_graph_test_daemon(&root);
    let output = run_cli_at_root(
        root.path(),
        &["interaction", "controller-open", "missing-exchange"],
        Stdio::piped(),
        Stdio::null(),
    );
    assert_eq!(output.status.code(), Some(1));
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["version"], 1);
    assert_eq!(result["error"]["code"], "not_pending");
    assert!(result["error"]["message"].is_string());
    std::fs::write(
        root.path().join("drive.json"),
        br#"{"version":1,"exchange_id":"missing-exchange","inputs":[{"type":"submit"}]}"#,
    )
    .unwrap();
    let output = run_cli_at_root(
        root.path(),
        &["interaction", "controller-drive", "--request", "drive.json"],
        Stdio::piped(),
        Stdio::null(),
    );
    assert_eq!(output.status.code(), Some(1));
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["error"]["code"], "not_pending");
    drop(daemon);
}

#[test]
fn controller_drive_process_enforces_bounds_and_typed_envelope() {
    for (bytes, diagnostic) in [
        (vec![b' '; 256 * 1024 + 1], "interaction JSON exceeds"),
        (
            br#"{"private-canary":true}"#.to_vec(),
            "invalid interaction controller drive request",
        ),
    ] {
        let output = run_cli_with_fixture(
            &[
                "interaction",
                "controller-drive",
                "--request",
                "controller.json",
            ],
            true,
            Stdio::piped(),
            |root| {
                std::fs::write(root.join("controller.json"), &bytes).unwrap();
            },
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{stderr}");
        assert_eq!(output.stdout, [] as [u8; 0]);
        assert!(stderr.contains(diagnostic), "{stderr}");
        assert!(!stderr.contains("private-canary"));
    }
}

#[test]
#[allow(clippy::too_many_lines)] // One ordered journey; splitting it would hide the sequence.
fn session_spawn_live_child_retry_and_changed_request_conflict() {
    let root = tempfile::tempdir().unwrap();
    let daemon = start_graph_test_daemon_with_setup(&root, |_| {
        link_fixture_plugin(
            &root.path().join("config/bcode/plugins"),
            "FAKE_PROVIDER",
            "bcode.fake-provider",
        );
        std::fs::write(root.path().join("bcode.toml"), "[plugins]\ndefault = \"none\"\nenabled = [\"bcode.default-agents\", \"bcode.fake-provider\"]\n[model]\nprovider_plugin_id = \"bcode.fake-provider\"\nmodel_id = \"fake-echo\"\n[model.prompt_cache]\nmode = \"off\"\n").unwrap();
    });
    let parent = graph_cli_json(
        root.path(),
        &["session", "create", "spawn parent", "--json"],
    );
    let child_id = bcode_session_models::SessionId::new();
    let mut request = bcode_session_models::SessionSpawnRequest {
        delegation: None,
        version: 1,
        creation: bcode_session_models::SessionChildCreateRequest {
            child_id,
            parent_id: serde_json::from_value(parent["id"].clone()).unwrap(),
            name: Some("spawned child".to_owned()),
            working_directory: root.path().canonicalize().unwrap(),
        },
        worktree_directory: None,
        input: "offline spawn parity 🦀".to_owned(),
        admission: bcode_session_models::TurnAdmissionMetadata::default(),
        auth_profile: None,
        managed: None,
    };
    let args = ["session", "spawn", "--request", "spawn.json"];
    std::fs::write(
        root.path().join("spawn.json"),
        serde_json::to_vec(&request).unwrap(),
    )
    .unwrap();
    let first = graph_cli_json(root.path(), &args);
    let result: bcode_session_models::SessionSpawnResult = serde_json::from_value(first).unwrap();
    result.validate().unwrap();
    assert!(result.failure.is_none());
    let session = result.session.unwrap();
    assert_eq!(session.id, child_id);
    assert_eq!(session.parent_id, Some(request.creation.parent_id));
    let receipt = match result.admission.unwrap() {
        bcode_session_models::TurnAdmission::Accepted(receipt) => receipt,
        other => panic!("first spawn was not admitted: {other:?}"),
    };
    let retried: bcode_session_models::SessionSpawnResult =
        serde_json::from_value(graph_cli_json(root.path(), &args)).unwrap();
    assert!(retried.failure.is_none());
    let retry_receipt = match retried.admission.unwrap() {
        bcode_session_models::TurnAdmission::Existing(receipt) => receipt,
        other => panic!("identical retry was not existing: {other:?}"),
    };
    assert_eq!(receipt, retry_receipt);
    request.input = "changed immutable spawn input".to_owned();
    std::fs::write(
        root.path().join("spawn.json"),
        serde_json::to_vec(&request).unwrap(),
    )
    .unwrap();
    let conflict = run_cli_at_root(root.path(), &args, Stdio::piped(), Stdio::null());
    assert_eq!(conflict.status.code(), Some(1));
    let conflict: bcode_session_models::SessionSpawnResult =
        serde_json::from_slice(&conflict.stdout).unwrap();
    conflict.validate().unwrap();
    assert!(conflict.failure.is_some());
    assert!(conflict.admission.is_none());
    let history = graph_cli_json(
        root.path(),
        &[
            "session",
            "history",
            &child_id.to_string(),
            "--limit",
            "100",
            "--json",
        ],
    );
    let history: bcode_session_models::SessionHistoryPage =
        serde_json::from_value(history).expect("typed canonical child history");
    assert_eq!(history.session_id, child_id);
    assert!(
        !history.has_more,
        "fixture admission history must fit this page"
    );
    assert_eq!(
        history.compatibility_issues,
        [] as [bcode_session_models::SessionEventCompatibilityIssue; 0]
    );
    assert!(
        history.events.iter().all(|event| !matches!(
            event.kind,
            bcode_session_models::SessionEventKind::UserMessage { .. }
        )),
        "queued spawn must not also append a legacy user-message admission"
    );
    let messages: Vec<_> = history
        .events
        .iter()
        .filter_map(|event| match &event.kind {
            bcode_session_models::SessionEventKind::SubmissionAccepted { submission } => Some((
                event.sequence,
                submission.text.as_str(),
                submission.target.turn_id(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        messages.len(),
        1,
        "retry or changed request duplicated admission"
    );
    assert_eq!(messages[0].0, receipt.accepted_event_sequence);
    assert_eq!(messages[0].1, "offline spawn parity 🦀");
    assert_eq!(messages[0].2, &receipt.turn_id);
    drop(daemon);
}

#[test]
fn session_summary_reads_canonical_metadata_without_attachment() {
    let root = tempfile::tempdir().unwrap();
    let daemon = start_graph_test_daemon(&root);
    let created = graph_cli_json(root.path(), &["session", "create", "summary 🦀", "--json"]);
    let id = created["id"].as_str().unwrap();
    let summary = graph_cli_json(root.path(), &["session", "summary", id]);
    assert_eq!(summary, created);
    graph_cli_json(
        root.path(),
        &["session", "rename", id, "canonical rename", "--json"],
    );
    let summary = graph_cli_json(root.path(), &["session", "summary", id]);
    assert_eq!(summary["explicit_name"], "canonical rename");
    assert_eq!(summary["id"], id);
    let missing = bcode_session_models::SessionId::new().to_string();
    let output = run_cli_at_root(
        root.path(),
        &["session", "summary", &missing],
        Stdio::piped(),
        Stdio::null(),
    );
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stdout, [] as [u8; 0]);
    drop(daemon);
}

#[test]
fn controller_drive_process_rejects_unbounded_or_nonsemantic_batches() {
    for request in [
        serde_json::json!({"version":1,"exchange_id":"id","inputs":[]}),
        serde_json::json!({"version":2,"exchange_id":"id","inputs":[{"type":"submit"}]}),
        serde_json::json!({"version":1,"exchange_id":"id","inputs":vec![serde_json::json!({"type":"tick"});129]}),
        serde_json::json!({"version":1,"exchange_id":"id","inputs":[{"type":"unknown-private-canary"}]}),
    ] {
        let output = run_cli_with_fixture(
            &["interaction", "controller-drive", "--request", "drive.json"],
            true,
            Stdio::piped(),
            |root| {
                std::fs::write(
                    root.join("drive.json"),
                    serde_json::to_vec(&request).unwrap(),
                )
                .unwrap();
            },
        );
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(output.stdout, [] as [u8; 0]);
        assert!(!String::from_utf8_lossy(&output.stderr).contains("unknown-private-canary"));
    }
}

#[test]
#[allow(clippy::too_many_lines)] // One ordered journey; splitting it would hide the sequence.
fn controller_drive_live_question_consumes_canonical_answer() {
    use std::io::BufRead as _;
    let root = tempfile::tempdir().unwrap();
    let daemon = start_graph_test_daemon_with_setup(&root, |_| {
        for (fixture, plugin_id) in [
            ("FAKE_PROVIDER", "bcode.fake-provider"),
            ("QUESTION", "bcode.question"),
        ] {
            link_fixture_plugin(
                &root.path().join("config/bcode/plugins"),
                fixture,
                plugin_id,
            );
        }
        std::fs::write(root.path().join("bcode.toml"), "[plugins]\ndefault = \"none\"\nenabled = [\"bcode.default-agents\", \"bcode.fake-provider\", \"bcode.question\"]\n[model]\nprovider_plugin_id = \"bcode.fake-provider\"\nmodel_id = \"fake-echo\"\n[model.prompt_cache]\nmode = \"off\"\n").unwrap();
    });
    let session = graph_cli_json(
        root.path(),
        &["session", "create", "controller consumer", "--json"],
    );
    let id = session["id"].as_str().unwrap();
    let mut watcher = ForegroundDaemon::new(
        isolated_cli(root.path())
            .args([
                "session",
                "watch",
                id,
                "--interaction-controller-version",
                "1",
                "--json",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(root.path().join("watch.log")).unwrap())
            .spawn()
            .unwrap(),
    );
    let pipe = watcher.0.stdout.take().unwrap();
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    // How many events the watcher has written: the session's own progress.
    let events = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let observed = std::sync::Arc::clone(&events);
    let reader = std::thread::spawn(move || {
        let mut pipe = std::io::BufReader::new(pipe);
        let mut first = String::new();
        if pipe.read_line(&mut first).is_ok() {
            let _ = sender.send(first);
        }
        // Only readiness is retained. Count later events without accumulating an
        // unbounded test-owned event queue or blocking the daemon's writer.
        let mut event = Vec::new();
        while pipe
            .read_until(b'\n', &mut event)
            .is_ok_and(|read| read > 0)
        {
            observed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            event.clear();
        }
    });
    let watch_log = root.path().join("watch.log");
    let daemon_log = root.path().join("daemon.log");
    let mut progress = ProgressWatch::new();
    let first = loop {
        match receiver.recv_timeout(Duration::from_millis(50)) {
            Ok(first) => break first,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => panic!(
                "semantic watcher closed before its ready snapshot: {:?}; {}",
                watcher.0.try_wait(),
                std::fs::read_to_string(&watch_log).unwrap_or_default()
            ),
        }
        // Nothing else talks to the daemon meanwhile: its and the watcher's CPU
        // time are their progress towards the snapshot.
        assert!(
            !progress.stalled(|| {
                let mut readings = long_running_cpu_readings();
                readings.push(file_len_reading(&watch_log));
                readings
            }),
            "semantic watcher hung before its ready snapshot: no progress for {STALL_WINDOW:?}"
        );
    };
    let first: serde_json::Value = serde_json::from_str(&first).unwrap();
    assert_eq!(first["type"], "snapshot");
    let prompt = r#"tool-call question {"wait":true,"questions":[{"header":"Pick","question":"Pick one","required":true,"custom":false,"control":"radio","selection_mode":"single","options":[{"label":"One","value":"one","description":"First"},{"label":"Two","value":"two","description":"Second"}]}]}"#;
    graph_cli_json(
        root.path(),
        &[
            "send",
            id,
            prompt,
            "--json",
            "--dangerously-bypass-all-permissions",
        ],
    );
    // The turn progresses through session events; this test's polls are not
    // progress (they keep the daemon busy), so only events and logs count.
    let mut progress = ProgressWatch::new();
    let exchange = loop {
        let pending = graph_cli_json(
            root.path(),
            &["interaction", "list", "--session-id", id, "--json"],
        );
        if let Some(exchange) = pending.as_array().unwrap().first() {
            break exchange.clone();
        }
        assert!(
            !progress.stalled(|| vec![
                Some(
                    events
                        .load(std::sync::atomic::Ordering::Relaxed)
                        .to_string()
                ),
                file_len_reading(&daemon_log),
                file_len_reading(&watch_log),
            ]),
            "question exchange never became pending: the turn made no progress for {STALL_WINDOW:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let exchange_id = exchange["request"]["exchange_id"].as_str().unwrap();
    std::fs::write(
        root.path().join("drive.json"),
        serde_json::to_vec(&serde_json::json!({
            "version":1,"exchange_id":exchange_id,"inputs":[
                {"type":"activate","control_id":"question-0.option-1"}, {"type":"submit"}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let output = run_cli_at_root(
        root.path(),
        &["interaction", "controller-drive", "--request", "drive.json"],
        Stdio::piped(),
        Stdio::null(),
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let snapshots: Vec<serde_json::Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(snapshots.len(), 3);
    assert!(
        snapshots
            .windows(2)
            .all(|pair| pair[1]["revision"].as_u64().unwrap()
                > pair[0]["revision"].as_u64().unwrap())
    );
    assert_eq!(snapshots[2]["output"]["type"], "submitted");
    assert_eq!(snapshots[2]["output"]["payload"]["status"], "answered");
    assert_eq!(
        snapshots[2]["output"]["payload"]["questions"][0]["selected"],
        serde_json::json!(["two"])
    );
    let pending = graph_cli_json(
        root.path(),
        &["interaction", "list", "--session-id", id, "--json"],
    );
    assert!(
        pending.as_array().unwrap().is_empty(),
        "canonical resolution was not consumed"
    );
    drop(watcher);
    drop(receiver);
    reader.join().unwrap();
    drop(daemon);
}

#[test]
fn unapplied_permission_resolution_prints_false_and_exits_nonzero() {
    let root = tempfile::tempdir().unwrap();
    let daemon = start_graph_test_daemon(&root);
    for decision in ["approve", "deny"] {
        let output = run_cli_at_root(
            root.path(),
            &["permission", decision, "missing-permission", "--json"],
            Stdio::piped(),
            Stdio::null(),
        );
        assert_eq!(output.status.code(), Some(1));
        let receipt: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(receipt, serde_json::json!({"resolved":false}));
    }
    drop(daemon);
}

#[test]
fn artifact_range_process_enforces_bounds_before_daemon_access() {
    for length in ["0", "1048577", "4294967295"] {
        let output = run_cli_with_state(
            &[
                "session",
                "artifact-range",
                "00000000-0000-4000-8000-000000000001",
                "artifact",
                "reference",
                "--length",
                length,
            ],
            true,
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{stderr}");
        assert_eq!(output.stdout, [] as [u8; 0]);
        assert!(stderr.contains("invalid value"), "{stderr}");
        assert!(!stderr.contains("panicked"), "{stderr}");
    }
    for length in ["1", "1048576"] {
        let output = run_cli_with_state(
            &[
                "session",
                "artifact-range",
                "00000000-0000-4000-8000-000000000001",
                "artifact",
                "reference",
                "--offset",
                "18446744073709551615",
                "--length",
                length,
            ],
            true,
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert_eq!(output.stdout, [] as [u8; 0]);
        assert!(!stderr.contains("panicked"), "{stderr}");
    }
}

#[test]
fn invalid_interaction_files_fail_before_daemon_access() {
    for (contents, diagnostic) in [
        (b"{invalid".to_vec(), "key must be a string"),
        (b"{} {}".to_vec(), "trailing characters"),
        (vec![b'\"', 0xff, b'\"'], "invalid unicode code point"),
        (
            vec![b' '; 256 * 1024 + 1],
            "interaction JSON exceeds 262144 bytes",
        ),
    ] {
        let output = run_cli_with_fixture(
            &[
                "interaction",
                "respond",
                "test-exchange",
                "--payload",
                "payload.json",
                "--json",
            ],
            true,
            Stdio::piped(),
            |root| std::fs::write(root.join("payload.json"), contents).expect("payload fixture"),
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{stderr}");
        assert!(output.stdout.is_empty(), "unexpected machine output");
        assert!(stderr.contains(diagnostic), "{stderr}");
        assert!(!stderr.contains("panicked"), "{stderr}");
    }
}

#[test]
fn exact_limit_interaction_json_reaches_daemon_access() {
    let mut contents = b"{}".to_vec();
    contents.resize(256 * 1024, b' ');
    let output = run_cli_with_fixture(
        &[
            "interaction",
            "respond",
            "test-exchange",
            "--payload",
            "payload.json",
            "--json",
        ],
        true,
        Stdio::piped(),
        |root| std::fs::write(root.join("payload.json"), contents).expect("payload fixture"),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert_eq!(output.stdout, [] as [u8; 0]);
    assert!(stderr.starts_with("error:"), "{stderr}");
    assert!(!stderr.contains("interaction JSON exceeds"), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
}

#[test]
fn interaction_stdin_enforces_the_same_byte_limit_as_files() {
    use std::io::{Seek as _, Write as _};
    for (size, code) in [(256 * 1024, 1), (256 * 1024 + 1, 2)] {
        let mut contents = b"{}".to_vec();
        contents.resize(size, b' ');
        let mut input = tempfile::tempfile().expect("stdin fixture");
        input.write_all(&contents).expect("write stdin");
        input.rewind().expect("rewind stdin");
        let output = run_cli_with_stdio(
            &[
                "interaction",
                "respond",
                "test-exchange",
                "--payload",
                "-",
                "--json",
            ],
            true,
            Stdio::piped(),
            Stdio::from(input),
            |_| {},
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(code), "{stderr}");
        assert_eq!(output.stdout, [] as [u8; 0]);
        assert_eq!(
            stderr.contains("interaction JSON exceeds 262144 bytes"),
            code == 2,
            "{stderr}"
        );
        assert!(!stderr.contains("panicked"), "{stderr}");
    }
}

#[test]
fn malformed_interaction_stdin_fails_before_daemon_access_without_payload_disclosure() {
    use std::io::{Seek as _, Write as _};
    let sentinel = "private-interaction-value";
    for (contents, diagnostic) in [
        (
            format!("{{\"secret\":\"{sentinel}\"}} {{}}").into_bytes(),
            "trailing characters",
        ),
        (
            format!("{{\"secret\":\"{sentinel}\",invalid}}").into_bytes(),
            "key must be a string",
        ),
        (
            [
                format!("{{\"secret\":\"{sentinel}").into_bytes(),
                vec![0xff, b'\"', b'}'],
            ]
            .concat(),
            "invalid unicode code point",
        ),
    ] {
        let mut input = tempfile::tempfile().expect("stdin fixture");
        input.write_all(&contents).expect("write stdin");
        input.rewind().expect("rewind stdin");
        let output = run_cli_with_stdio(
            &[
                "interaction",
                "respond",
                "test-exchange",
                "--payload",
                "-",
                "--json",
            ],
            true,
            Stdio::piped(),
            Stdio::from(input),
            |_| {},
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{stderr}");
        assert!(output.stdout.is_empty(), "unexpected machine output");
        assert!(stderr.contains(diagnostic), "{stderr}");
        assert!(!stderr.contains(sentinel), "payload leaked: {stderr}");
        assert!(!stderr.contains("panicked"), "{stderr}");
    }
}

#[test]
fn empty_interaction_stdin_is_json_usage_failure() {
    assert_usage_error(
        &[
            "interaction",
            "respond",
            "test-exchange",
            "--payload",
            "-",
            "--json",
        ],
        "EOF while parsing a value",
    );
}

#[test]
fn empty_plugin_commands_handle_closed_stdout_without_panicking() {
    for (command, json) in ["list", "services", "check"]
        .into_iter()
        .flat_map(|command| [false, true].map(|json| (command, json)))
    {
        let mut arguments = vec!["plugin", command, "--root", "empty-plugins"];
        if json {
            arguments.push("--json");
        }
        let setup = |root: &std::path::Path| {
            std::fs::create_dir(root.join("empty-plugins")).expect("empty plugin root");
        };
        let output = run_cli_with_fixture(&arguments, false, Stdio::piped(), setup);
        assert!(output.status.success(), "{:?}", output.stderr);
        assert_eq!(output.stderr, [] as [u8; 0]);
        assert_eq!(
            output.stdout,
            if json {
                "[]\n"
            } else if command == "services" {
                "no plugin services discovered\n"
            } else {
                "no plugins discovered\n"
            }
            .as_bytes()
        );
        let (reader, writer) = std::io::pipe().expect("output pipe");
        drop(reader);
        let output = run_cli_with_fixture(&arguments, false, Stdio::from(writer), setup);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.starts_with("error: I/O error:"), "{stderr}");
        assert!(!stderr.contains("panicked"), "{stderr}");
    }
}

const DISCOVERY_FIXTURE_DECLARATION: &str = r#"
id = "test.discovery"
name = "Discovery Fixture"
version = "0.0.1"
[[services]]
class = "service"
interface_id = "test.named/v1"
name = "Named Service"
description = "Service metadata"
[[services]]
class = "service"
interface_id = "test.unnamed/v1"
[runtime]
type = "native"
abi_version = 5
library = "not-a-library.dylib"
"#;

const DISCOVERY_FIXTURE_LIBRARY: &str = "not-a-library.dylib";

fn plugin_discovery_fixture(root: &std::path::Path) {
    plugin_discovery_fixture_with(root, DISCOVERY_FIXTURE_DECLARATION);
}

/// Install `declaration` under `test-plugins` as BMUX's packager lays out an
/// installed backend, with a library file that is no loadable library. The receipt's
/// observed descriptor version and capabilities come from a real packaged fixture;
/// its embedded metadata names this declaration.
fn plugin_discovery_fixture_with(root: &std::path::Path, declaration: &str) {
    std::fs::write(
        root.join("bcode.toml"),
        "[plugins]\nenabled = [\"test.discovery\"]\n",
    )
    .unwrap();
    install_discovery_artifact(root, declaration, "backend", '0');
}

/// Install `declaration` as an artifact of `component` whose library digest repeats `digit`.
fn install_discovery_artifact(
    root: &std::path::Path,
    declaration: &str,
    component: &str,
    digit: char,
) {
    let digest = digit.to_string().repeat(64);
    let directory = root.join(format!(
        "test-plugins/test.discovery/{component}/{digest}-{}",
        sha256_hex(declaration.as_bytes())
    ));
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("plugin.toml"), declaration).unwrap();
    std::fs::write(directory.join(DISCOVERY_FIXTURE_LIBRARY), b"not a library").unwrap();
    let receipt = serde_json::json!({
        "schema_version": 1,
        "plugin_id": "test.discovery",
        "component": component,
        "artifact_id": "discovery-fixture",
        "sha256": digest,
        "declaration_sha256": sha256_hex(declaration.as_bytes()),
        "library": DISCOVERY_FIXTURE_LIBRARY,
        "declaration": "plugin.toml",
        "shared_descriptor": {
            "version": packaged_descriptor()["version"],
            "capabilities": packaged_descriptor()["capabilities"],
            "metadata": {
                "plugin_id": "test.discovery",
                "version": "0.0.1",
                "roles": [component],
                "required_capabilities": [],
                "manifest_toml": declaration,
            },
        },
    });
    std::fs::write(directory.join("artifact.json"), receipt.to_string()).unwrap();
}

/// The descriptor (`version`, `capabilities`) BMUX's packager recorded for a real
/// packaged backend fixture.
fn packaged_descriptor() -> serde_json::Value {
    let root =
        fixture_plugin_root("BCODE_METRICS_BACKEND_PLUGIN_ROOT").join("bcode.metrics/backend");
    let artifact = std::fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.join("artifact.json").is_file())
        .expect("installed metrics fixture");
    let receipt: serde_json::Value =
        serde_json::from_slice(&std::fs::read(artifact.join("artifact.json")).unwrap()).unwrap();
    receipt["shared_descriptor"].clone()
}

/// The discovery fixture's artifact directory, relative to the fixture root.
fn discovery_artifact_dir(declaration: &str) -> String {
    format!(
        "test-plugins/test.discovery/backend/{}-{}",
        "0".repeat(64),
        sha256_hex(declaration.as_bytes())
    )
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    use std::fmt::Write as _;
    sha2::Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

#[test]
fn plugin_list_exposes_manifest_identity_without_loading_native_code() {
    let manifest_path = format!(
        "{}/plugin.toml",
        discovery_artifact_dir(DISCOVERY_FIXTURE_DECLARATION)
    );
    for json in [false, true] {
        let mut args = vec!["plugin", "list", "--root", "test-plugins"];
        if json {
            args.push("--json");
        }
        let output = run_cli_with_fixture(&args, false, Stdio::piped(), plugin_discovery_fixture);
        assert!(output.status.success(), "{:?}", output.stderr);
        assert_eq!(output.stderr, [] as [u8; 0]);
        if json {
            let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(
                value,
                serde_json::json!([{
                    "plugin_id": "test.discovery", "version": "0.0.1",
                    "name": "Discovery Fixture", "manifest_path": manifest_path
                }])
            );
        } else {
            assert_eq!(
                String::from_utf8(output.stdout).unwrap(),
                format!("test.discovery\t0.0.1\tDiscovery Fixture\t{manifest_path}\n")
            );
        }
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let output =
            run_cli_with_fixture(&args, false, Stdio::from(writer), plugin_discovery_fixture);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.starts_with("error: I/O error:"), "{stderr}");
        assert!(!stderr.contains("panicked"), "{stderr}");
    }
}

#[test]
fn plugin_services_exposes_manifest_metadata_without_loading_native_code() {
    let setup = plugin_discovery_fixture;
    for json in [false, true] {
        let mut args = vec!["plugin", "services", "--root", "test-plugins"];
        if json {
            args.push("--json");
        }
        let output = run_cli_with_fixture(&args, false, Stdio::piped(), setup);
        assert!(output.status.success(), "{:?}", output.stderr);
        assert_eq!(output.stderr, [] as [u8; 0]);
        if json {
            let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(
                value,
                serde_json::json!([
                    {"plugin_id": "test.discovery", "interface_id": "test.named/v1", "name": "Named Service", "description": "Service metadata"},
                    {"plugin_id": "test.discovery", "interface_id": "test.unnamed/v1", "name": null, "description": null}
                ])
            );
        } else {
            assert_eq!(output.stdout, b"test.named/v1\ttest.discovery\tNamed Service\ntest.unnamed/v1\ttest.discovery\t<unnamed>\n");
        }
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let output = run_cli_with_fixture(&args, false, Stdio::from(writer), setup);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.starts_with("error: I/O error:"), "{stderr}");
        assert!(!stderr.contains("panicked"), "{stderr}");
    }
}

#[test]
fn disabled_plugin_with_unloadable_library_does_not_break_local_operations() {
    for command in ["list", "services", "check", "publish"] {
        let mut args = vec!["plugin", command, "--root", "test-plugins", "--json"];
        if command == "publish" {
            args.push("test.topic");
        }
        let output = run_cli_with_fixture(&args, false, Stdio::piped(), |root| {
            plugin_discovery_fixture(root);
            std::fs::write(
                root.join("bcode.toml"),
                "[plugins]\nenabled = [\"test.discovery\"]\ndisabled = [\"test.discovery\"]\n",
            )
            .unwrap();
        });
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{args:?}: {stderr}");
        assert!(output.stderr.is_empty(), "{stderr}");
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            value,
            if command == "publish" {
                serde_json::json!({"delivered": 0})
            } else {
                serde_json::json!([])
            }
        );
    }
}

#[test]
fn disabled_plugin_cannot_be_invoked_by_id_or_interface() {
    for operation in [
        vec!["invoke", "test.discovery", "test.named/v1", "run"],
        vec!["call", "test.named/v1", "run"],
    ] {
        for json in [false, true] {
            let mut args = vec!["plugin"];
            args.extend(operation.iter().copied());
            args.extend(["--root", "test-plugins"]);
            if json {
                args.push("--json");
            }
            let output = run_cli_with_fixture(&args, false, Stdio::piped(), |root| {
                plugin_discovery_fixture(root);
                std::fs::write(
                    root.join("bcode.toml"),
                    "[plugins]\nenabled = [\"test.discovery\"]\ndisabled = [\"test.discovery\"]\n",
                )
                .unwrap();
            });
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
            assert!(
                output.stdout.is_empty(),
                "unexpected success output: {args:?}"
            );
            let expected = if operation[0] == "invoke" {
                "error: plugin error: plugin is not loaded: test.discovery\n"
            } else {
                "error: plugin error: no loaded plugin declares service interface 'test.named/v1'\n"
            };
            assert_eq!(stderr, expected, "{args:?}");
        }
    }
}

#[test]
fn plugin_execution_rejects_unloadable_native_library_without_success_output() {
    for operation in [
        vec!["invoke", "test.discovery", "test.named/v1", "run"],
        vec!["call", "test.named/v1", "run"],
        vec!["publish", "test.topic"],
    ] {
        for json in [false, true] {
            let mut args = vec!["plugin"];
            args.extend(operation.iter().copied());
            args.extend(["--root", "test-plugins"]);
            if json {
                args.push("--json");
            }
            let output =
                run_cli_with_fixture(&args, false, Stdio::piped(), plugin_discovery_fixture);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
            assert!(
                output.stdout.is_empty(),
                "unexpected success output: {args:?}"
            );
            assert!(
                stderr.starts_with("error: plugin error: failed to load native library"),
                "{args:?}: {stderr}"
            );
            assert!(stderr.contains(DISCOVERY_FIXTURE_LIBRARY), "{stderr}");
            assert!(!stderr.contains("panicked"), "{stderr}");
        }
    }
}

/// Run `plugin check` for a fixture whose one backend fails, and return why it does.
fn failure_of_the_checked_backend(json: bool, setup: fn(&std::path::Path)) -> String {
    let mut args = vec!["plugin", "check", "--root", "test-plugins"];
    if json {
        args.push("--json");
    }
    let output = run_cli_with_fixture(&args, false, Stdio::piped(), setup);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "{stdout}");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "error: the plugin check found 1 problem(s); its output names them\n"
    );
    if json {
        let rows: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 1, "{rows}");
        assert_eq!(rows[0]["plugin_id"], "test.discovery");
        assert_eq!(rows[0]["status"], "failed");
        rows[0]["message"].as_str().unwrap().to_owned()
    } else {
        stdout
            .strip_prefix("test.discovery\tFAILED\t")
            .unwrap_or_else(|| panic!("{stdout}"))
            .to_owned()
    }
}

#[test]
fn plugin_check_reports_an_unloadable_native_library() {
    for json in [false, true] {
        let failure = failure_of_the_checked_backend(json, plugin_discovery_fixture);
        assert!(
            failure.starts_with("failed to load native library"),
            "{failure}"
        );
        assert!(failure.contains(DISCOVERY_FIXTURE_LIBRARY), "{failure}");
    }
}

#[test]
fn plugin_check_rejects_future_abi_before_native_loading() {
    for json in [false, true] {
        let failure = failure_of_the_checked_backend(json, |root| {
            plugin_discovery_fixture_with(
                root,
                &DISCOVERY_FIXTURE_DECLARATION.replace("abi_version = 5", "abi_version = 65535"),
            );
        });
        assert!(
            failure.contains("uses unsupported ABI version 65535"),
            "{failure}"
        );
        assert!(
            !failure.contains("failed to load native library"),
            "{failure}"
        );
    }
}

/// From `root`, whose daemon runs the worktree plugin, list the worktrees of another workspace.
fn assert_plugin_command_runs_in_the_given_workspace(root: &std::path::Path) {
    let other = tempfile::tempdir().unwrap();
    let other = other.path().canonicalize().unwrap();
    // A branch is listed by its name once it has a commit.
    for arguments in [
        "init --quiet --initial-branch other-workspace",
        "-c user.name=test -c user.email=test@example.com -c commit.gpgsign=false commit --quiet --allow-empty --message first",
    ] {
        let git = Command::new("git")
            .args(arguments.split(' '))
            .current_dir(&other)
            .status()
            .unwrap();
        assert!(git.success());
    }
    let run_with = |directory: &std::path::Path, config: Option<&str>, options: &[&str]| {
        std::fs::write(
            root.join("other.json"),
            serde_json::to_vec(&serde_json::json!({
                "command_id": "command.work-tree.list",
                "context": { "working_directory": directory },
            }))
            .unwrap(),
        )
        .unwrap();
        let command = [
            "plugin",
            "command",
            "bcode.worktree",
            "command.work-tree.list",
            "--request",
            "other.json",
        ];
        let mut cli = isolated_cli(root);
        if let Some(config) = config {
            cli.env("BCODE_CONFIG", config);
        }
        run_cli_command(
            cli,
            &[options, &command[..]].concat(),
            Stdio::piped(),
            Stdio::null(),
        )
    };
    let run = |directory: &std::path::Path| run_with(directory, None, &[]);
    // The command uses that workspace's configuration; the same one keeps the daemon in place.
    std::fs::copy(root.join("bcode.toml"), other.join("bcode.toml")).unwrap();
    let output = run(&other);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout} {stderr}");
    assert!(stdout.contains("other-workspace"), "{stdout}");

    // A relative configuration file is the one where the command was typed, not its namesake in
    // the other workspace.
    std::fs::copy(root.join("bcode.toml"), root.join("named.toml")).unwrap();
    std::fs::write(other.join("named.toml"), "not = [valid").unwrap();
    for output in [
        run_with(&other, None, &["--config-only", "named.toml"]),
        run_with(&other, Some("named.toml"), &[]),
    ] {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout} {stderr}");
        assert!(stdout.contains("other-workspace"), "{stdout}");
    }

    let missing = other.join("missing");
    let output = run(&missing);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert_eq!(output.stdout, [] as [u8; 0]);
    assert!(stderr.contains("the command did not run"), "{stderr}");
    assert!(stderr.contains(&missing.display().to_string()), "{stderr}");
}

#[test]
#[allow(clippy::too_many_lines)] // One ordered journey; splitting it would hide the sequence.
fn plugin_command_consumes_live_worktree_append_effect() {
    let root = tempfile::tempdir().unwrap();
    let git = Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(root.path())
        .status()
        .unwrap();
    assert!(git.success());
    let plugins = root.path().join("config/bcode/plugins");
    link_fixture_plugin(&plugins, "WORKTREE", "bcode.worktree");
    // Contextual command admission needs the default agents.
    link_fixture_plugin(&plugins, "DEFAULT_AGENTS", "bcode.default-agents");
    std::fs::write(
        root.path().join("bcode.toml"),
        "[plugins]\ndefault = \"none\"\nenabled = [\"bcode.worktree\", \"bcode.default-agents\"]\n",
    )
    .unwrap();
    let log_path = root.path().join("daemon.log");
    let mut daemon = ForegroundDaemon::new(
        isolated_cli(root.path())
            .args(["server", "run"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log_path).unwrap())
            .spawn()
            .unwrap(),
    );
    // Probe without autostart (see `start_graph_test_daemon_with_setup`).
    daemon.wait_until_ready(&log_path, || {
        run_cli_at_root(
            root.path(),
            &["server", "startup-probe"],
            Stdio::piped(),
            Stdio::null(),
        )
    });
    let directory = root.path().canonicalize().unwrap();
    let request = |command_id: &str, args: serde_json::Value| {
        serde_json::json!({
            "command_id": command_id, "args": args,
            "context": { "session_id": null, "working_directory": directory },
        })
    };
    std::fs::write(
        root.path().join("command.json"),
        serde_json::to_vec(&request("command.work-tree.list", serde_json::json!({}))).unwrap(),
    )
    .unwrap();
    let output = run_cli_at_root(
        root.path(),
        &[
            "plugin",
            "command",
            "bcode.worktree",
            "command.work-tree.list",
            "--request",
            "command.json",
        ],
        Stdio::piped(),
        Stdio::null(),
    );
    let result: serde_json::Value =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "command result decode: {error}; stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
    assert!(
        output.status.success(),
        "command status={} structured_result={result} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(result["outcome"]["status"], "completed", "{result}");
    assert_eq!(result["outcome"]["result"]["success"], true);
    assert_eq!(result["effect_outcomes"][0]["status"], "emitted");
    assert_eq!(result["effect_outcomes"][0]["kind"], "transcript_text");
    assert_eq!(result["effect_outcomes"][0]["format"], "markdown");
    assert!(
        result["effect_outcomes"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Worktrees for")
    );
    assert_eq!(
        result["effect_outcomes"][0]["text"],
        result["outcome"]["result"]["effects"][0]["text"]
    );
    assert_plugin_command_runs_in_the_given_workspace(root.path());
    // Native presentation is unsupported, but opaque plugin semantic options remain
    // available for renderer-neutral inspection with exact owner and surface identity.
    std::fs::write(
        root.path().join("command.json"),
        serde_json::to_vec(&request(
            "command.work-tree.attach",
            serde_json::json!({"path":"semantic-path-🦀","session":"selection-only"}),
        ))
        .unwrap(),
    )
    .unwrap();
    let fallback = run_cli_at_root(
        root.path(),
        &[
            "plugin",
            "command",
            "bcode.worktree",
            "command.work-tree.attach",
            "--request",
            "command.json",
        ],
        Stdio::piped(),
        Stdio::null(),
    );
    assert_eq!(
        fallback.status.code(),
        Some(1),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&fallback.stdout),
        String::from_utf8_lossy(&fallback.stderr)
    );
    let fallback: serde_json::Value = serde_json::from_slice(&fallback.stdout).unwrap();
    assert_eq!(fallback["outcome"]["status"], "completed", "{fallback}");
    assert_eq!(fallback["outcome"]["result"]["success"], true, "{fallback}");
    let outcome = &fallback["effect_outcomes"][0];
    assert_eq!(outcome["status"], "unsupported");
    assert_eq!(outcome["kind"], "plugin_surface");
    assert_eq!(outcome["owner_plugin_id"], "bcode.worktree");
    assert_eq!(outcome["surface_kind"], "command.work-tree.attach");
    assert_eq!(
        outcome["options"],
        fallback["outcome"]["result"]["effects"][0]["options"]
    );
    assert_eq!(outcome["options"]["path"], "semantic-path-🦀");
    assert!(outcome["next_action"].is_string());
    // Undeclared commands are rejected by contextual admission before plugin execution.
    std::fs::write(
        root.path().join("command.json"),
        serde_json::to_vec(&request("missing", serde_json::json!({}))).unwrap(),
    )
    .unwrap();
    let failed = run_cli_at_root(
        root.path(),
        &[
            "plugin",
            "command",
            "bcode.worktree",
            "missing",
            "--request",
            "command.json",
        ],
        Stdio::piped(),
        Stdio::null(),
    );
    assert_eq!(failed.status.code(), Some(1));
    let result: serde_json::Value = serde_json::from_slice(&failed.stdout).unwrap();
    assert_eq!(result["outcome"]["status"], "failed", "{result}");
    assert_eq!(
        result["outcome"]["result"]["code"], "plugin_context_denied",
        "{result}"
    );
    assert_eq!(
        result["effect_outcomes"].as_array().unwrap().as_slice(),
        [] as [serde_json::Value; 0]
    );
    drop(daemon);
}

fn metrics_plugin_fixture(root: &std::path::Path) {
    std::fs::write(
        root.join("bcode.toml"),
        "[plugins]\ndefault = \"none\"\nenabled = [\"bcode.metrics\"]\n",
    )
    .unwrap();
    link_fixture_plugin(&root.join("test-plugins"), "METRICS", "bcode.metrics");
}

/// Link the installed `bcode.*` plugin directory of the packaged backend fixture
/// `fixture` (laid out as BMUX's packager installs plugins) into the discovery
/// root `plugins`. Every test shares the one installed library instead of loading
/// a fresh copy.
fn link_fixture_plugin(plugins: &std::path::Path, fixture: &str, plugin_id: &str) {
    link_installed_plugin(
        plugins,
        &format!("BCODE_{fixture}_BACKEND_PLUGIN_ROOT"),
        plugin_id,
    );
}

/// Link the plugin directory of the packaged fixture `variable` selects into `plugins`.
fn link_installed_plugin(plugins: &std::path::Path, variable: &str, plugin_id: &str) {
    let root = fixture_plugin_root(variable);
    let installed = root.join(plugin_id);
    assert!(
        installed.is_absolute() && installed.is_dir(),
        "{variable} must hold the installed {plugin_id}: {}",
        installed.display()
    );
    std::fs::create_dir_all(plugins).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&installed, plugins.join(plugin_id)).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(&installed, plugins.join(plugin_id)).unwrap();
}

/// The installed fixture root `variable` names. `cargo nextest run` packages the
/// fixtures in a setup script and exports it; any other runner packages every
/// fixture here, once per test process, with the same script.
fn fixture_plugin_root(variable: &str) -> std::path::PathBuf {
    static PACKAGED: std::sync::OnceLock<std::collections::BTreeMap<String, String>> =
        std::sync::OnceLock::new();
    if let Some(root) = std::env::var_os(variable) {
        return std::path::PathBuf::from(root);
    }
    let packaged = PACKAGED.get_or_init(|| {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../scripts/package-plugin-fixtures.py");
        let output = Command::new(if cfg!(windows) { "python" } else { "python3" })
            .arg("-B")
            .arg(&script)
            .arg("--print-env")
            .output()
            .expect("run the plugin fixture packager (Python 3.11+)");
        assert!(
            output.status.success(),
            "packaging the plugin fixtures failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .expect("fixture packager output is UTF-8")
            .lines()
            .filter_map(|line| {
                let (name, path) = line.strip_prefix("export ")?.split_once('=')?;
                Some((name.to_owned(), path.trim_matches('\'').to_owned()))
            })
            .collect()
    });
    std::path::PathBuf::from(
        packaged
            .get(variable)
            .unwrap_or_else(|| panic!("the fixture packager exports no {variable}")),
    )
}

#[test]
fn plugin_service_errors_return_failure_with_response_envelope() {
    for invoke in [false, true] {
        for json in [false, true] {
            let mut args = vec!["plugin"];
            if invoke {
                args.extend(["invoke", "bcode.metrics"]);
            } else {
                args.push("call");
            }
            args.extend([
                "commands/v1",
                "unsupported-test-operation",
                "--root",
                "test-plugins",
            ]);
            if json {
                args.push("--json");
            }
            let output = run_cli_with_fixture(&args, false, Stdio::piped(), metrics_plugin_fixture);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(1), "{stderr}");
            assert!(stderr.contains("unsupported_operation"), "{stderr}");
            assert!(!stderr.contains("panicked"), "{stderr}");
            // The contract the plugin declares refuses an operation it does not define.
            let message = "interface `commands/v1` has no operation `unsupported-test-operation`";
            if json {
                let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(value["error"]["code"], "unsupported_operation");
                assert_eq!(value["error"]["message"], message);
                assert_eq!(value["payload"], serde_json::json!([]));
            } else {
                assert_eq!(
                    output.stdout,
                    format!("ERROR\tunsupported_operation\t{message}\n").as_bytes()
                );
            }
        }
    }
}

#[test]
fn plugin_service_success_preserves_payload_and_zero_exit() {
    for invoke in [false, true] {
        for json in [false, true] {
            let mut args = vec!["plugin"];
            if invoke {
                args.extend(["invoke", "bcode.metrics"]);
            } else {
                args.push("call");
            }
            args.extend([
                "commands/v1",
                "invoke",
                "--root",
                "test-plugins",
                r#"{"request":{"command_id":"metrics.open_dashboard"}}"#,
            ]);
            if json {
                args.push("--json");
            }
            let output = run_cli_with_fixture(&args, false, Stdio::piped(), metrics_plugin_fixture);
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(output.stderr, [] as [u8; 0]);
            let payload = if json {
                let envelope: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                assert!(envelope["error"].is_null());
                serde_json::from_value::<Vec<u8>>(envelope["payload"].clone()).unwrap()
            } else {
                output.stdout
            };
            let response: serde_json::Value = serde_json::from_slice(&payload).unwrap();
            assert_eq!(response["success"], true);
            assert_eq!(response["message"], "Opening metrics dashboard");
            assert_eq!(response["effects"].as_array().unwrap().len(), 1);

            let (reader, writer) = std::io::pipe().expect("output pipe");
            drop(reader);
            let output =
                run_cli_with_fixture(&args, false, Stdio::from(writer), metrics_plugin_fixture);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(1), "{stderr}");
            assert!(stderr.starts_with("error: I/O error:"), "{stderr}");
            assert!(!stderr.contains("panicked"), "{stderr}");
        }
    }
}

#[test]
fn plugin_service_help_discloses_failure_and_retry_semantics() {
    for operation in ["invoke", "call"] {
        let output = run_cli(&["plugin", operation, "--help"]);
        assert!(output.status.success());
        assert_eq!(output.stderr, [] as [u8; 0]);
        let text = String::from_utf8(output.stdout).unwrap();
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            text.contains("service error is printed in the response envelope"),
            "{text}"
        );
        assert!(text.contains("exits with status 1"), "{text}");
        assert!(
            text.contains("does not imply rollback or that retrying is safe"),
            "{text}"
        );
    }
}

/// `plugin check` names `test.discovery`, which `break_plugin` installs so that it cannot be
/// read, once, and still checks the backend and the frontend of the good plugins beside it.
fn assert_check_goes_on_beside(break_plugin: impl Fn(&std::path::Path), reason: &str) {
    for json in [false, true] {
        let mut args = vec!["plugin", "check", "--root", "test-plugins"];
        if json {
            args.push("--json");
        }
        let output = run_cli_with_fixture(&args, false, Stdio::piped(), |root| {
            metrics_plugin_fixture(root);
            std::fs::write(
                root.join("bcode.toml"),
                "[plugins]\ndefault = \"none\"\nenabled = [\"bcode.metrics\", \"example.hello\"]\n",
            )
            .unwrap();
            link_installed_plugin(
                &root.join("test-plugins"),
                "BCODE_HELLO_FRONTEND_PLUGIN_ROOT",
                "example.hello",
            );
            break_plugin(root);
        });
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(1), "{stdout}{stderr}");
        assert!(
            stderr.contains("the plugin check found 1 problem"),
            "{stdout}{stderr}"
        );
        assert!(stdout.contains(reason), "{stdout}");
        if json {
            let rows: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            let results: Vec<_> = rows
                .as_array()
                .unwrap()
                .iter()
                .map(|row| (row["plugin_id"].as_str(), row["status"].as_str()))
                .collect();
            assert_eq!(
                results,
                [
                    (Some("test.discovery"), Some("failed")),
                    (Some("bcode.metrics"), Some("ok")),
                    (Some("example.hello"), Some("ok")),
                ]
            );
            assert_eq!(rows[2]["component"], "frontend");
        } else {
            let lines: Vec<_> = stdout.lines().collect();
            assert_eq!(lines.len(), 3, "{stdout}");
            assert!(lines[0].starts_with("test.discovery\tFAILED\t"), "{stdout}");
            assert_eq!(lines[1], "bcode.metrics\tOK");
            assert_eq!(lines[2], "example.hello\tFRONTEND OK");
        }
    }
}

#[test]
fn plugin_check_goes_on_beside_a_damaged_declaration() {
    assert_check_goes_on_beside(
        |root| {
            install_discovery_artifact(root, DISCOVERY_FIXTURE_DECLARATION, "backend", '0');
            let declaration = root
                .join(discovery_artifact_dir(DISCOVERY_FIXTURE_DECLARATION))
                .join("plugin.toml");
            std::fs::write(declaration, "damaged").unwrap();
        },
        "declaration does not match its receipt digest",
    );
}

#[test]
fn plugin_check_goes_on_beside_two_builds_of_one_component() {
    for component in ["backend", "frontend"] {
        assert_check_goes_on_beside(
            |root| {
                for digit in ['0', '1'] {
                    install_discovery_artifact(
                        root,
                        DISCOVERY_FIXTURE_DECLARATION,
                        component,
                        digit,
                    );
                }
            },
            "test.discovery",
        );
    }
}

#[test]
fn plugin_check_goes_on_beside_different_builds_in_two_roots() {
    let args = [
        "plugin",
        "check",
        "--root",
        "test-plugins",
        "--root",
        "other/test-plugins",
    ];
    let output = run_cli_with_fixture(&args, false, Stdio::piped(), |root| {
        metrics_plugin_fixture(root);
        install_discovery_artifact(root, DISCOVERY_FIXTURE_DECLARATION, "backend", '0');
        let other = root.join("other");
        install_discovery_artifact(&other, DISCOVERY_FIXTURE_DECLARATION, "backend", '1');
    });
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "{stdout}");
    let lines: Vec<_> = stdout.lines().collect();
    assert_eq!(lines.len(), 2, "{stdout}");
    assert!(lines[0].starts_with("test.discovery\tFAILED\t"), "{stdout}");
    assert_eq!(lines[1], "bcode.metrics\tOK");
}

#[test]
fn plugin_check_help_discloses_native_code_execution() {
    let output = run_cli(&["plugin", "check", "--help"]);
    assert!(output.status.success());
    assert_eq!(output.stderr, [] as [u8; 0]);
    let text = String::from_utf8(output.stdout).unwrap();
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(text.contains("activation/deactivation callbacks"), "{text}");
    assert!(text.contains("This executes plugin code"), "{text}");
    assert!(text.contains("manifest-only discovery"), "{text}");
}

#[test]
fn plugin_daemon_operations_reject_ignored_local_roots() {
    for operation in [
        vec!["services"],
        vec!["invoke", "test-plugin", "test/v1", "run"],
        vec!["call", "test/v1", "run"],
        vec!["publish", "test.topic"],
    ] {
        let mut arguments = vec!["plugin"];
        arguments.extend(operation);
        arguments.extend(["--root", "unused-plugins", "--daemon", "--json"]);
        let output = run_cli_with_state(&arguments, true);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{stderr}");
        assert_eq!(output.stdout, [] as [u8; 0]);
        assert!(stderr.contains("cannot be used with"), "{stderr}");
        assert!(!stderr.contains("panicked"), "{stderr}");
    }
}

#[test]
fn plugin_publish_receipt_handles_closed_stdout_without_panicking() {
    for json in [false, true] {
        let mut arguments = vec!["plugin", "publish", "--root", "empty-plugins", "test.topic"];
        if json {
            arguments.push("--json");
        }
        let setup = |root: &std::path::Path| {
            std::fs::create_dir(root.join("empty-plugins")).expect("empty plugin root");
        };
        let output = run_cli_with_fixture(&arguments, false, Stdio::piped(), setup);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert!(output.stderr.is_empty(), "{stderr}");
        let expected = if json {
            "{\n  \"delivered\": 0\n}\n"
        } else {
            "delivered\t0\n"
        };
        assert_eq!(output.stdout, expected.as_bytes());

        let (reader, writer) = std::io::pipe().expect("output pipe");
        drop(reader);
        let output = run_cli_with_fixture(&arguments, false, Stdio::from(writer), setup);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.starts_with("error: I/O error:"), "{stderr}");
        assert!(!stderr.contains("panicked"), "{stderr}");
    }
}

#[test]
fn invalid_prompt_sources_fail_before_daemon_access_without_disclosure() {
    for stdin in [false, true] {
        for (bytes, diagnostic) in [
            (Vec::new(), "prompt input must not be empty"),
            (
                b"private-prompt-marker\xff".to_vec(),
                "prompt input must be valid UTF-8",
            ),
            (
                vec![b'x'; 1024 * 1024 + 1],
                "prompt input exceeds 1048576 bytes",
            ),
        ] {
            let mut args = vec!["send", "00000000-0000-0000-0000-000000000001", "--json"];
            let input = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(input.path(), &bytes).unwrap();
            let output = if stdin {
                args.push("--stdin");
                run_cli_with_stdio(
                    &args,
                    true,
                    Stdio::piped(),
                    Stdio::from(input.reopen().unwrap()),
                    |_| {},
                )
            } else {
                args.extend(["--file", "prompt.txt"]);
                run_cli_with_fixture(&args, true, Stdio::piped(), |root| {
                    std::fs::write(root.join("prompt.txt"), &bytes).unwrap();
                })
            };
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(2), "{stderr}");
            assert_eq!(output.stdout, [] as [u8; 0]);
            assert!(stderr.contains(diagnostic), "{stderr}");
            assert!(!stderr.contains("private-prompt-marker"), "{stderr}");
            assert!(!stderr.contains("panicked"), "{stderr}");
        }
    }
}

#[test]
fn follow_up_rejects_ignored_turn_admission_options() {
    for extra in [
        vec!["--producer", "test.producer"],
        vec!["--idempotency-key", "retry-key"],
        vec!["--background"],
    ] {
        let mut args = vec![
            "send",
            "00000000-0000-0000-0000-000000000001",
            "hello",
            "--follow-up",
            "--json",
        ];
        args.extend(extra);
        let output = run_cli_with_state(&args, true);
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(output.stdout, [] as [u8; 0]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("cannot be used with"), "{stderr}");
    }
    // The default producer must not conflict unless supplied explicitly.
    let output = run_cli_with_state(
        &[
            "send",
            "00000000-0000-0000-0000-000000000001",
            "hello",
            "--follow-up",
            "--json",
        ],
        true,
    );
    assert_eq!(output.status.code(), Some(1), "{:?}", output.stderr);
    assert_eq!(output.stdout, [] as [u8; 0]);
}

#[test]
fn invalid_session_id_is_a_process_usage_error() {
    assert_usage_error(
        &["session", "delete", "not-a-session-id", "--yes", "--json"],
        "invalid value",
    );
}

#[test]
fn deletion_without_confirmation_fails_before_daemon_access() {
    assert_usage_error(
        &[
            "session",
            "delete",
            "00000000-0000-0000-0000-000000000001",
            "--json",
        ],
        "session deletion requires --yes",
    );
}

#[test]
fn unknown_option_is_a_process_usage_error() {
    assert_usage_error(
        &["session", "list", "--json", "--not-a-bcode-option"],
        "unexpected argument",
    );
}

/// Install the hello example, its backend and the frontend with `bcode hello`, for the CLI in
/// `root`, with settings that enable it.
fn install_hello(root: &std::path::Path) {
    let plugin = root.join("config/bcode/plugins/example.hello");
    std::fs::create_dir_all(&plugin).unwrap();
    for (component, variable) in [
        ("backend", "BCODE_HELLO_BACKEND_PLUGIN_ROOT"),
        ("frontend", "BCODE_HELLO_FRONTEND_PLUGIN_ROOT"),
    ] {
        let installed = fixture_plugin_root(variable)
            .join("example.hello")
            .join(component);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&installed, plugin.join(component)).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(&installed, plugin.join(component)).unwrap();
    }
    std::fs::write(
        root.join("bcode.toml"),
        "[plugins]\nenabled = [\"example.hello\"]\n",
    )
    .unwrap();
}

/// The status, standard output and standard error of `bcode` with the hello example installed.
fn hello_cli(
    arguments: &[&str],
    given: Option<&str>,
    change: impl FnOnce(&std::path::Path),
) -> (Option<i32>, String, String, tempfile::TempDir) {
    let root = tempfile::tempdir().unwrap();
    install_hello(root.path());
    change(root.path());
    let stdin = given.map_or_else(Stdio::null, |text| {
        std::fs::write(root.path().join("given"), text).unwrap();
        std::fs::File::open(root.path().join("given"))
            .unwrap()
            .into()
    });
    let output = run_cli_at_root(root.path(), arguments, Stdio::piped(), stdin);
    (
        output.status.code(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
        root,
    )
}

#[test]
fn an_installed_plugins_command_uses_the_process_as_a_bundled_one_does() {
    for (arguments, given, status, stdout, stderr) in [
        (&["hello", "greet", "Ada"][..], None, 0, "Hello, Ada!\n", ""),
        (
            &["hello", "greet", "-"],
            Some("Bo\n"),
            0,
            "Hello, Bo!\n",
            "",
        ),
        (
            &["hello", "greet", "--", "--forever"],
            None,
            0,
            "Hello, --forever!\n",
            "",
        ),
        (
            &["hello", "greet", "Ada", "--request-timeout-secs", "5"],
            None,
            0,
            "Hello, Ada!\n",
            "",
        ),
        (
            &["hello", "greet", ""],
            None,
            1,
            "",
            "error: plugin CLI command failed: nobody to greet\n",
        ),
        (&["hello", "end", "7"], None, 7, "", ""),
        (
            &["--yolo", "hello", "form"],
            None,
            2,
            "",
            "error: invalid arguments: execution-mode flags are not supported by `bcode hello`; they apply only to local turn commands: TUI launches, `--new`, `send`, `run`, and plugin commands that admit turns; for a harness session use `bcode session permission-mode`\n",
        ),
    ] {
        let (code, out, err, _root) = hello_cli(arguments, given, |_| {});
        assert_eq!(
            (code, out.as_str(), err.as_str()),
            (Some(status), stdout, stderr),
            "{arguments:?}"
        );
    }
}

#[test]
fn an_installed_plugins_command_uses_the_programs_settings_and_state_directory() {
    let elsewhere = tempfile::tempdir().unwrap();
    let state = elsewhere.path().canonicalize().unwrap().join("state");
    let state = state.to_str().unwrap();
    for arguments in [
        [
            "--profile",
            "fast",
            "--state-root",
            state,
            "hello",
            "settings",
        ],
        [
            "--profile",
            "fast",
            "hello",
            "settings",
            "--state-root",
            state,
        ],
    ] {
        let (code, out, err, _root) = hello_cli(&arguments, None, |_| {});
        assert_eq!((code, err.as_str()), (Some(0), ""));
        assert_eq!(out, format!("{state}\nfast\n"), "{arguments:?}");
    }
}

#[test]
fn an_installed_plugins_command_has_help_and_names_the_programs_options() {
    let (code, list, err, _root) = hello_cli(&["--help"], None, |_| {});
    assert_eq!((code, err.as_str()), (Some(0), ""));
    assert!(list.contains("  hello"), "{list}");
    assert!(list.contains("Greet from the terminal"), "{list}");

    let (code, help, err, _root) = hello_cli(&["hello", "--help"], None, |_| {});
    assert_eq!((code, err.as_str()), (Some(0), ""));
    assert!(help.starts_with("Greet from the terminal\n"), "{help}");
    assert!(
        help.contains("Usage: bcode hello [OPTIONS] <COMMAND>"),
        "{help}"
    );
    assert!(help.contains("--state-root <DIR>"), "{help}");
    assert!(
        !help.contains("--dangerously-bypass-all-permissions")
            && !help.contains("--yolo")
            && !help.contains("--disable-all-tools")
            && !help.contains("--no-tools"),
        "installed non-turn plugin help must not advertise execution modes: {help}"
    );
    let (_, asked, _, _root) = hello_cli(&["help", "hello"], None, |_| {});
    assert_eq!(asked, help);

    let (code, out, err, _root) = hello_cli(&["hello", "gret"], None, |_| {});
    assert_eq!((code, out.as_str()), (Some(2), ""));
    assert!(err.contains("unrecognized subcommand 'gret'"), "{err}");
}

/// A command whose reader is gone ends, as every program does.
#[cfg(unix)]
#[test]
fn an_installed_plugins_command_ends_with_its_reader() {
    use std::io::BufRead as _;
    let root = tempfile::tempdir().unwrap();
    install_hello(root.path());
    let mut child = isolated_cli(root.path())
        .args(["hello", "greet", "Ada", "--forever"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    std::io::BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line, "Hello, Ada!\n");
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let err = String::from_utf8(output.stderr).unwrap();
    assert!(err.contains("Broken pipe"), "{err}");
}

/// What is wrong with a plugin fails its own command, with what to do, and nothing else.
#[test]
fn a_damaged_plugin_fails_only_its_own_command() {
    let without_frontend = |root: &std::path::Path| {
        let frontend = root.join("config/bcode/plugins/example.hello/frontend");
        #[cfg(unix)]
        std::fs::remove_file(frontend).unwrap();
        #[cfg(windows)]
        std::fs::remove_dir(frontend).unwrap();
    };
    let (code, out, err, _root) = hello_cli(&["hello", "greet", "Ada"], None, without_frontend);
    assert_eq!((code, out.as_str()), (Some(1), ""));
    assert_eq!(
        err,
        "error: the command `hello` of the plugin example.hello cannot run: its frontend, which \
         has the command, is not installed; install the plugin again\n"
    );
    let (code, _, err, _root) = hello_cli(&["artifact-id"], None, without_frontend);
    assert_eq!((code, err.as_str()), (Some(0), ""));

    let disable = |root: &std::path::Path| {
        std::fs::write(
            root.join("bcode.toml"),
            "[plugins]\ndisabled = [\"example.hello\"]\n",
        )
        .unwrap();
    };
    let (code, _, err, _root) = hello_cli(&["hello", "greet", "Ada"], None, disable);
    assert_eq!(code, Some(1));
    assert_eq!(
        err,
        "error: the command `hello` belongs to the plugin example.hello, which is disabled\n"
    );
}
