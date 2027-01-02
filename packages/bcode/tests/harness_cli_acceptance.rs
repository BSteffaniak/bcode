//! Concrete CLI -> client -> daemon -> canonical managed application acceptance.
//! No argv bindings, output-pointer overrides, providers, or live native agents.
#![cfg(all(feature = "app", feature = "static-bundled-claude-code-plugin"))]
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

#[path = "fixtures/harness/shared_executable.rs"]
mod fixture_executable;
#[path = "fixtures/harness/python.rs"]
mod fixture_python;
#[path = "support/stop_daemon.rs"]
mod stop_daemon;

use serde_json::{Value, json};
use std::io::{Read as _, Seek as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const SESSION: &str = "11111111-1111-4111-8111-111111111111";
const CHILD: &str = "22222222-2222-4222-8222-222222222222";
#[cfg(all(unix, feature = "daemon-client"))]
const PROBE_SESSION: &str = "33333333-3333-4333-8333-333333333333";
#[cfg(all(unix, feature = "daemon-client"))]
const PROBE_CHILD: &str = "44444444-4444-4444-8444-444444444444";
const ATTEMPT: &str = "55555555-5555-4555-8555-555555555555";
const SECRET: &str = "fixture-secret-DO-NOT-PERSIST";
const BUDGET: u64 = 1_048_576;

struct Cli {
    root: tempfile::TempDir,
    config: PathBuf,
    offline: PathBuf,
    native: PathBuf,
    instance: Value,
    /// Beside what every command here gets.
    environment: Vec<(&'static str, String)>,
}
struct Reply {
    ok: bool,
    value: Value,
    output: String,
}

fn response_failure_label(value: &Value) -> &'static str {
    if value["kind"]["kind"].as_str() != Some("failure") {
        return "not_failure";
    }
    match value["kind"]["response"].as_str() {
        Some("unsupported") => "unsupported",
        Some("invalid_request") => "invalid_request",
        Some("unavailable") => "unavailable",
        Some("stale_generation") => "stale_generation",
        Some("conflict") => "conflict",
        Some("authentication") => "authentication",
        Some("policy") => "policy",
        Some("uncertain") => "uncertain",
        _ => "unrecognized_failure",
    }
}

fn operation_label(args: &[&str]) -> &'static str {
    match args {
        ["artifact-id", ..] => "artifact_identity",
        ["server", "start", ..] => "server_start",
        ["server", "stop", ..] => "server_stop",
        ["harness", "start", ..] => "harness_start",
        ["harness", ..] => "harness_operation",
        ["session", ..] => "session_operation",
        _ => "other_operation",
    }
}

fn bounded_failure_code(stderr: &mut std::fs::File) -> &'static str {
    if stderr.rewind().is_err() {
        return "diagnostic_read_failed";
    }
    let mut prefix = Vec::new();
    if stderr.take(8192).read_to_end(&mut prefix).is_err() {
        return "diagnostic_read_failed";
    }
    // Never echo native/provider output, paths, arguments, transcripts, or arbitrary error codes.
    // Only a fixed classification of the first recognized public/runtime failure is emitted.
    let categories: &[(&[u8], &str)] = &[
        (b"daemon_start_timeout", "daemon_start_timeout"),
        (b"daemon_start_exited", "daemon_start_exited"),
        (b"daemon_start_health_check", "daemon_start_health_check"),
        (
            b"daemon_start_endpoint_occupied",
            "daemon_start_endpoint_occupied",
        ),
        (b"daemon_start_incompatible", "daemon_start_incompatible"),
        (b"daemon_start_connection", "daemon_start_connection"),
        (b"panicked at", "runtime_panic"),
        (b"stack overflow", "runtime_stack_overflow"),
        (b"unrecognized subcommand", "cli_subcommand_rejected"),
        (b"unexpected argument", "cli_argument_rejected"),
        (b"Permission denied", "permission_denied"),
        (b"No such file or directory", "missing_file"),
        (b"Address already in use", "endpoint_in_use"),
        (b"Connection refused", "connection_refused"),
        (b"error", "unclassified_error"),
    ];
    categories
        .iter()
        .filter_map(|(needle, code)| {
            prefix
                .windows(needle.len())
                .position(|window| window == *needle)
                .map(|position| (position, *code))
        })
        .min_by_key(|(position, _)| *position)
        .map_or("no_recognized_error_in_prefix", |(_, code)| code)
}

fn startup_phase_summary(root: &Path) -> Value {
    let mut reports = Vec::new();
    for slot in 0..32 {
        let path = root
            .join("state/startup-reports")
            .join(format!("{slot}.json"));
        let Ok(file) = std::fs::File::open(path) else {
            continue;
        };
        if !file.metadata().is_ok_and(|meta| meta.len() <= BUDGET) {
            continue;
        }
        let Ok(report) = serde_json::from_reader::<_, Value>(file.take(BUDGET + 1)) else {
            continue;
        };
        let mut phases = report["phases"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|phase| {
                let name = phase["name"].as_str()?;
                if name.len() > 128
                    || !name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                {
                    return None;
                }
                let start = phase["start_us"].as_u64()?;
                let end = phase["end_us"].as_u64();
                let duration = end
                    .unwrap_or_else(|| report["elapsed_us"].as_u64().unwrap_or(start))
                    .saturating_sub(start);
                Some((
                    duration,
                    json!({"name":name,"duration_us":duration,"complete":end.is_some()}),
                ))
            })
            .collect::<Vec<_>>();
        phases.sort_by_key(|(duration, _)| std::cmp::Reverse(*duration));
        reports.push(json!({"pid":report["pid"].as_u64(),"ready":report["ready"].as_bool(),
            "elapsed_us":report["elapsed_us"].as_u64(),"unattributed_us":report["unattributed_us"].as_u64(),
            "phases":phases.into_iter().take(8).map(|(_, phase)|phase).collect::<Vec<_>>() }));
    }
    json!(reports)
}

#[test]
fn startup_diagnostics_keep_phase_timing_without_native_or_path_material() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("state/startup-reports");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("0.json"), serde_json::to_vec(&json!({
        "pid":1,"ready":false,"elapsed_us":35_000_000,"unattributed_us":10,
        "private":SECRET,"phases":[
            {"name":"launcher.artifact_prepare","start_us":10,"end_us":30_000_000,"subject":SECRET},
            {"name":"/private/native/path","start_us":0,"end_us":35_000_000}
        ]
    })).unwrap()).unwrap();
    let summary = startup_phase_summary(root.path());
    assert_eq!(summary[0]["phases"][0]["name"], "launcher.artifact_prepare");
    assert_eq!(summary[0]["phases"][0]["duration_us"], 29_999_990);
    let encoded = serde_json::to_string(&summary).unwrap();
    assert!(!encoded.contains(SECRET));
    assert!(!encoded.contains("/private/native/path"));
}

#[test]
fn budget_failure_diagnostics_are_fixed_and_do_not_echo_output() {
    use std::io::Write as _;
    let mut stderr = tempfile::tempfile().unwrap();
    writeln!(
        stderr,
        "{SECRET}\nthread 'private-name' panicked at /private/path"
    )
    .unwrap();
    assert_eq!(bounded_failure_code(&mut stderr), "runtime_panic");
    assert_eq!(operation_label(&["server", "start"]), "server_start");
    assert_eq!(operation_label(&[SECRET]), "other_operation");
    assert_eq!(
        response_failure_label(&json!({"kind":{"kind":"failure","response":"conflict"}})),
        "conflict"
    );
    assert_eq!(
        response_failure_label(&json!({"kind":{"kind":"failure","response":SECRET}})),
        "unrecognized_failure"
    );
    let mut bounded = tempfile::tempfile().unwrap();
    bounded.write_all(&vec![b'x'; 8192]).unwrap();
    bounded.write_all(b"panicked at secret tail").unwrap();
    assert_eq!(
        bounded_failure_code(&mut bounded),
        "no_recognized_error_in_prefix"
    );
}

impl Cli {
    fn new(scenario: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let native = root.path().join("native");
        std::fs::create_dir(&native).unwrap();
        std::fs::write(native.join("scenario"), scenario).unwrap();
        // Application CLI invocations incur process startup between live native
        // interactions. Opt in here only; standalone protocol/EOF fixtures keep
        // their short deadline and initialization remains independently bounded.
        std::fs::write(native.join("application-idle-seconds"), "120").unwrap();
        if scenario == "question" {
            std::fs::write(native.join("hold-after-answer"), "until-interrupt").unwrap();
        }
        let executable = root.path().join("offline-claude");
        let python = fixture_python::python();
        let interpreter = python
            .to_str()
            .expect("fixture shebang requires UTF-8 Python path");
        assert!(
            !interpreter.chars().any(char::is_whitespace) && interpreter.len() < 240,
            "resolved test Python path must fit a direct executable shebang"
        );
        let source = include_str!("fixtures/harness/claude_native.py");
        let mut source = source.to_owned();
        if scenario == "terminal_auth" {
            source = source.replace(
                "VERSION = \"2.1.308 (Claude Code)\"",
                "VERSION = \"2.1.308\"",
            );
            // Controls exist only in this generated offline executable. They neither alter
            // the admitted plan nor consult a real native account or credential store.
            source = source.replace(
                "effect(root, \"terminal-login\")",
                "effect(root, \"terminal-login\" + ((root / \"terminal-login.case\").read_text(encoding=\"ascii\") if (root / \"terminal-login.case\").exists() else \"\"))",
            );
            source = source.replace(
                "(root / \"terminal-login.finished\").touch()\n        return",
                "(root / \"terminal-login.finished\").touch()\n        raise SystemExit(int((root / \"terminal-login.exit-code\").read_text(encoding=\"ascii\")) if (root / \"terminal-login.exit-code\").exists() else 0)",
            );
        }
        let (_, body) = source.split_once('\n').unwrap();
        fixture_executable::link_warm_executable(
            &format!("#!{interpreter}\n{body}"),
            &["--version"],
            &executable,
        );
        let config = root.path().join("online.toml");
        let offline = root.path().join("offline.toml");
        // JSON string literals are valid TOML basic strings for these paths.
        let quoted = |path: &Path| serde_json::to_string(path.to_str().unwrap()).unwrap();
        let mut settings = include_str!("fixtures/harness/claude-config.toml.in")
            .replace("@EXECUTABLE@", &quoted(&executable))
            .replace("@NAMESPACE@", &quoted(&native));
        if scenario == "terminal_auth" {
            settings = settings.replace("2.1.308 (Claude Code)", "2.1.308");
        }
        if scenario == "approval" {
            // The conversation's agents decide native approvals.
            settings = settings.replace(
                r#"enabled = ["bcode.claude-code"]"#,
                r#"enabled = ["bcode.claude-code", "bcode.default-agents"]"#,
            );
        }
        if scenario == "multi_turn" {
            // Matches the configuration native setup generates by default.
            settings = settings.replace(
                "verified_session_state = true",
                "verified_session_state = false",
            );
        }
        settings.push_str("\n[metrics]\nstartup_reports = true\n");
        std::fs::write(&config, settings).unwrap();
        std::fs::write(
            &offline,
            "[plugins]\ndefault = \"none\"\nenabled = []\n\n[metrics]\nstartup_reports = true\n",
        )
        .unwrap();
        record_test_artifact(root.path());
        prepare_daemon_image(root.path(), &offline);
        let instance = json!({"instance_id":"offline-claude","plugin_id":"bcode.claude-code",
            "executable":executable,"config_namespace":native,
            "auth":{"provider_id":"claude-code","profile":"offline-fixture",
                "credential_namespace":native,"custody":"native_managed"}});
        Self {
            root,
            config,
            offline,
            native,
            instance,
            environment: Vec::new(),
        }
    }

    /// Like `new`, but the native installation is registered in Bcode's local registration
    /// state, as first-run setup does, instead of being written into a configuration file.
    #[cfg(feature = "static-bundled-harness-plugin")]
    fn registered(scenario: &str) -> Self {
        let cli = Self::new(scenario);
        std::fs::write(
            &cli.config,
            "[plugins]\ndefault = \"none\"\nenabled = [\"bcode.claude-code\", \"bcode.harness\"]\n\n[metrics]\nstartup_reports = true\n",
        )
        .unwrap();
        cli.register("2.1.308 (Claude Code)");
        cli
    }

    /// A fixture whose only harness is Antigravity, played by that plugin's own offline `agy`.
    #[cfg(all(
        feature = "static-bundled-harness-plugin",
        feature = "static-bundled-antigravity-harness-plugin",
        feature = "static-bundled-question-plugin"
    ))]
    fn antigravity() -> Self {
        let mut cli = Self::new("multi_turn");
        let executable = cli.root.path().join("offline-agy");
        let source = include_str!(
            "../../../plugins/antigravity-harness-plugin/tests/fixtures/acp_server.py"
        );
        let (_, body) = source.split_once('\n').unwrap();
        fixture_executable::link_warm_executable(
            &format!("#!{}\n{body}", fixture_python::python().display()),
            &["--version"],
            &executable,
        );
        cli.instance = json!({"instance_id":"offline-agy","plugin_id":"bcode.antigravity-harness",
            "executable":executable,"config_namespace":cli.native,
            "auth":{"provider_id":"bcode.antigravity","profile":"native",
                "credential_namespace":cli.native,"custody":"native_managed"}});
        // JSON string literals are valid TOML basic strings for these paths.
        let quoted = |value: &Value| value.to_string();
        let (executable, namespace) = (
            quoted(&cli.instance["executable"]),
            quoted(&cli.instance["config_namespace"]),
        );
        std::fs::write(
            &cli.config,
            format!(
                r#"[plugins]
default = "none"
enabled = ["bcode.antigravity-harness", "bcode.harness", "bcode.question"]

[plugins.config."bcode.harness".instances.offline-agy]
enabled = true

[plugins.config."bcode.harness".instances.offline-agy.instance]
instance_id = "offline-agy"
plugin_id = "bcode.antigravity-harness"
executable = {executable}
config_namespace = {namespace}
auth = {{ provider_id = "bcode.antigravity", profile = "native", credential_namespace = {namespace}, custody = "native_managed" }}

[plugins.config."bcode.antigravity-harness".instances.offline-agy]
executable = {executable}
gemini_dir = {namespace}
exact_version = "1.5.15"
"#
            ),
        )
        .unwrap();
        cli
    }

    /// A fixture whose only harness is Codex, played by that plugin's own offline app-server.
    #[cfg(all(
        feature = "static-bundled-harness-plugin",
        feature = "static-bundled-codex-harness-plugin"
    ))]
    fn codex() -> Self {
        let mut cli = Self::new("multi_turn");
        let executable = cli.root.path().join("offline-codex");
        let source =
            include_str!("../../../plugins/codex-harness-plugin/tests/fixtures/app_server.py");
        let (_, body) = source.split_once('\n').unwrap();
        // Resume preflight requires a hexadecimal native thread identity.
        let body = body.replace("native-thread", "abcd1234-0000-4000-8000-000000000001");
        fixture_executable::link_warm_executable(
            &format!("#!{}\n{body}", fixture_python::python().display()),
            &["--version"],
            &executable,
        );
        // Signed in, for the agent and for whoever only asks for the models.
        for directory in [cli.root.path(), &cli.native] {
            std::fs::write(directory.join("chatgpt-account"), "").unwrap();
        }
        cli.instance = json!({"instance_id":"offline-codex","plugin_id":"bcode.codex-harness",
            "executable":executable,"config_namespace":cli.native,
            "auth":{"provider_id":"bcode.codex","profile":"native",
                "credential_namespace":cli.native,"custody":"native_managed"}});
        // JSON string literals are valid TOML basic strings for these paths.
        let (executable, namespace) = (
            cli.instance["executable"].to_string(),
            cli.instance["config_namespace"].to_string(),
        );
        std::fs::write(
            &cli.config,
            format!(
                r#"[plugins]
default = "none"
enabled = ["bcode.codex-harness", "bcode.harness"]

[plugins.config."bcode.harness".instances.offline-codex]
enabled = true

[plugins.config."bcode.harness".instances.offline-codex.instance]
instance_id = "offline-codex"
plugin_id = "bcode.codex-harness"
executable = {executable}
config_namespace = {namespace}
auth = {{ provider_id = "bcode.codex", profile = "native", credential_namespace = {namespace}, custody = "native_managed" }}

[plugins.config."bcode.codex-harness".instances.offline-codex]
executable = {executable}
codex_home = {namespace}
exact_version = "codex-cli 0.0.0-pinned-fixture"
"#
            ),
        )
        .unwrap();
        cli
    }

    /// Save the installation in Bcode's local registration state with `version`.
    #[cfg(feature = "static-bundled-harness-plugin")]
    fn register(&self, version: &str) {
        let registrations = self.root.path().join("state/plugins/bcode.harness");
        std::fs::create_dir_all(&registrations).unwrap();
        let registration = json!({"version":1,"registrations":{"offline-claude":{
            "instance":self.instance,
            "adapter_settings":{"executable":self.instance["executable"],
                "config_directory":self.native,"exact_version":version,
                "verified_session_state":false,"verified_native_auth":true,"setting_sources":[]}}}});
        // Replaced as a whole, as Setup does, because a daemon may be reading it.
        let staged = registrations.join("staged.json");
        std::fs::write(&staged, serde_json::to_vec(&registration).unwrap()).unwrap();
        std::fs::rename(staged, registrations.join("native-registrations.json")).unwrap();
    }

    /// Run `command` in this fixture's private scope, which its daemon is keyed by.
    fn isolate<'a>(&self, command: &'a mut Command, config: &Path) -> &'a mut Command {
        command
            .env_clear()
            .env("HOME", self.root.path())
            .env("XDG_CONFIG_HOME", self.root.path().join("config"))
            .env("XDG_DATA_HOME", self.root.path().join("data"))
            .env("PATH", "/usr/bin:/bin")
            .env("BCODE_CONFIG", config)
            .envs(self.environment.iter().map(|(name, value)| (name, value)))
            .arg("--state-root")
            .arg(self.root.path().join("state"))
            .current_dir(self.root.path())
    }

    fn run(&self, config: &Path, args: &[&str]) -> Reply {
        self.run_program(config, args, None, Stdio::null())
    }

    #[allow(clippy::too_many_lines)] // One bounded process lifecycle with its timing probes.
    fn run_program(
        &self,
        config: &Path,
        args: &[&str],
        wrapper: Option<&Path>,
        stdin: Stdio,
    ) -> Reply {
        let mut out = tempfile::tempfile().unwrap();
        let mut err = tempfile::tempfile().unwrap();
        let started = Instant::now();
        let phase_path = self.native.join("initialize-replied.monotonic_ns");
        let initial_phase = std::fs::read_to_string(&phase_path).ok();
        let mut initialized_at = None;
        let measures_prepare = args.starts_with(&["harness", "start"]);
        let mut command = wrapper.map_or_else(
            || Command::new(env!("CARGO_BIN_EXE_bcode")),
            |path| {
                let mut command = Command::new(fixture_python::python());
                command
                    .arg(path)
                    .arg(&self.native)
                    .arg(env!("CARGO_BIN_EXE_bcode"));
                command
            },
        );
        let mut child = self
            .isolate(&mut command, config)
            .args(args)
            .stdin(stdin)
            .stdout(Stdio::from(out.try_clone().unwrap()))
            .stderr(Stdio::from(err.try_clone().unwrap()))
            .spawn()
            .unwrap();
        // Only the PTY wrapper runs multiple cold CLI phases. Ordinary CLI
        // operations and the initialize-to-Prepared proof keep their bounds.
        let deadline =
            Instant::now() + Duration::from_secs(if wrapper.is_some() { 125 } else { 35 });
        let status = loop {
            if measures_prepare
                && initialized_at.is_none()
                && std::fs::read_to_string(&phase_path)
                    .is_ok_and(|phase| Some(phase) != initial_phase)
            {
                initialized_at = Some(Instant::now());
            }
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if initialized_at.is_some_and(|phase: Instant| phase.elapsed() > Duration::from_secs(5))
            {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "managed start exceeded 5s after native initialize reply without identity; total={:?} native_timings={}",
                    started.elapsed(),
                    self.native_timings()
                );
            }
            let deadline_exceeded = Instant::now() >= deadline;
            let stdout_bytes = out.metadata().unwrap().len();
            let stderr_bytes = err.metadata().unwrap().len();
            let stdout_cap_exceeded = stdout_bytes > BUDGET;
            let stderr_cap_exceeded = stderr_bytes > BUDGET;
            if deadline_exceeded || stdout_cap_exceeded || stderr_cap_exceeded {
                let _ = child.kill();
                let _ = child.wait();
                let code = bounded_failure_code(&mut err);
                panic!(
                    "bounded isolated CLI failure: operation={} deadline_exceeded={deadline_exceeded} stdout_cap_exceeded={stdout_cap_exceeded} stderr_cap_exceeded={stderr_cap_exceeded} stdout_bytes={stdout_bytes} stderr_bytes={stderr_bytes} elapsed={:?} diagnostic_code={code} startup_phases={}",
                    operation_label(args),
                    started.elapsed(),
                    startup_phase_summary(self.root.path()),
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(
            initialized_at.is_none_or(|phase| phase.elapsed() <= Duration::from_secs(5)),
            "managed start returned too late after initialize; total={:?} native_timings={}",
            started.elapsed(),
            self.native_timings()
        );
        eprintln!(
            "isolated CLI {:?}: total={:?} post_initialize={:?} native_timings={}",
            args.first(),
            started.elapsed(),
            initialized_at.map(|phase| phase.elapsed()),
            self.native_timings()
        );
        out.rewind().unwrap();
        err.rewind().unwrap();
        let mut stdout = String::new();
        let mut stderr = String::new();
        out.take(BUDGET + 1).read_to_string(&mut stdout).unwrap();
        err.take(BUDGET + 1).read_to_string(&mut stderr).unwrap();
        let budget = usize::try_from(BUDGET).unwrap();
        assert!(stdout.len() <= budget && stderr.len() <= budget);
        if args.starts_with(&["server", "start"]) {
            eprintln!(
                "isolated server startup phases={}",
                startup_phase_summary(self.root.path())
            );
        }
        let value = serde_json::from_str(&stdout).unwrap_or(Value::Null);
        let output = stdout + &stderr;
        assert!(!output.contains(SECRET), "secret leaked through CLI output");
        Reply {
            ok: status.success(),
            value,
            output,
        }
    }

    fn call(&self, command: &str, kind: Value, target: &str, parent: Option<&str>) -> Reply {
        // The application contract requires envelope correlation to equal the
        // retained mutation identity, not a command-name-generated request ID.
        let mutation_pointer = match kind["operation"].as_str().unwrap() {
            "open" => Some("/request/open_id"),
            "submit" => Some("/submission/submission_id"),
            "respond" => Some("/response/response_id"),
            "interrupt" | "close" | "configure" => Some("/request/mutation_id"),
            _ => None,
        };
        let request_id = mutation_pointer.map_or_else(
            || format!("fixture-{command}"),
            |pointer| {
                kind.pointer(pointer)
                    .and_then(Value::as_str)
                    .expect("mutation payload must carry its retained identity")
                    .to_owned()
            },
        );
        let mut call = json!({"session_id":target,"parent_session_id":parent,
            "assistance_destination_session_id":null,
            "harness":{"schema_version":1,"request_id":request_id,
                "instance":self.instance,"kind":null}});
        call["harness"]["kind"] = kind;
        // Distinct request files let concurrent CLI calls run against one daemon.
        let sequence = REQUEST_FILES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = self.root.path().join(format!("request-{sequence}.json"));
        std::fs::write(&path, serde_json::to_vec(&call).unwrap()).unwrap();
        self.run(
            &self.config,
            &["harness", command, "--request", path.to_str().unwrap()],
        )
    }

    /// The daemon's recent warnings, for failure messages.
    fn daemon_warnings(&self) -> String {
        let Ok(entries) = std::fs::read_dir(self.root.path().join("state/logs")) else {
            return String::new();
        };
        let mut warnings = entries
            .flatten()
            .filter_map(|entry| std::fs::read_to_string(entry.path()).ok())
            .flat_map(|log| {
                log.lines()
                    .filter(|line| {
                        ["WARN", "ERROR"].iter().any(|level| line.contains(level))
                            && !line.contains("idle_shutdown")
                    })
                    .map(ToOwned::to_owned)
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let keep = warnings.len().saturating_sub(12);
        warnings.drain(..keep);
        warnings.join("\n")
    }

    fn native_timings(&self) -> Value {
        let mut values = serde_json::Map::new();
        for label in [
            "stream-started",
            "initialize-received",
            "initialize-replied",
            "first-user-received",
        ] {
            if let Ok(raw) =
                std::fs::read_to_string(self.native.join(format!("{label}.monotonic_ns")))
                && let Ok(timestamp) = raw.parse::<u64>()
            {
                values.insert(label.into(), json!(timestamp));
            }
        }
        Value::Object(values)
    }

    fn open(&self, session_id: &str, parent: Option<&str>) -> Value {
        if !self.native.join("launch-0").exists() {
            // Separate executable/config startup and daemon readiness from the
            // native initialize-to-Prepared interval measured inside run().
            let control = self.run(&self.config, &["artifact-id"]);
            assert!(
                control.ok,
                "isolated executable control failed: {}",
                control.output
            );
            let boot = self.run(&self.config, &["server", "start"]);
            assert!(boot.ok, "isolated daemon startup failed: {}", boot.output);
            let ready = self.run(&self.config, &["server", "status"]);
            assert!(
                ready.ok,
                "isolated daemon readiness control failed: {}",
                ready.output
            );
        }
        let reply = self.call(
            "start",
            json!({"operation":"open","request":{
            "open_id":format!("open-{session_id}"),"session_id":session_id,"generation":1,
            "working_directory":self.root.path(),"resume":null}}),
            session_id,
            parent,
        );
        assert!(
            reply.ok,
            "managed start must return before native pre-turn identity exists; value={} output={} native_launched={} initialized={} user_submitted={} binding_emitted={} dummy_rejected={}",
            reply.value,
            reply.output,
            self.native.join("launch-0").exists(),
            self.native.join("initialized.waiting").exists(),
            self.native.join("submit.effect").exists(),
            self.native.join("binding-confirmed.emitted").exists(),
            self.native.join("unexpected-user.rejected").exists()
        );

        assert!(
            self.native.join("initialize-replied.monotonic_ns").exists(),
            "Prepared requires a real initialized live fixture transport; value={} output={}",
            reply.value,
            reply.output
        );
        assert_eq!(
            reply.value["kind"]["kind"], "prepared",
            "initialize is not native creation confirmation"
        );
        let prepared = reply.value["kind"]["response"].clone();
        assert_eq!(prepared["session_id"], session_id);
        assert_eq!(prepared["instance_id"], "offline-claude");
        assert_eq!(prepared["open_id"], format!("open-{session_id}"));
        assert!(
            prepared.get("native_session_id").is_none(),
            "no sentinel binding"
        );
        assert!(
            !self.native.join("submit.effect").exists(),
            "open must not submit a dummy prompt"
        );
        assert!(!self.native.join("binding-confirmed.emitted").exists());
        json!({"state":"prepared","session":prepared})
    }

    fn send(&self, target: &Value, text: &str) -> Reply {
        self.call("send", json!({"operation":"submit","target":target,
            "submission":{"submission_id":"retained-submit","attempt_id":ATTEMPT,
                "session_id":target["session"]["session_id"],"generation":target["session"]["generation"],
                "text":text,"placement":{"kind":"next_turn"}}}),
            target["session"]["session_id"].as_str().unwrap(), None)
    }

    fn send_turn(
        &self,
        target: &Value,
        text: &str,
        submission_id: &str,
        attempt_id: &str,
    ) -> Reply {
        self.call("send", json!({"operation":"submit","target":target,
            "submission":{"submission_id":submission_id,"attempt_id":attempt_id,
                "session_id":target["session"]["session_id"],"generation":target["session"]["generation"],
                "text":text,"placement":{"kind":"next_turn"}}}),
            target["session"]["session_id"].as_str().unwrap(), None)
    }

    /// Observe until the exact submission is terminal, promoting a confirmed binding.
    fn await_terminal(
        &self,
        target: &Value,
        mut after: Option<String>,
        submission_id: &str,
    ) -> (Value, Option<String>) {
        // Each isolated CLI observation is a cold process; allow several cycles.
        let deadline = Instant::now() + Duration::from_secs(90);
        let mut target = target.clone();
        loop {
            let page = self.observe_waiting(&target, after.as_deref(), 2_000);
            let mut terminal = false;
            for item in page["observations"].as_array().unwrap() {
                let kind = &item["kind"];
                if kind["kind"] == "binding_confirmed" {
                    target = json!({"state":"confirmed","session":kind["binding"]});
                }
                if kind["kind"] == "execution"
                    && kind["event"]["event"] == "submission_terminal"
                    && kind["event"]["attempt"]["submission_id"] == submission_id
                {
                    terminal = true;
                }
            }
            after = page["next_after"].as_str().map(str::to_owned);
            if terminal {
                return (target, after);
            }
            assert!(
                Instant::now() < deadline,
                "submission {submission_id} must reach a terminal observation; last page={page}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn observe(&self, target: &Value, after: Option<&str>) -> Value {
        self.observe_waiting(target, after, 0)
    }

    fn observe_waiting(&self, target: &Value, after: Option<&str>, wait_millis: u32) -> Value {
        let reply = self.call(
            "observe",
            json!({"operation":"observe","request":{
            "target":target,"after":after,"limit":16,"wait_millis":wait_millis}}),
            target["session"]["session_id"].as_str().unwrap(),
            None,
        );
        assert!(
            reply.ok,
            "real observation application failed; value={} output={} native_timings={} daemon_warnings={}",
            reply.value,
            reply.output,
            self.native_timings(),
            self.daemon_warnings()
        );
        assert_eq!(reply.value["kind"]["kind"], "observations");
        reply.value["kind"]["response"].clone()
    }

    fn confirmed_question(&self, prepared: &Value) -> (Value, Value, Option<String>) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut after = None;
        let mut target = prepared.clone();
        let mut question = None;
        loop {
            let page = self.observe_waiting(&target, after.as_deref(), 2_000);
            for item in page["observations"].as_array().unwrap() {
                match item["kind"]["kind"].as_str() {
                    Some("binding_confirmed") => {
                        let confirmation = &item["kind"];
                        assert_eq!(confirmation["open_id"], prepared["session"]["open_id"]);
                        let binding = &confirmation["binding"];
                        for field in ["session_id", "instance_id", "generation", "native_version"] {
                            assert_eq!(binding[field], prepared["session"][field]);
                        }
                        assert!(
                            binding["native_session_id"]
                                .as_str()
                                .is_some_and(|id| !id.is_empty())
                        );
                        if let Some(requested) =
                            prepared["session"]["requested_native_session_id"].as_str()
                        {
                            assert_eq!(binding["native_session_id"], requested);
                        }
                        target = json!({"state":"confirmed","session":binding});
                    }
                    Some("interaction")
                        if item["kind"]["interaction"]["kind"] == "question"
                            && item["kind"]["interaction"]["session_id"]
                                == prepared["session"]["session_id"]
                            && item["kind"]["interaction"]["generation"]
                                == prepared["session"]["generation"] =>
                    {
                        question = Some(item["kind"]["interaction"].clone());
                    }
                    _ => {}
                }
            }
            // Retain this page's successor even when returning immediately:
            // future live observations must not replay an earlier predecessor.
            after = page["next_after"].as_str().map(str::to_owned);
            if target["state"] == "confirmed"
                && let Some(question) = question.take()
            {
                return (target, question, after);
            }
            assert!(
                Instant::now() < deadline,
                "native confirmation and question must be canonically observed"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn answer(&self, target: &Value, question: &Value, generation: u64) -> Reply {
        self.call(
            "respond",
            json!({"operation":"respond","target":target,
            "response":{"response_id":"retained-answer","request_id":question["request_id"],
            "session_id":target["session"]["session_id"],"generation":generation,
            "value":{"kind":"answer","choice_id":"0","text":""}}}),
            target["session"]["session_id"].as_str().unwrap(),
            None,
        )
    }

    fn auth(&self, operation: &str, session_id: &str, sensitive: bool) -> Reply {
        let path = self.root.path().join("auth-request.json");
        // Auth route is not a HarnessRequest and cannot choose a method,
        // ownership fence, or positive native-inactivity assertion.
        let mut request = json!({"session_id":session_id,"instance_id":"offline-claude"});
        if sensitive {
            // There is no stdout command for sensitive interactions; asking for one is refused.
            request["sensitive_interaction"] = json!(true);
        }
        std::fs::write(&path, serde_json::to_vec(&request).unwrap()).unwrap();
        self.run(
            &self.config,
            &[
                "harness",
                "auth",
                operation,
                "--request",
                path.to_str().unwrap(),
            ],
        )
    }

    fn stop(&self) {
        let reply = self.run(&self.config, &["server", "stop", "--force", "--yes"]);
        assert!(
            reply.ok,
            "isolated daemon failed to stop; value={} output={} native_timings={}",
            reply.value,
            reply.output,
            self.native_timings()
        );
    }

    fn configure(&self, target: &Value, mutation_id: &str, setting: &Value) -> Reply {
        self.call(
            "configure",
            json!({"operation":"configure","request":{
                "target":target,"mutation_id":mutation_id,"setting":setting}}),
            target["session"]["session_id"].as_str().unwrap(),
            None,
        )
    }

    /// First turn on a fresh multi-turn session, returning the confirmed target and cursor.
    fn confirmed_first_turn(&self) -> (Value, Option<String>) {
        let prepared = self.open(SESSION, None);
        let first = self.send_turn(
            &prepared,
            "turn-1",
            "submit-1",
            "55555555-5555-4555-8555-000000000001",
        );
        assert_eq!(
            first.value["kind"]["kind"], "receipt",
            "first send: {}",
            first.value
        );
        let (confirmed, after) = self.await_terminal(&prepared, None, "submit-1");
        assert_eq!(confirmed["state"], "confirmed");
        (confirmed, after)
    }

    /// Wait until every registered daemon exited.
    fn await_daemon_exit(&self) {
        Self::await_exit(bcode_daemon_lifecycle::read_records(
            &self.root.path().join("state"),
        ));
    }

    fn await_exit(records: Vec<(std::path::PathBuf, bcode_daemon_lifecycle::DaemonRecord)>) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        for (_, record) in records {
            while runtime.block_on(bcode_daemon_lifecycle::classify_daemon_record(&record))
                != bcode_daemon_lifecycle::DaemonRecordClassification::UnreachableStale
            {
                assert!(Instant::now() < deadline, "daemon did not exit");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    /// Request an ordinary (non-forced) daemon stop and wait until the exact daemon exited,
    /// so its shutdown cleanup and execution lifetime release are complete.
    fn graceful_stop(&self) {
        let records = bcode_daemon_lifecycle::read_records(&self.root.path().join("state"));
        assert!(!records.is_empty(), "a running daemon must be registered");
        let reply = self.run(&self.config, &["server", "stop"]);
        assert!(reply.ok, "graceful daemon stop failed: {}", reply.output);
        Self::await_exit(records);
    }

    fn reconcile(&self, target: &Value) -> Reply {
        let binding = if target["state"] == "confirmed" {
            target["session"].clone()
        } else {
            Value::Null
        };
        self.call("reconcile", json!({"operation":"reconcile","request":{
            "session_id":target["session"]["session_id"],"generation":target["session"]["generation"],
            "open_id":target["session"].get("open_id"),"submission_id":"retained-submit","attempt_id":ATTEMPT,
            "binding":binding}}),target["session"]["session_id"].as_str().unwrap(),None)
    }
}

impl Drop for Cli {
    fn drop(&mut self) {
        stop_daemon::stop_daemon(
            self.isolate(&mut Command::new(env!("CARGO_BIN_EXE_bcode")), &self.config),
            &self.root.path().join("state"),
        );
    }
}

/// Publish and first-execute the daemon image `server start` will launch for `root`'s
/// state, untimed, as an installer does (`server prepare-image`).
///
/// Each state root gets its own image file, and the first execution of a new file waits
/// while the operating system validates it: on macOS, tens of seconds for this debug image
/// on a loaded machine, printing nothing. That is not daemon startup and must not count
/// against the startup budget or a CLI call's deadline; later starts reuse the image.
fn prepare_daemon_image(root: &Path, config: &Path) {
    let output = Command::new(env!("CARGO_BIN_EXE_bcode"))
        .env_clear()
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("PATH", "/usr/bin:/bin")
        .env("BCODE_CONFIG", config)
        .arg("--state-root")
        .arg(root.join("state"))
        .args(["server", "prepare-image"])
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "daemon image preparation failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

static REQUEST_FILES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn record_test_artifact(root: &Path) {
    use sha2::Digest as _;
    let mut source = std::fs::File::open(env!("CARGO_BIN_EXE_bcode")).unwrap();
    let mut hash = sha2::Sha256::new();
    let mut buffer = vec![0_u8; 65_536];
    loop {
        let n = source.read(&mut buffer).unwrap();
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    std::fs::write(
        root.join("test-artifact.sha256"),
        format!("{}\n", hex::encode(hash.finalize())),
    )
    .unwrap();
}

#[test]
#[allow(clippy::too_many_lines)] // One ordered journey; splitting it would hide the sequence.
fn managed_start_respond_stale_cancel_and_offline_bounded_history() {
    let cli = Cli::new("question");
    let binding = cli.open(SESSION, None);
    assert_eq!(
        cli.open(SESSION, None),
        binding,
        "retained open must reconcile"
    );
    let first = cli.send(&binding, "fixture-only");
    assert!(first.ok);
    assert_eq!(
        first.value["kind"]["kind"],
        "receipt",
        "first send response: failure={}",
        response_failure_label(&first.value)
    );
    let retry = cli.send(&binding, "fixture-only");
    assert!(retry.ok);
    assert_eq!(first.value, retry.value);
    assert!(!cli.send(&binding, "conflicting payload").ok);
    let (binding, question, live_after) = cli.confirmed_question(&binding);
    assert_eq!(question["kind"], "question");
    let generation = binding["session"]["generation"].as_u64().unwrap();
    assert!(!cli.answer(&binding, &question, generation + 1).ok);
    assert!(!cli.native.join("respond.effect").exists());
    let answer = cli.answer(&binding, &question, generation);
    assert!(
        answer.ok,
        "answer failed; value={} output={}",
        answer.value, answer.output
    );
    assert_eq!(
        answer.value["kind"]["kind"], "acknowledged",
        "answer did not acknowledge; value={} output={}",
        answer.value, answer.output
    );
    let again = cli.answer(&binding, &question, generation);
    assert!(
        again.ok,
        "answer retry failed; value={} output={}",
        again.value, again.output
    );
    assert_eq!(
        again.value["kind"]["kind"], "acknowledged",
        "answer retry did not reconcile; value={} output={}",
        again.value, again.output
    );
    assert!(!cli.native.join("respond.duplicate").exists());
    assert!(
        cli.native
            .join("answer-continuation-running.monotonic_ns")
            .exists(),
        "cancellation fixture must still have active native continuation after answer"
    );
    let cancel = cli.call(
        "cancel",
        json!({"operation":"interrupt","request":{
        "target":binding,"mutation_id":"retained-interrupt"}}),
        SESSION,
        None,
    );
    assert!(
        cancel.ok,
        "cancel failed; value={} output={}",
        cancel.value, cancel.output
    );
    assert_eq!(
        cancel.value["kind"]["kind"], "acknowledged",
        "cancel did not acknowledge; value={} output={}",
        cancel.value, cancel.output
    );
    assert!(cli.native.join("interrupt.effect").exists());
    // Drain and commit actual normalized observations before taking plugin offline.
    let _ = cli.observe(&binding, live_after.as_deref());
    let first_page = cli.run(
        &cli.config,
        &["harness", "history", SESSION, "--limit", "2"],
    );
    assert!(first_page.ok);
    let first_items = first_page.value["observations"].as_array().unwrap();
    assert_eq!(
        first_items.len(),
        2,
        "exercise a genuinely populated bounded page"
    );
    let cursor = first_page.value["next_after"].as_str().unwrap();
    let next_page = cli.run(
        &cli.config,
        &[
            "harness", "history", SESSION, "--after", cursor, "--limit", "2",
        ],
    );
    assert!(next_page.ok);
    for item in next_page.value["observations"].as_array().unwrap() {
        assert!(
            !first_items
                .iter()
                .any(|old| old["observation_id"] == item["observation_id"])
        );
    }
    cli.stop();
    let history = cli.run(
        &cli.offline,
        &["harness", "history", SESSION, "--limit", "2"],
    );
    assert!(
        history.ok,
        "canonical history must not require enabled native plugin; operation_ok={} failure={} startup_phases={}",
        history.ok,
        response_failure_label(&history.value),
        startup_phase_summary(cli.root.path())
    );
    assert!(history.value["observations"].as_array().unwrap().len() <= 2);
    assert_eq!(
        history.value["observations"], first_page.value["observations"],
        "offline history must retain the committed prefix"
    );
    assert!(history.value["completeness"].is_string());
}

#[cfg(feature = "static-bundled-default-agents-plugin")]
#[test]
fn the_conversations_agent_decides_native_approvals_without_asking() {
    let cli = Cli::new("approval");
    let binding = cli.open(SESSION, None);
    // The read-only Plan agent must refuse a native write on the user's behalf.
    let agent = cli.run(&cli.config, &["session", "set-agent", SESSION, "plan"]);
    assert!(agent.ok, "{} {}", agent.value, agent.output);
    let first = cli.send(&binding, "fixture-only");
    assert_eq!(first.value["kind"]["kind"], "receipt", "{}", first.value);
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut target = binding;
    let mut after = None;
    while !cli.native.join("approval-deny.effect").exists() {
        assert!(
            !cli.native.join("approval-allow.effect").exists(),
            "Plan must not allow a native write"
        );
        assert!(Instant::now() < deadline, "the agent policy never answered");
        let page = cli.observe_waiting(&target, after.as_deref(), 2_000);
        for item in page["observations"].as_array().unwrap() {
            if item["kind"]["kind"] == "binding_confirmed" {
                target = json!({"state":"confirmed","session":item["kind"]["binding"]});
            }
        }
        after = page["next_after"].as_str().map(str::to_owned).or(after);
    }
    assert!(!cli.native.join("approval-allow.effect").exists());
    // The native agent is told why, not just that it was denied.
    let message = std::fs::read_to_string(cli.native.join("approval-deny.message")).unwrap();
    assert!(
        !message.trim().is_empty() && message != "Request denied",
        "denial reason reached the native agent: {message}"
    );
    // The build agent may refuse too, for reasons of its own.
    assert!(message.contains("plan agent"), "{message}");
}

#[test]
fn native_frames_newer_than_the_adapter_never_end_the_conversation() {
    let cli = Cli::new("multi_turn");
    std::fs::write(cli.native.join("noisy"), "").unwrap();
    let (confirmed, mut after) = cli.confirmed_first_turn();
    let sent = cli.send_turn(
        &confirmed,
        "turn-2",
        "submit-2",
        "55555555-5555-4555-8555-000000000002",
    );
    assert_eq!(sent.value["kind"]["kind"], "receipt", "{}", sent.value);
    // Progress, keep-alive and unknown frames, a background task and a burst of streaming
    // deltas arrive mid-turn: the turn still completes on a connected native session.
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut tasks = Vec::new();
    loop {
        let page = cli.observe_waiting(&confirmed, after.as_deref(), 2_000);
        assert_ne!(
            page["status"]["connectivity"], "disconnected",
            "the native session stays connected; page={page}"
        );
        let mut terminal = false;
        for item in page["observations"].as_array().unwrap() {
            let kind = &item["kind"];
            if kind["kind"] == "subagent" {
                tasks.push(kind["status"].as_str().unwrap_or_default().to_owned());
            }
            terminal |= kind["kind"] == "execution"
                && kind["event"]["event"] == "submission_terminal"
                && kind["event"]["attempt"]["submission_id"] == "submit-2";
        }
        after = page["next_after"].as_str().map(str::to_owned);
        if terminal {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "turn-2 must complete; last page={page}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(cli.native.join("turn-2.effect").exists());
    assert_eq!(
        tasks,
        [
            "started a command: Type-check the crate",
            "command completed: Type-check the crate — no errors"
        ]
    );
    cli.stop();
}

#[test]
fn input_sent_mid_turn_is_queued_then_delivered_once_after_the_turn() {
    let cli = Cli::new("question");
    std::fs::remove_file(cli.native.join("hold-after-answer")).unwrap();
    std::fs::write(cli.native.join("finish-after-answer-seconds"), "4").unwrap();
    let binding = cli.open(SESSION, None);
    let first = cli.send(&binding, "fixture-only");
    assert_eq!(first.value["kind"]["kind"], "receipt", "{}", first.value);
    let (binding, question, after) = cli.confirmed_question(&binding);
    let generation = binding["session"]["generation"].as_u64().unwrap();
    let answer = cli.answer(&binding, &question, generation);
    assert_eq!(
        answer.value["kind"]["kind"], "acknowledged",
        "{}",
        answer.value
    );

    // The answered turn is still running: the follow-up is held, not refused as a conflict.
    let follow_up = cli.send_turn(
        &binding,
        "queued-follow-up",
        "22222222-2222-4222-8222-222222222222",
        "33333333-3333-4333-8333-333333333333",
    );
    assert!(follow_up.ok, "{} {}", follow_up.value, follow_up.output);
    assert_eq!(
        follow_up.value["kind"]["kind"], "receipt",
        "{}",
        follow_up.value
    );
    assert_eq!(
        follow_up.value["kind"]["response"]["state"], "accepted",
        "mid-turn input must be queued; value={}",
        follow_up.value
    );
    assert!(!cli.native.join("queued-follow-up.effect").exists());

    // Observing lets it go out once the turn ends, with no attached interactive client.
    let _ = cli.await_terminal(&binding, after, "22222222-2222-4222-8222-222222222222");
    assert!(cli.native.join("queued-follow-up.effect").exists());
    assert!(!cli.native.join("queued-follow-up.duplicate").exists());
    assert!(!cli.native.join("follow-up-during-turn.rejected").exists());
}

#[test]
fn default_setup_configuration_admits_sequential_foreground_turns() {
    const HOLD_MILLIS: u32 = 25_000;
    let cli = Cli::new("multi_turn");
    let prepared = cli.open(SESSION, None);
    let first = cli.send_turn(
        &prepared,
        "turn-1",
        "submit-1",
        "55555555-5555-4555-8555-000000000001",
    );
    assert_eq!(
        first.value["kind"]["kind"], "receipt",
        "first send: {}",
        first.value
    );
    let (confirmed, mut after) = cli.await_terminal(&prepared, None, "submit-1");
    assert_eq!(confirmed["state"], "confirmed");
    for turn in 2..=2 {
        let submission = format!("submit-{turn}");
        let reply = cli.send_turn(
            &confirmed,
            &format!("turn-{turn}"),
            &submission,
            &format!("55555555-5555-4555-8555-00000000000{turn}"),
        );
        assert_eq!(
            reply.value["kind"]["kind"], "receipt",
            "turn {turn} must be admitted after the previous foreground result; value={} output={}",
            reply.value, reply.output
        );
        after = cli.await_terminal(&confirmed, after, &submission).1;
        assert!(cli.native.join(format!("turn-{turn}.effect")).exists());
    }
    // A held observation waits for native output without blocking submission: the next
    // turn is admitted while it is held, and its output releases the page before the wait ends.
    let (held, elapsed) = std::thread::scope(|scope| {
        let observer = scope.spawn(|| {
            let started = Instant::now();
            let page = cli.observe_waiting(&confirmed, after.as_deref(), HOLD_MILLIS);
            (page, started.elapsed())
        });
        std::thread::sleep(Duration::from_secs(8));
        let reply = cli.send_turn(
            &confirmed,
            "turn-3",
            "submit-3",
            "55555555-5555-4555-8555-000000000003",
        );
        assert_eq!(
            reply.value["kind"]["kind"], "receipt",
            "submission must not queue behind a held observation; value={} output={}",
            reply.value, reply.output
        );
        observer.join().unwrap()
    });
    assert!(
        held["observations"]
            .as_array()
            .is_some_and(|items| !items.is_empty()),
        "native output must release the held page; page={held}"
    );
    assert!(
        elapsed < Duration::from_millis(u64::from(HOLD_MILLIS)),
        "held page returned only at its deadline ({elapsed:?})"
    );
    let held_terminal = held["observations"].as_array().unwrap().iter().any(|item| {
        item["kind"]["event"]["event"] == "submission_terminal"
            && item["kind"]["event"]["attempt"]["submission_id"] == "submit-3"
    });
    if !held_terminal {
        let _ = cli.await_terminal(
            &confirmed,
            held["next_after"].as_str().map(str::to_owned),
            "submit-3",
        );
    }
    assert!(cli.native.join("turn-3.effect").exists());
    assert!(!cli.native.join("unexpected-user.rejected").exists());
    cli.stop();
}

#[test]
fn clean_daemon_restart_recovers_released_session_and_admits_next_turn() {
    let cli = Cli::new("multi_turn");
    let (confirmed, _) = cli.confirmed_first_turn();
    // A clean stop closes the native transport and retains exact release evidence.
    cli.graceful_stop();
    let restarted = cli.run(&cli.config, &["server", "start"]);
    assert!(restarted.ok, "daemon restart failed: {}", restarted.output);
    let recovered = cli.run(
        &cli.config,
        &[
            "harness",
            "recover",
            SESSION,
            "--instance",
            "offline-claude",
            "--generation",
            "1",
            "--recovery-id",
            "recover-after-restart",
        ],
    );
    assert!(
        recovered.ok,
        "explicit recovery must resume the released native session; value={} output={}",
        recovered.value, recovered.output
    );
    assert_eq!(
        recovered.value["kind"]["kind"], "opened",
        "{}",
        recovered.value
    );
    let binding = recovered.value["kind"]["response"].clone();
    assert_eq!(binding["generation"], 2, "recovery fences a new generation");
    assert_eq!(
        binding["native_session_id"], confirmed["session"]["native_session_id"],
        "recovery resumes the exact native conversation, never a new one"
    );
    assert!(
        cli.native.join("launch-1").exists(),
        "resume starts exactly one new native process"
    );
    assert!(
        !cli.native.join("turn-1.duplicate").exists(),
        "recovery never replays prior input"
    );
    let resumed = json!({"state":"confirmed","session":binding});
    let reply = cli.send_turn(
        &resumed,
        "turn-2",
        "submit-2",
        "55555555-5555-4555-8555-000000000002",
    );
    assert_eq!(
        reply.value["kind"]["kind"], "receipt",
        "recovered session must admit the next turn; value={} output={}",
        reply.value, reply.output
    );
    let _ = cli.await_terminal(&resumed, None, "submit-2");
    assert!(cli.native.join("turn-2.effect").exists());
    // The released generation can no longer deliver anything.
    let stale = cli.send_turn(
        &confirmed,
        "turn-3",
        "submit-3",
        "55555555-5555-4555-8555-000000000003",
    );
    assert!(
        !stale.ok,
        "stale generation must be refused: {}",
        stale.value
    );
    assert!(!cli.native.join("turn-3.effect").exists());
    cli.stop();
}

/// A native process that dies mid-turn reports no end of that turn. Its daemon must still
/// release the transport and stop when idle, and input sent meanwhile waits for the resumed
/// conversation instead of going to the dead process.
#[test]
fn a_native_process_that_dies_mid_turn_lets_its_daemon_stop_and_keeps_queued_input() {
    let cli = Cli::new("multi_turn");
    let mut settings = std::fs::read_to_string(&cli.config).unwrap();
    settings.push_str("\n[daemon]\nidle_shutdown_after_secs = 15\n");
    std::fs::write(&cli.config, settings).unwrap();
    let (confirmed, mut after) = cli.confirmed_first_turn();
    std::fs::write(cli.native.join("crash-on"), "turn-2").unwrap();
    let crashed = cli.send_turn(
        &confirmed,
        "turn-2",
        "submit-2",
        "55555555-5555-4555-8555-000000000002",
    );
    assert_eq!(
        crashed.value["kind"]["kind"], "receipt",
        "{}",
        crashed.value
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let page = cli.observe_waiting(&confirmed, after.as_deref(), 2_000);
        if page["status"]["connectivity"] == "disconnected" {
            break;
        }
        after = page["next_after"].as_str().map(str::to_owned);
        assert!(
            Instant::now() < deadline,
            "the dead native process must be reported; last page={page}"
        );
    }
    let records = bcode_daemon_lifecycle::read_records(&cli.root.path().join("state"));
    assert!(!records.is_empty(), "the daemon must still be registered");
    let held = cli.send_turn(
        &confirmed,
        "turn-3",
        "submit-3",
        "55555555-5555-4555-8555-000000000003",
    );
    assert_eq!(
        held.value["kind"]["response"]["state"], "accepted",
        "input for a dead native process must be queued: {} {}",
        held.value, held.output
    );
    Cli::await_exit(records);
    assert!(!cli.native.join("turn-3.effect").exists());

    let restarted = cli.run(&cli.config, &["server", "start"]);
    assert!(restarted.ok, "daemon restart failed: {}", restarted.output);
    let recovered = cli.run(
        &cli.config,
        &[
            "harness",
            "recover",
            SESSION,
            "--instance",
            "offline-claude",
            "--generation",
            "1",
            "--recovery-id",
            "recover-after-native-exit",
        ],
    );
    assert_eq!(
        recovered.value["kind"]["kind"], "opened",
        "value={} output={}",
        recovered.value, recovered.output
    );
    let resumed = json!({"state":"confirmed","session":recovered.value["kind"]["response"]});
    let _ = cli.await_terminal(&resumed, None, "submit-3");
    assert!(cli.native.join("turn-3.effect").exists());
    assert!(!cli.native.join("turn-3.duplicate").exists());
    assert!(
        !cli.native.join("turn-2.duplicate").exists(),
        "the interrupted input must not be replayed"
    );
    cli.stop();
}

/// The daemon a user started must stay stoppable after the configuration changed.
#[test]
fn a_daemon_stops_for_a_caller_whose_configuration_changed() {
    let cli = Cli::new("cancel");
    for stop in [
        &["server", "stop-if-idle"][..],
        &["server", "stop"],
        &["server", "stop", "--force", "--yes"],
    ] {
        let started = cli.run(&cli.config, &["server", "start"]);
        assert!(started.ok, "{}", started.output);
        // The changed configuration selects other plugins than the daemon runs. Its status is
        // still told, and nothing replaces the daemon before it is stopped.
        let told = cli.run(&cli.offline, &["server", "status"]);
        assert!(told.ok, "{}", told.output);
        let stopped = cli.run(&cli.offline, stop);
        assert!(stopped.ok, "{stop:?}: {}", stopped.output);
        cli.await_daemon_exit();
    }
}

/// A registered installation (rather than one written into a configuration file) is closed
/// and released on a clean stop and resumed after restart: every native call outside a
/// client's own operation still sees the registration.
#[cfg(feature = "static-bundled-harness-plugin")]
#[test]
fn registered_installation_is_released_on_stop_and_resumed_after_restart() {
    let cli = Cli::registered("multi_turn");
    let (confirmed, _) = cli.confirmed_first_turn();
    cli.graceful_stop();
    let restarted = cli.run(&cli.config, &["server", "start"]);
    assert!(restarted.ok, "daemon restart failed: {}", restarted.output);
    let resumed = cli.recover_registered("1");
    assert_eq!(resumed["session"]["generation"], 2);
    assert_eq!(
        resumed["session"]["native_session_id"],
        confirmed["session"]["native_session_id"]
    );
    cli.complete_turn(&resumed, 2);
    cli.stop();
}

/// Whoever comes while an ended agent is resumed waits for it: a message sent then must not go to
/// Bcode's own agent, which would work in the same session beside the resumed one.
#[cfg(feature = "static-bundled-harness-plugin")]
#[test]
fn a_message_sent_while_another_window_resumes_the_agent_goes_to_nobody_else() {
    let cli = Cli::registered("multi_turn");
    let _ = cli.confirmed_first_turn();
    cli.graceful_stop();
    std::fs::write(cli.native.join("hold-resume"), "").unwrap();
    let resumed = std::thread::scope(|windows| {
        let first = windows.spawn(|| cli.recover_registered("1"));
        cli.await_mark("resume-held");
        let second = cli.run(&cli.config, &["send", SESSION, "who gets this"]);
        // Also when an assertion fails, so that the first window ends.
        std::fs::write(cli.native.join("release-resume"), "").unwrap();
        assert!(!second.ok, "{}", second.output);
        assert!(second.output.contains("starting"), "{}", second.output);
        first.join().unwrap()
    });
    assert_eq!(resumed["session"]["generation"], 2);
    cli.complete_turn(&resumed, 2);
    let history = cli.run(&cli.config, &["harness", "history", SESSION]);
    assert!(history.ok, "{}", history.output);
    assert!(!history.output.contains("who gets this"));
    cli.stop();
}

/// A resume that cannot succeed because the user is signed out changes nothing, so that the same
/// session goes on after the user has signed in.
#[cfg(feature = "static-bundled-harness-plugin")]
#[test]
fn a_session_goes_on_after_a_resume_that_failed_because_nobody_was_signed_in() {
    let cli = Cli::registered("multi_turn");
    let (confirmed, _) = cli.confirmed_first_turn();
    cli.graceful_stop();
    let signed_out = cli.native.join("auth-login-required");
    std::fs::write(&signed_out, "offline-expired").unwrap();
    for _ in 0..2 {
        let refused = cli.recover("1");
        assert!(!refused.ok, "{}", refused.output);
        assert!(refused.output.contains("signed"), "{}", refused.output);
    }
    std::fs::remove_file(signed_out).unwrap();
    // The ownership is still the first one: no attempt was recorded.
    let resumed = cli.recover_registered("1");
    assert_eq!(resumed["session"]["generation"], 2);
    assert_eq!(
        resumed["session"]["native_session_id"],
        confirmed["session"]["native_session_id"]
    );
    cli.complete_turn(&resumed, 2);
    cli.stop();
}

/// Setup saves an upgraded installation again while a resumed conversation of it runs. That
/// conversation goes on, closes and resumes, in the same daemon and in a later one.
#[cfg(feature = "static-bundled-harness-plugin")]
#[test]
fn a_resumed_session_goes_on_after_its_registered_installation_was_upgraded() {
    let cli = Cli::registered("multi_turn");
    let _ = cli.confirmed_first_turn();
    cli.graceful_stop();
    let restarted = cli.run(&cli.config, &["server", "start"]);
    assert!(restarted.ok, "daemon restart failed: {}", restarted.output);
    let resumed = cli.recover_registered("1");
    cli.register("9.9.9 (Claude Code)");
    cli.complete_turn(&resumed, 2);
    let closed = cli.call(
        "close",
        json!({"operation":"close","request":{"target":resumed,"mutation_id":"close-2"}}),
        SESSION,
        None,
    );
    assert_eq!(
        closed.value["kind"]["kind"], "acknowledged",
        "{} {}",
        closed.value, closed.output
    );
    // The closed process of the version before does not stand in the way.
    cli.register("9.9.10 (Claude Code)");
    let again = cli.recover_registered("2");
    assert_eq!(again["session"]["generation"], 3);
    cli.register("9.9.11 (Claude Code)");
    cli.graceful_stop();
    let restarted = cli.run(&cli.config, &["server", "start"]);
    assert!(restarted.ok, "daemon restart failed: {}", restarted.output);
    let released = cli.recover_registered("3");
    assert_eq!(released["session"]["generation"], 4);
    cli.stop();
}

#[cfg(feature = "static-bundled-harness-plugin")]
impl Cli {
    /// Resume the registered session after `generation`, and return what it is now.
    fn recover_registered(&self, generation: &str) -> Value {
        let recovered = self.recover(generation);
        assert!(
            recovered.ok,
            "a registered installation must be resumable; value={} output={}",
            recovered.value, recovered.output
        );
        json!({"state":"confirmed","session":recovered.value["kind"]["response"]})
    }

    fn recover(&self, generation: &str) -> Reply {
        let id = format!("recover-registered-{generation}");
        self.run(
            &self.config,
            &[
                "harness",
                "recover",
                SESSION,
                "--instance",
                "offline-claude",
                "--generation",
                generation,
                "--recovery-id",
                &id,
            ],
        )
    }

    fn complete_turn(&self, target: &Value, turn: u8) {
        let submission = format!("submit-{turn}");
        let reply = self.send_turn(
            target,
            &format!("turn-{turn}"),
            &submission,
            &format!("55555555-5555-4555-8555-{turn:012}"),
        );
        assert_eq!(
            reply.value["kind"]["kind"], "receipt",
            "{} {}",
            reply.value, reply.output
        );
        let _ = self.await_terminal(target, None, &submission);
        assert!(self.native.join(format!("turn-{turn}.effect")).exists());
    }

    /// Start a session of the only harness, as somebody would who knows just the tool's name.
    fn start_unattended(&self, message: &str) -> String {
        let started = self.start_with("--model=Claude Fixture", message);
        assert!(started.ok, "{} {}", started.output, self.daemon_warnings());
        started.value["session_id"].as_str().unwrap().to_owned()
    }

    fn start_with(&self, model: &str, message: &str) -> Reply {
        let directory = self.root.path().to_str().unwrap();
        self.run(
            &self.config,
            &[
                "session",
                "start",
                "--harness=claude-code",
                model,
                "--name=Unattended",
                "--cwd",
                directory,
                "--json",
                message,
            ],
        )
    }

    /// Wait until the session's canonical harness history satisfies `wanted`.
    fn await_history(&self, session: &str, wanted: impl Fn(&Value, &[Value]) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let mut after: Option<String> = None;
            let mut observations = Vec::new();
            let mut latest_status = Value::Null;
            let mut last_output;
            loop {
                let mut args = vec!["harness", "history", session, "--limit", "64"];
                if let Some(cursor) = after.as_deref() {
                    args.extend(["--after", cursor]);
                }
                let page = self.run(&self.config, &args);
                last_output = page.output;
                if !page.ok {
                    break;
                }
                if let Some(items) = page.value["observations"].as_array() {
                    observations.extend(items.iter().cloned());
                }
                if page.value["status"]["connectivity"] != "unknown" {
                    latest_status = page.value["status"].clone();
                }
                let next = page.value["next_after"].as_str().map(str::to_owned);
                if next.is_none() || next == after {
                    break;
                }
                after = next;
            }
            if (!latest_status.is_null() || !observations.is_empty())
                && wanted(&latest_status, &observations)
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "status={latest_status} observations={} last={last_output}",
                observations.len()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Wait until the session does `wanted`, as `bcode session activity` tells it.
    fn await_activity(&self, session: &str, wanted: impl Fn(&[&str]) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let activity = self.run(&self.config, &["session", "activity", session, "--json"]);
            let states = activity.value["own"]["states"].as_array().cloned();
            let states = states.unwrap_or_default();
            let states: Vec<_> = states.iter().filter_map(Value::as_str).collect();
            if wanted(&states) {
                return;
            }
            assert!(Instant::now() < deadline, "{}", activity.output);
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn await_effect(&self, name: &str) {
        self.await_mark(&format!("{name}.effect"));
    }

    /// What the daemon noted about waits for usage limits: the stored waits, and its log.
    fn limit_waits(&self) -> String {
        let mut noted = String::new();
        let mut directories = vec![self.root.path().to_path_buf()];
        while let Some(directory) = directories.pop() {
            for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
                let path = entry.path();
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    directories.push(path);
                } else if path
                    .extension()
                    .is_some_and(|kind| kind == "log" || kind == "json")
                {
                    let text = std::fs::read_to_string(&path).unwrap_or_default();
                    for line in text.lines().filter(|line| {
                        line.contains("usage limit") || line.contains("\"continue_at_ms\"")
                    }) {
                        noted.push_str(line);
                        noted.push('\n');
                    }
                }
            }
        }
        noted
    }

    fn await_mark(&self, name: &str) {
        // An agent that says nothing is asked after a minute, and has some time to answer.
        let deadline = Instant::now() + Duration::from_secs(150);
        while !self.native.join(name).exists() {
            assert!(
                Instant::now() < deadline,
                "{name} never happened\n{}",
                self.limit_waits()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[cfg(feature = "static-bundled-harness-plugin")]
fn at_rest(states: &[&str]) -> bool {
    !states.is_empty()
        && !states.iter().any(|state| {
            state.ends_with("_wait") || ["running", "queued", "unknown"].contains(state)
        })
}

#[test]
#[cfg(feature = "static-bundled-harness-plugin")]
fn a_harness_works_on_messages_without_a_terminal_also_after_its_daemon_ended() {
    let cli = Cli::registered("multi_turn");
    let session = cli.start_unattended("turn-1");
    cli.await_effect("turn-1");
    cli.await_activity(&session, at_rest);
    let send = |message: &str| {
        let sent = cli.run(&cli.config, &["send", &session, message, "--json"]);
        assert!(sent.ok, "{} {}", sent.output, cli.daemon_warnings());
        cli.await_effect(message);
        cli.await_activity(&session, at_rest);
    };
    send("turn-2");
    cli.stop();
    cli.await_daemon_exit();
    // What moves to another computer: the sessions, and which daemons ran them.
    let state = cli.root.path().join("state");
    let moved = cli.root.path().join("moved");
    std::fs::create_dir(&moved).unwrap();
    for kept in ["sessions", "daemon-execution-lifetimes", "plugins"] {
        std::fs::rename(state.join(kept), moved.join(kept)).unwrap();
    }
    std::fs::remove_dir_all(&state).unwrap();
    std::fs::rename(&moved, &state).unwrap();
    // On its own, because a daemon can take most of a command's time here to start.
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let started = cli.run(&cli.config, &["server", "start"]);
        if started.ok {
            break;
        }
        assert!(Instant::now() < deadline, "{}", started.output);
        std::thread::sleep(Duration::from_millis(100));
    }
    send("turn-3");
    let refused = cli.run(&cli.config, &["send", &session, "turn-4", "--steering"]);
    assert!(!refused.ok && refused.output.contains("--steering"));
    cli.stop();
}

/// A person in another directory than the session.
#[cfg(feature = "static-bundled-harness-plugin")]
struct Elsewhere<'a>(&'a Cli, PathBuf);

#[cfg(feature = "static-bundled-harness-plugin")]
impl<'a> Elsewhere<'a> {
    fn new(cli: &'a Cli) -> Self {
        let directory = cli.root.path().join("elsewhere");
        std::fs::create_dir(&directory).unwrap();
        Self(cli, directory)
    }

    fn run(&self, args: &[&str]) -> Reply {
        let mut command = Command::new(env!("CARGO_BIN_EXE_bcode"));
        let output = self
            .0
            .isolate(&mut command, &self.0.config)
            .current_dir(&self.1)
            .args(args)
            .output()
            .unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        Reply {
            ok: output.status.success(),
            value: serde_json::from_str(&stdout).unwrap_or(Value::Null),
            output: stdout + &String::from_utf8(output.stderr).unwrap(),
        }
    }

    /// The one permission that waits, as `bcode permission list` tells it.
    fn waiting(&self, session: &str) -> Value {
        self.0
            .await_activity(session, |states| states.contains(&"permission_wait"));
        let listed = self.run(&["permission", "list", "--json"]);
        let [permission] = listed.value.as_array().unwrap().as_slice() else {
            panic!("one permission waits: {}", listed.output);
        };
        assert_eq!(permission["session_id"], session);
        permission.clone()
    }
}

/// The client that opened the session is gone. What its native agent asks is still shown and
/// answered by a short id from any directory, also after a daemon restart resumed the
/// conversation at another generation.
#[test]
#[cfg(feature = "static-bundled-harness-plugin")]
fn a_native_approval_is_listed_and_decided_by_its_id_from_any_directory() {
    let cli = Cli::registered("multi_turn");
    for oracle in ["rich-output", "approve-turn-1", "approve-turn-2"] {
        std::fs::write(cli.native.join(oracle), "enabled").unwrap();
    }
    let person = Elsewhere::new(&cli);
    let session = cli.start_unattended("turn-1");
    let first = person.waiting(&session);
    assert_eq!(first["tool_name"], "Read");
    assert_eq!(
        first["arguments_json"],
        r#"{"file_path":"/fixture/notes.txt"}"#
    );
    let id = first["permission_id"].as_str().unwrap();
    let listed = person.run(&["permission", "list"]);
    assert!(listed.output.contains(id) && listed.output.contains("/fixture/notes.txt"));
    let approved = person.run(&["permission", "approve", id]);
    assert!(approved.ok, "{} {}", approved.output, cli.daemon_warnings());
    cli.await_effect("approved-turn-1");
    cli.await_activity(&session, at_rest);
    // Nothing waits any more, and an old id decides nothing.
    let listed = person.run(&["permission", "list", "--json"]);
    assert_eq!(listed.value, json!([]));
    assert!(!person.run(&["permission", "approve", id]).ok);

    cli.stop();
    cli.await_daemon_exit();
    let started = cli.run(&cli.config, &["server", "start"]);
    assert!(started.ok, "{}", started.output);
    let sent = cli.run(&cli.config, &["send", &session, "turn-2", "--json"]);
    assert!(sent.ok, "{} {}", sent.output, cli.daemon_warnings());
    let second = person.waiting(&session);
    assert_eq!(second["native_request"]["generation"], 2);
    let id = second["permission_id"].as_str().unwrap();
    let denied = person.run(&["permission", "deny", id]);
    assert!(denied.ok, "{} {}", denied.output, cli.daemon_warnings());
    let deadline = Instant::now() + Duration::from_secs(60);
    while !cli.native.join("approve-turn-2.denied").exists() {
        assert!(Instant::now() < deadline, "the denial never arrived");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!cli.native.join("approved-turn-2.effect").exists());
    cli.stop();
}

/// The low-level answer with the harness's own ids, for scripts that have them.
#[test]
#[cfg(feature = "static-bundled-harness-plugin")]
fn a_native_approval_is_answered_with_its_native_ids() {
    let cli = Cli::registered("multi_turn");
    for oracle in ["rich-output", "approve-turn-1"] {
        std::fs::write(cli.native.join(oracle), "enabled").unwrap();
    }
    let person = Elsewhere::new(&cli);
    let session = cli.start_unattended("turn-1");
    cli.await_activity(&session, |states| states.contains(&"permission_wait"));
    let history = cli.run(&cli.config, &["harness", "history", &session]);
    let mut target = Value::Null;
    let mut interaction = Value::Null;
    let mut unread = vec![&history.value];
    while let Some(value) = unread.pop() {
        if value["kind"] == "binding_confirmed" {
            target = json!({"state":"confirmed","session":value["binding"]});
        }
        if value["kind"] == "interaction" {
            interaction = value["interaction"].clone();
        }
        unread.extend(value.as_array().into_iter().flatten());
        unread.extend(
            value
                .as_object()
                .into_iter()
                .flat_map(|fields| fields.values()),
        );
    }
    let request = json!({"session_id":session,"parent_session_id":null,
        "assistance_destination_session_id":null,
        "harness":{"schema_version":1,"request_id":"by-hand","instance":cli.instance,
            "kind":{"operation":"respond","target":target,
                "response":{"response_id":"by-hand","request_id":interaction["request_id"],
                    "session_id":session,"generation":interaction["generation"],
                    "value":{"kind":"approval","approved":true}}}}});
    let path = cli.root.path().join("by-hand.json");
    std::fs::write(&path, serde_json::to_vec(&request).unwrap()).unwrap();
    let answer = ["harness", "respond", "--request", path.to_str().unwrap()];
    let answered = person.run(&answer);
    assert!(answered.ok, "{} {}", answered.output, cli.daemon_warnings());
    cli.await_effect("approved-turn-1");
    cli.stop();
}

/// What a native agent asks as a question is listed with its choices and answered like the
/// questions of Bcode's own tools.
#[test]
#[cfg(feature = "static-bundled-harness-plugin")]
fn a_native_question_is_listed_and_answered_from_any_directory() {
    let cli = Cli::registered("question");
    let person = Elsewhere::new(&cli);
    let session = cli.start_unattended("fixture-only");
    cli.await_activity(&session, |states| states.contains(&"input_wait"));
    let listed = person.run(&["interaction", "list", "--json"]);
    let [question] = listed.value.as_array().unwrap().as_slice() else {
        panic!("one question waits: {}", listed.output);
    };
    let request = &question["request"];
    assert_eq!(question["session_id"], session);
    assert_eq!(request["payload"]["question"], "Choose fixture mode");
    let safe = &request["payload"]["choices"][0];
    assert_eq!(safe["label"], "safe");
    let payload = person.1.join("answer.json");
    std::fs::write(&payload, json!({ "choice": safe["id"] }).to_string()).unwrap();
    let answered = person.run(&[
        "interaction",
        "respond",
        request["exchange_id"].as_str().unwrap(),
        "--payload",
        payload.to_str().unwrap(),
    ]);
    assert!(answered.ok, "{} {}", answered.output, cli.daemon_warnings());
    cli.await_effect("respond");
    let listed = person.run(&["interaction", "list", "--json"]);
    assert_eq!(listed.value, json!([]));
    cli.stop();
}

/// An external agent without a question tool of its own asks with Bcode's. The question is listed
/// and answered like a native one, and its form closes when the agent withdraws the call.
#[test]
#[cfg(all(
    feature = "static-bundled-harness-plugin",
    feature = "static-bundled-antigravity-harness-plugin",
    feature = "static-bundled-question-plugin"
))]
fn a_question_of_bcodes_tool_is_answered_or_closes_with_its_call() {
    let cli = Cli::antigravity();
    let person = Elsewhere::new(&cli);
    let question = json!({"questions":[{"question":"Which way?",
        "options":[{"label":"Left"},{"label":"Right"}]}]});
    let listed = || person.run(&["interaction", "list", "--json"]);
    let asked = |session: &str| {
        cli.await_activity(session, |states| states.contains(&"input_wait"));
        let open = listed();
        let [asked] = open.value.as_array().unwrap().as_slice() else {
            panic!("one question waits: {}", open.output);
        };
        assert_eq!(asked["session_id"], session);
        assert_eq!(
            asked["request"]["payload"]["questions"][0]["question"],
            "Which way?"
        );
        asked["request"]["exchange_id"].as_str().unwrap().to_owned()
    };

    let started = cli.run(
        &cli.config,
        &[
            "session",
            "start",
            "--harness=offline-agy",
            "--model=gemini-4-neon-high",
            "--cwd",
            cli.root.path().to_str().unwrap(),
            "--json",
            &format!("TRIGGER_MCP_WITHDRAWN_CALL:question:{question}"),
        ],
    );
    assert!(started.ok, "{} {}", started.output, cli.daemon_warnings());
    let session = started.value["session_id"].as_str().unwrap();
    asked(session);
    std::fs::write(cli.native.join("WITHDRAW_CALL"), "").unwrap();
    // The turn goes on, so that only the end of the call can close the form.
    cli.await_activity(session, |states| {
        assert!(!at_rest(states), "the turn ended: {states:?}");
        !states.contains(&"input_wait")
    });
    assert_eq!(listed().value, json!([]));
    std::fs::write(cli.native.join("END_TURN"), "").unwrap();
    cli.await_activity(session, at_rest);

    let message = format!("TRIGGER_MCP_CALL:question:{question}");
    let sent = cli.run(&cli.config, &["send", session, &message, "--json"]);
    assert!(sent.ok, "{} {}", sent.output, cli.daemon_warnings());
    let exchange = asked(session);
    let payload = person.1.join("answer.json");
    std::fs::write(
        &payload,
        r#"{"status":"answered","questions":[{"question_index":0,"selected":["Right"]}]}"#,
    )
    .unwrap();
    let answered = person.run(&[
        "interaction",
        "respond",
        &exchange,
        "--payload",
        payload.to_str().unwrap(),
    ]);
    assert!(answered.ok, "{} {}", answered.output, cli.daemon_warnings());
    cli.await_activity(session, at_rest);
    assert_eq!(listed().value, json!([]));
    let history = cli.run(&cli.config, &["harness", "history", session]);
    assert!(
        history.output.contains("MCP_OK:False"),
        "{}",
        history.output
    );
    assert!(history.output.contains("Right"), "{}", history.output);
    cli.stop();
}

#[test]
#[cfg(feature = "static-bundled-harness-plugin")]
fn an_agent_that_worked_by_itself_takes_the_next_message_of_every_client() {
    let cli = Cli::registered("multi_turn");
    std::fs::write(cli.native.join("wakes-by-itself"), "").unwrap();
    let session = cli.start_unattended("turn-1");
    // Every message comes from a client of its own, while those of earlier ones are still attached.
    for turn in 1..=3 {
        cli.await_effect(&format!("woke-turn-{turn}"));
        let message = format!("turn-{}", turn + 1);
        let sent = cli.run(&cli.config, &["send", &session, &message, "--json"]);
        assert!(sent.ok, "{} {}", sent.output, cli.daemon_warnings());
        cli.await_effect(&message);
        assert!(!cli.native.join(format!("{message}.duplicate")).exists());
    }
    cli.stop();
}

#[test]
#[cfg(feature = "static-bundled-harness-plugin")]
fn a_session_comes_to_rest_after_background_work_with_and_without_a_turn_of_its_own() {
    // `noisy` ends a background task within the turn, so that no turn follows for it.
    for oracle in ["wakes-by-itself", "noisy"] {
        let cli = Cli::registered("multi_turn");
        std::fs::write(cli.native.join(oracle), "").unwrap();
        let session = cli.start_unattended("turn-1");
        cli.await_effect("turn-1");
        cli.await_activity(&session, at_rest);
        cli.stop();
    }
}

#[test]
#[cfg(feature = "static-bundled-harness-plugin")]
fn a_turn_that_the_agent_began_by_itself_can_be_cancelled() {
    let cli = Cli::registered("multi_turn");
    for oracle in ["wakes-by-itself", "works-until-interrupted"] {
        std::fs::write(cli.native.join(oracle), "").unwrap();
    }
    let session = cli.start_unattended("turn-1");
    cli.await_mark("at-work-by-itself.monotonic_ns");
    cli.await_activity(&session, |states| states.contains(&"running"));
    // Longer than a turn is waited for after a background task.
    std::thread::sleep(Duration::from_secs(12));
    let sent = cli.run(&cli.config, &["send", &session, "turn-2", "--json"]);
    assert!(sent.ok, "{} {}", sent.output, cli.daemon_warnings());
    assert_eq!(sent.value["queued"], true, "{}", sent.output);
    std::fs::remove_file(cli.native.join("wakes-by-itself")).unwrap();
    let cancelled = cli.run(&cli.config, &["cancel", &session]);
    assert!(cancelled.ok, "{}", cancelled.output);
    cli.await_effect("interrupt");
    cli.await_effect("turn-2");
    cli.await_activity(&session, at_rest);
    cli.stop();
}

#[test]
#[cfg(feature = "static-bundled-harness-plugin")]
fn a_queued_message_outlasts_a_turn_that_the_agent_began_by_itself() {
    let cli = Cli::registered("multi_turn");
    std::fs::write(cli.native.join("works-on-by-itself"), "").unwrap();
    let session = cli.start_unattended("turn-1");
    cli.await_effect("turn-1");
    let sent = cli.run(&cli.config, &["send", &session, "turn-2", "--json"]);
    assert!(sent.ok, "{} {}", sent.output, cli.daemon_warnings());
    assert_eq!(sent.value["queued"], true, "{}", sent.output);
    std::fs::write(cli.native.join("end-turn"), "").unwrap();
    cli.await_effect("worked-on-turn-1");
    cli.await_effect("turn-2");
    assert!(!cli.native.join("turn-2.duplicate").exists());
    cli.stop();
}

/// Turns that a usage limit ended, by what tells of it (see `end_at_limit` of the fixture).
#[test]
#[cfg(feature = "static-bundled-harness-plugin")]
fn an_agent_takes_the_next_message_however_its_turn_ended() {
    let cli = Cli::registered("multi_turn");
    let started = cli.run(&cli.config, &["server", "start"]);
    assert!(started.ok, "{}", started.output);
    let send_next = |how: &str| {
        let [first, next] = ["first", "next"].map(|which| format!("turn-{which}-{how}"));
        let [first, next] = [first, next].map(|turn| turn.replace(' ', "-"));
        std::fs::write(cli.native.join(format!("ends-{first}")), how).unwrap();
        let session = cli.start_unattended(&first);
        cli.await_effect(&first);
        // Wait deterministically for the daemon to commit the turn end, process exit, or
        // usage-limit reply rather than sleeping a fixed duration.
        let parts: Vec<&str> = how.split_whitespace().collect();
        cli.await_history(&session, |status, observations| {
            if parts.contains(&"exit") {
                status["connectivity"] == "disconnected"
            } else if parts.contains(&"idle") {
                observations.iter().any(|item| {
                    item["kind"]["kind"] == "status" && item["kind"]["status"]["activity"] == "idle"
                })
            } else {
                observations.iter().any(|item| {
                    item["kind"]["kind"] == "text"
                        && item["kind"]["text"] == "You've hit your session limit"
                })
            }
        });
        let sent = cli.run(&cli.config, &["send", &session, &next, "--json"]);
        assert!(sent.ok, "{how}: {} {}", sent.output, cli.daemon_warnings());
        (next, sent.value["queued"].as_bool())
    };
    // Run the CLI-heavy setups serially so the seven cases never contend on the per-CLI
    // process deadline under load.
    for how in [
        "result idle",
        "late idle",
        "late idle task",
        "result idle exit task",
        "exit",
    ] {
        let (next, queued) = send_next(how);
        assert_eq!(queued, Some(false), "{how}");
        cli.await_effect(&next);
        assert!(
            !cli.native.join(format!("{next}.duplicate")).exists(),
            "{how}"
        );
    }
    // Nothing tells of the end, so the agent is asked first. Queue both serially, then let
    // the daemon run their silence waits concurrently while we only watch effect files.
    let pending: Vec<_> = ["limit", "limit task"]
        .into_iter()
        .map(|how| {
            let (next, queued) = send_next(how);
            assert_eq!(queued, Some(true), "{how}");
            (how, next)
        })
        .collect();
    for (how, next) in pending {
        cli.await_effect(&next);
        assert!(
            !cli.native.join(format!("{next}.duplicate")).exists(),
            "{how}"
        );
    }
    cli.stop();
}

#[test]
#[cfg(feature = "static-bundled-harness-plugin")]
fn one_command_lets_every_agent_go_on_that_a_limit_stopped_and_no_other() {
    let cli = Cli::registered("multi_turn");
    let limit = cli.native.join("usage-limit");
    let go_on = |words: &[&str]| {
        let mut all = vec!["session", "go-on", "--json"];
        all.extend(words);
        let told = cli.run(&cli.config, &all);
        assert!(told.ok, "{} {}", told.output, cli.daemon_warnings());
        let sessions = told.value["sessions"].as_array().unwrap().clone();
        sessions
            .iter()
            .map(|one| {
                assert_eq!(one["problem"], Value::Null, "{}", told.output);
                assert_eq!(one["went_on"], true, "{}", told.output);
                one["session_id"].as_str().unwrap().to_owned()
            })
            .collect::<Vec<_>>()
    };
    let ended = cli.start_unattended("turn-1");
    cli.await_effect("turn-1");
    cli.await_activity(&ended, at_rest);
    assert_eq!(go_on(&["--all"]), [""; 0]);

    std::fs::write(&limit, "7200").unwrap();
    let stopped = cli.start_unattended("turn-2");
    cli.await_effect("turn-2");
    cli.await_activity(&stopped, |states| states == ["limit_wait"]);
    std::fs::remove_file(&limit).unwrap();
    // Of two commands at the same time only one gives its message.
    let words = ["session", "go-on", "--all", "--text", "turn-3"];
    let told = std::thread::scope(|scope| {
        let commands = [0; 2].map(|_| scope.spawn(|| cli.run(&cli.config, &words)));
        commands.map(|command| command.join().unwrap())
    });
    assert!(told.iter().all(|told| told.ok), "{}", told[0].output);
    let gave = |told: &&Reply| told.output.contains(&format!("{stopped}  goes on"));
    assert_eq!(told.iter().filter(gave).count(), 1);
    let other = told.iter().find(|told| !gave(told)).unwrap();
    assert!(
        ["went on meanwhile", "No agent is stopped"]
            .iter()
            .any(|words| other.output.contains(words)),
        "{}",
        other.output
    );
    cli.await_effect("turn-3");
    cli.await_activity(&stopped, at_rest);
    assert_eq!(go_on(&["--all"]), [""; 0]);
    assert!(!cli.native.join("turn-3.duplicate").exists());
    let refused = cli.run(&cli.config, &["session", "go-on", &ended]);
    assert!(!refused.ok);
    assert!(
        refused.output.contains("no usage limit stopped session")
            && !refused.output.contains("invalid arguments"),
        "{}",
        refused.output
    );
    cli.stop();
}

/// The user's own message is queued, so the session has something to do, but no turn runs.
#[test]
#[cfg(all(
    feature = "static-bundled-harness-plugin",
    feature = "static-bundled-codex-harness-plugin"
))]
fn a_codex_session_that_waits_with_a_message_queued_is_cancelled_and_its_next_turn_too() {
    let cli = Cli::codex();
    let started = cli.run(
        &cli.config,
        &[
            "session",
            "start",
            "--harness=offline-codex",
            "--model=gpt-fixture",
            "--cwd",
            cli.root.path().to_str().unwrap(),
            "--json",
            "held-usage-limit",
        ],
    );
    assert!(started.ok, "{} {}", started.output, cli.daemon_warnings());
    let session = started.value["session_id"].as_str().unwrap();
    let sent = cli.run(&cli.config, &["send", session, "own"]);
    assert!(sent.output.contains("Queued"), "{}", sent.output);
    std::fs::write(cli.root.path().join("end-turn"), "").unwrap();
    cli.await_activity(session, |states| states.contains(&"limit_wait"));
    let asked = |method: &str| {
        let calls = std::fs::read_to_string(cli.root.path().join("methods.jsonl")).unwrap();
        (calls.lines())
            .map(|call| serde_json::from_str::<Value>(call).unwrap())
            .filter(|call| call["method"] == method)
            .count()
    };
    // The first ends the wait. At the second only the message is left.
    for _ in 0..2 {
        let cancelled = cli.run(&cli.config, &["cancel", session]);
        assert!(cancelled.ok, "{}", cancelled.output);
    }
    assert_eq!((asked("turn/start"), asked("turn/interrupt")), (1, 0));

    // The queued message goes first, and then a turn that waits for an approval.
    let sent = cli.run(&cli.config, &["send", session, "approval"]);
    assert!(sent.ok, "{} {}", sent.output, cli.daemon_warnings());
    cli.await_activity(session, |states| states.contains(&"permission_wait"));
    let cancelled = cli.run(&cli.config, &["cancel", session]);
    assert!(cancelled.ok, "{}", cancelled.output);
    cli.await_activity(session, at_rest);
    assert_eq!((asked("turn/start"), asked("turn/interrupt")), (3, 1));
    cli.stop();
}

/// A session whose first turn ends at a limit that resets in `seconds`, with `turn-2` queued behind
/// it, and that was told to go on with `text`. That is queued behind `turn-2`, which runs.
#[cfg(feature = "static-bundled-harness-plugin")]
fn queued_go_on(cli: &Cli, seconds: &str, text: &[&str]) -> String {
    for turn in ["turn-1", "turn-2"] {
        std::fs::write(cli.native.join(format!("holds-{turn}")), "").unwrap();
    }
    std::fs::write(cli.native.join("usage-limit"), seconds).unwrap();
    let session = cli.start_unattended("turn-1");
    cli.await_effect("turn-1");
    let sent = cli.run(&cli.config, &["send", &session, "turn-2"]);
    assert!(sent.output.contains("Queued"), "{}", sent.output);
    std::fs::write(cli.native.join("end-turn-1"), "").unwrap();
    cli.await_activity(&session, |states| states.contains(&"limit_wait"));
    let told = cli.run(&cli.config, &go_on_words(&session, text));
    assert!(told.ok, "{}", told.output);
    assert!(told.output.contains(GOES_ON_LATER), "{}", told.output);
    cli.await_effect("turn-2");
    session
}

#[cfg(feature = "static-bundled-harness-plugin")]
const GOES_ON_LATER: &str = "goes on as soon as";

#[cfg(feature = "static-bundled-harness-plugin")]
fn go_on_words<'a>(session: &'a str, text: &[&'a str]) -> Vec<&'a str> {
    [&["session", "go-on", session], text].concat()
}

/// Queue `turn-3` to go on, end the daemon, and tell the session with `text` to go on again.
#[cfg(feature = "static-bundled-harness-plugin")]
fn told_again_after_a_restart(text: &[&str]) -> (Cli, String) {
    let cli = Cli::registered("multi_turn");
    let session = queued_go_on(&cli, "7200", &["--text", "turn-3"]);
    std::fs::remove_file(cli.native.join("usage-limit")).unwrap();
    // Whoever stayed for the message leaves with the daemon.
    cli.stop();
    cli.await_daemon_exit();
    let deadline = Instant::now() + Duration::from_secs(90);
    while !cli.run(&cli.config, &["server", "start"]).ok {
        assert!(Instant::now() < deadline, "no daemon");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!cli.native.join("turn-3.effect").exists());
    std::fs::write(cli.native.join("holds-turn-3"), "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    let told = loop {
        let told = cli.run(&cli.config, &go_on_words(&session, text));
        if told.ok {
            break told;
        }
        assert!(Instant::now() < deadline, "{}", told.output);
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(told.output.contains(GOES_ON_LATER), "{}", told.output);
    cli.await_effect("turn-3");
    (cli, session)
}

#[test]
#[cfg(feature = "static-bundled-harness-plugin")]
fn a_queued_message_to_go_on_arrives_once_although_its_daemon_ended() {
    // Neither the words of Bcode nor the same ones say anything new.
    std::thread::scope(|scope| {
        for text in [&[][..], &["--text", "turn-3"]] {
            scope.spawn(move || {
                let (cli, session) = told_again_after_a_restart(text);
                std::fs::write(cli.native.join("end-turn-3"), "").unwrap();
                cli.await_activity(&session, at_rest);
                assert!(!cli.native.join("turn-3.duplicate").exists());
                assert!(!cli.native.join("turn-after-limit.effect").exists());
                cli.stop();
            });
        }
    });
}

#[test]
#[cfg(feature = "static-bundled-harness-plugin")]
fn two_texts_to_go_on_with_both_arrive_in_their_order() {
    let (cli, session) = told_again_after_a_restart(&["--text", "turn-4"]);
    assert!(!cli.native.join("turn-4.effect").exists());
    std::fs::write(cli.native.join("end-turn-3"), "").unwrap();
    cli.await_effect("turn-4");
    cli.await_activity(&session, at_rest);
    for turn in ["turn-3", "turn-4"] {
        assert!(!cli.native.join(format!("{turn}.duplicate")).exists());
    }
    cli.stop();
}

#[test]
#[cfg(feature = "static-bundled-harness-plugin")]
fn a_text_to_go_on_with_replaces_the_queued_words_of_bcode() {
    let cli = Cli::registered("multi_turn");
    let session = queued_go_on(&cli, "7200", &[]);
    std::fs::remove_file(cli.native.join("usage-limit")).unwrap();
    // While `turn-2` runs, the session is not stopped. It is again with the next daemon.
    cli.stop();
    cli.await_daemon_exit();
    let deadline = Instant::now() + Duration::from_secs(90);
    let told = loop {
        let words = go_on_words(&session, &["--text", "turn-3"]);
        let told = cli.run(&cli.config, &words);
        if told.ok {
            break told.output;
        }
        assert!(Instant::now() < deadline, "{}", told.output);
        std::thread::sleep(Duration::from_millis(100));
    };
    // The next daemon may send the queued words before the new text arrives. The command says so then.
    let (gets, never_gets) = if told.contains(GOES_ON_LATER) {
        ("turn-3", "turn-after-limit")
    } else {
        assert!(told.contains("without your message"), "{told}");
        ("turn-after-limit", "turn-3")
    };
    cli.await_effect(gets);
    cli.await_activity(&session, at_rest);
    assert!(!cli.native.join(format!("{never_gets}.effect")).exists());
    cli.stop();
}

#[test]
#[cfg(feature = "static-bundled-harness-plugin")]
fn a_limit_that_is_reached_again_before_a_queued_message_to_go_on_leaves_one_message() {
    let one_message = |refuses: bool| {
        let cli = Cli::registered("multi_turn");
        // Reached again after its reset, a limit is waited for much longer. The first one is far
        // away, so that however long this takes, the second is reached before it.
        let session = queued_go_on(&cli, "7200", &["--text", "turn-3"]);
        std::fs::write(cli.native.join("usage-limit"), "20").unwrap();
        if refuses {
            std::fs::write(cli.native.join("asks-after-turn-2"), "").unwrap();
        }
        std::fs::write(cli.native.join("end-turn-2"), "").unwrap();
        cli.await_activity(&session, |states| states.contains(&"limit_wait"));
        std::fs::remove_file(cli.native.join("usage-limit")).unwrap();
        if refuses {
            let listed = || {
                let limits = cli.run(&cli.config, &["session", "limits", "--json"]);
                limits.value["sessions"].as_array().unwrap().clone()
            };
            let deadline = Instant::now() + Duration::from_secs(150);
            while !listed().is_empty() {
                assert!(Instant::now() < deadline, "it does not go on");
                std::thread::sleep(Duration::from_millis(200));
            }
            // Time to be sent and refused.
            std::thread::sleep(Duration::from_secs(5));
            cli.await_activity(&session, |states| {
                // An agent that refused a message counts as busy.
                states.contains(&"permission_wait") && states.contains(&"running")
            });
            assert!(!cli.native.join("turn-3.effect").exists());
            std::fs::write(cli.native.join("asks-no-longer"), "").unwrap();
        }
        // The daemon goes on after the reset, in the words of the user.
        cli.await_effect("turn-3");
        cli.await_activity(&session, at_rest);
        assert!(!cli.native.join("turn-3.duplicate").exists());
        assert!(!cli.native.join("turn-after-limit.effect").exists());
        cli.stop();
    };
    std::thread::scope(|scope| {
        for refuses in [false, true] {
            scope.spawn(move || one_message(refuses));
        }
    });
}

#[test]
#[cfg(feature = "static-bundled-harness-plugin")]
fn a_message_that_a_busy_agent_never_got_is_refused_and_not_uncertain() {
    let cli = Cli::registered("multi_turn");
    std::fs::write(cli.native.join("asks-before-first-message"), "").unwrap();
    let started = cli.start_with("--model=Claude Fixture", "turn-1");
    assert!(!started.ok, "{}", started.output);
    assert!(
        started.output.contains("still at work"),
        "{}",
        started.output
    );
    assert!(!cli.native.join("turn-1").exists());
    cli.stop();
}

#[test]
#[cfg(feature = "static-bundled-harness-plugin")]
fn a_session_goes_on_after_its_usage_limit_also_when_its_daemon_was_restarted() {
    let cli = Cli::registered("multi_turn");
    let limit = cli.native.join("usage-limit");
    let waits = |states: &[&str]| states == ["limit_wait"];
    let listed = || {
        let limits = cli.run(&cli.config, &["session", "limits", "--json"]);
        assert!(limits.ok, "{}", limits.output);
        limits.value["sessions"].as_array().unwrap().clone()
    };
    // Far away: it waits, is listed with the time, and somebody can end the wait.
    std::fs::write(&limit, "7200").unwrap();
    let session = cli.start_unattended("turn-1");
    cli.await_effect("turn-1");
    cli.await_activity(&session, waits);
    let [wait] = &listed()[..] else {
        panic!("one session waits")
    };
    assert_eq!(wait["session_id"], session.as_str());
    let resets = wait["resets_at_ms"].as_u64().unwrap();
    assert!(wait["continues_at_ms"].as_u64().unwrap() > resets);
    let cancelled = cli.run(&cli.config, &["cancel", &session]);
    assert!(cancelled.ok, "{}", cancelled.output);
    cli.await_activity(&session, at_rest);
    assert_eq!(listed(), [] as [serde_json::Value; 0]);

    // It waits again, and goes on by itself with the next daemon.
    let sent = cli.run(&cli.config, &["send", &session, "turn-2"]);
    assert!(sent.ok, "{} {}", sent.output, cli.daemon_warnings());
    cli.await_activity(&session, waits);
    std::fs::remove_file(&limit).unwrap();
    cli.stop();
    cli.await_daemon_exit();
    let deadline = Instant::now() + Duration::from_secs(90);
    while !cli.run(&cli.config, &["server", "start"]).ok {
        assert!(Instant::now() < deadline, "no daemon");
        std::thread::sleep(Duration::from_millis(100));
    }
    cli.await_activity(&session, waits);
    assert!(!cli.native.join("turn-after-limit.effect").exists());
    // Without waiting two hours for the reset.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let went_on = cli.run(&cli.config, &["session", "go-on", &session]);
        if went_on.ok {
            break;
        }
        assert!(Instant::now() < deadline, "{}", went_on.output);
        std::thread::sleep(Duration::from_millis(100));
    }
    cli.await_effect("turn-after-limit");
    cli.await_activity(&session, at_rest);
    assert_eq!(listed(), [] as [serde_json::Value; 0]);
    cli.stop();
}

#[cfg(feature = "static-bundled-harness-plugin")]
impl Cli {
    /// Keep a made-up sign-in as `name`, as `bcode auth import --stdin` does.
    fn keeps(&self, name: &str, method: &str, credential: &str, value: &str) -> String {
        use std::io::Write as _;
        let mut command = Command::new(env!("CARGO_BIN_EXE_bcode"));
        let mut child = self
            .isolate(&mut command, &self.config)
            .args(["auth", "import", "claude-code", "--stdin"])
            .args(["--method", method, "--credential", credential])
            .args(["--profile", name])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        input.write_all(value.as_bytes()).unwrap();
        drop(input);
        let output = child.wait_with_output().unwrap();
        let said = String::from_utf8(output.stdout).unwrap();
        assert!(
            output.status.success(),
            "{said} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        said
    }

    /// `bcode harness sign-ins` with these arguments.
    fn sign_ins(&self, arguments: &[&str]) -> Value {
        let arguments = [&["harness", "sign-ins", "--json"], arguments].concat();
        let reply = self.run(&self.config, &arguments);
        assert!(reply.ok, "{} {}", reply.output, self.daemon_warnings());
        reply.value
    }

    /// What the agent signed in with when it was told `turn`.
    fn signed_in(&self, turn: &str) -> String {
        std::fs::read_to_string(self.native.join(format!("{turn}.signed-in"))).unwrap()
    }

    /// The files of this computer that have `text` in them.
    fn files_with(&self, text: &str) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut directories = vec![self.root.path().to_path_buf()];
        while let Some(directory) = directories.pop() {
            for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
                let path = entry.path();
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    directories.push(path);
                } else if std::fs::read(&path).is_ok_and(|bytes| {
                    (bytes.windows(text.len())).any(|window| window == text.as_bytes())
                }) {
                    found.push(path);
                }
            }
        }
        found
    }
}

#[test]
#[cfg(feature = "static-bundled-harness-plugin")]
fn a_session_goes_on_with_api_credit_at_its_limit_and_back_after_it() {
    const KEY: &str = "made-up-key-for-this-test-one";
    let cli = Cli::registered("multi_turn");
    let said = cli.keeps("work", "api_key", "api_key", KEY);
    assert!(said.contains("--at-limit wait"), "{said}");
    std::fs::write(cli.native.join("usage-limit"), "7200").unwrap();
    let session = cli.start_unattended("turn-1");
    cli.await_effect("turn-after-limit");
    assert_eq!(cli.signed_in("turn-1"), "own");
    assert_eq!(cli.signed_in("turn-after-limit"), "one");
    cli.await_activity(&session, at_rest);
    // It is told once, in the conversation, and shown.
    let shown = cli.sign_ins(&["--session", &session]);
    assert_eq!(shown["in_use"]["name"], "work", "{shown}");
    assert_eq!(shown["in_use"]["costs"], true, "{shown}");
    let status = cli.run(&cli.config, &["session", "status", &session]);
    assert!(
        status.output.contains("signed in with work"),
        "{}",
        status.output
    );
    let history = cli.run(&cli.config, &["session", "history", &session, "--json"]);
    assert!(
        history.output.contains("goes on with API credit"),
        "{}",
        history.output
    );

    // Another daemon knows it too, and nobody is asked again.
    cli.stop();
    cli.await_daemon_exit();
    let sent = cli.run(&cli.config, &["send", &session, "turn-2"]);
    assert!(sent.ok, "{} {}", sent.output, cli.daemon_warnings());
    cli.await_effect("turn-2");
    assert_eq!(cli.signed_in("turn-2"), "one");
    cli.await_activity(&session, at_rest);

    // Back by hand, before the reset, in the running session.
    std::fs::remove_file(cli.native.join("usage-limit")).unwrap();
    let shown = cli.sign_ins(&["--session", &session, "--use", "subscription"]);
    assert_eq!(shown["next"]["name"], "own", "{shown}");
    let sent = cli.run(&cli.config, &["send", &session, "turn-3"]);
    assert!(sent.ok, "{} {}", sent.output, cli.daemon_warnings());
    cli.await_effect("turn-3");
    assert_eq!(cli.signed_in("turn-3"), "own");
    assert!(!cli.native.join("turn-after-limit.duplicate").exists());
    cli.stop();
    cli.await_daemon_exit();
    assert_eq!(cli.files_with(KEY), [] as [PathBuf; 0]);
}

/// A made-up token of `claude setup-token`, whose end the fake tells.
#[cfg(feature = "static-bundled-harness-plugin")]
fn token(end: &str) -> String {
    format!("sk-ant-oat01-{}-{end}", "a".repeat(80))
}

#[test]
#[cfg(feature = "static-bundled-harness-plugin")]
fn several_subscriptions_are_used_in_order_and_one_that_is_off_never() {
    let cli = Cli::registered("multi_turn");
    cli.keeps("work", "setup_token", "setup_token", &token("one"));
    cli.keeps("another", "setup_token", "setup_token", &token("two"));
    let key = "made-up-key-for-this-test-three";
    cli.keeps("api", "api_key", "api_key", key);
    let shown = cli.sign_ins(&[]);
    let names = shown["sign_ins"].as_array().unwrap().iter();
    let names = names.map(|item| item["name"].as_str().unwrap());
    let names = names.collect::<Vec<_>>();
    assert_eq!(names, ["own", "work", "another", "api"], "{shown}");

    cli.sign_ins(&["--off", "work"]);
    std::fs::write(cli.native.join("usage-limit"), "7200").unwrap();
    let session = cli.start_unattended("turn-1");
    cli.await_effect("turn-after-limit");
    assert_eq!(cli.signed_in("turn-after-limit"), "two");
    cli.await_activity(&session, at_rest);
    let send = |turn: &str| {
        let sent = cli.run(&cli.config, &["send", &session, turn]);
        assert!(sent.ok, "{} {}", sent.output, cli.daemon_warnings());
        cli.await_effect(turn);
        cli.await_activity(&session, at_rest);
        cli.signed_in(turn)
    };

    // Chosen for this session, and turned off for the computer before a message is sent with it.
    cli.sign_ins(&["--session", &session, "--use", "api"]);
    let shown = cli.sign_ins(&["--off", "api"]);
    assert_eq!(shown["effective"]["off"], json!(["api", "work"]), "{shown}");
    assert_eq!(send("turn-2"), "two");

    // The one that was added first is used first once it is on.
    cli.sign_ins(&["--on", "work"]);
    assert_eq!(send("turn-3"), "one");
    cli.stop();
    cli.await_daemon_exit();
    for secret in [token("one"), token("two"), key.to_owned()] {
        assert_eq!(cli.files_with(&secret), [] as [PathBuf; 0]);
    }
}

#[test]
#[cfg(feature = "static-bundled-harness-plugin")]
fn the_plan_of_an_operator_decides_alone_for_its_instance() {
    let mut cli = Cli::registered("multi_turn");
    let instance = &cli.instance;
    let plan = json!([{
        "instance": instance["instance_id"],
        "executable": instance["executable"],
        "config_namespace": instance["config_namespace"],
        "profile": instance["auth"]["profile"],
        "plan": {"accounts": [{"subscription": "TEAM"}]},
    }]);
    cli.environment = vec![
        ("BCODE_CLAUDE_SIGN_INS", plan.to_string()),
        ("BCODE_CLAUDE_SUBSCRIPTION_TEAM", token("team")),
    ];
    cli.keeps(
        "work",
        "api_key",
        "api_key",
        "made-up-key-for-this-test-one",
    );
    let shown = cli.sign_ins(&[]);
    assert_eq!(shown["sign_ins"], json!([]), "{shown}");
    std::fs::write(cli.native.join("usage-limit"), "7200").unwrap();
    let session = cli.start_unattended("turn-1");
    cli.await_effect("turn-1");
    let waits = |states: &[&str]| states == ["limit_wait"];
    cli.await_activity(&session, waits);
    // Longer than it takes to go on with another one.
    std::thread::sleep(Duration::from_secs(15));
    cli.await_activity(&session, waits);
    assert!(!cli.native.join("turn-after-limit.effect").exists());
    let history = cli.run(&cli.config, &["session", "history", &session, "--json"]);
    assert!(
        history.output.contains("selected TEAM"),
        "{}",
        history.output
    );
    cli.stop();
}

#[test]
#[cfg(feature = "static-bundled-harness-plugin")]
fn nothing_is_sent_with_api_credit_when_that_is_turned_off() {
    let cli = Cli::registered("multi_turn");
    cli.keeps(
        "work",
        "api_key",
        "api_key",
        "made-up-key-for-this-test-one",
    );
    cli.sign_ins(&["--at-limit", "wait"]);
    std::fs::write(cli.native.join("usage-limit"), "7200").unwrap();
    let session = cli.start_unattended("turn-1");
    cli.await_effect("turn-1");
    let waits = |states: &[&str]| states == ["limit_wait"];
    cli.await_activity(&session, waits);
    // Longer than it takes to go on with another one.
    std::thread::sleep(Duration::from_secs(15));
    cli.await_activity(&session, waits);
    assert!(!cli.native.join("turn-after-limit.effect").exists());

    // Turned on again, it goes on at once. There the credit has ended, so it waits for the
    // subscription, and does not go round.
    std::fs::write(cli.native.join("no-credit-one"), "").unwrap();
    cli.sign_ins(&["--at-limit", "next"]);
    cli.await_effect("turn-after-limit");
    assert_eq!(cli.signed_in("turn-after-limit"), "one");
    cli.await_activity(&session, waits);
    let limits = cli.run(&cli.config, &["session", "limits", "--json"]);
    let waits_for = &limits.value["sessions"][0]["waits_for"];
    assert_eq!(
        waits_for, "Claude Code's own subscription",
        "{}",
        limits.output
    );
    std::thread::sleep(Duration::from_secs(15));
    cli.await_activity(&session, waits);
    assert!(!cli.native.join("turn-after-limit.duplicate").exists());
    cli.stop();
}

#[test]
#[cfg(feature = "static-bundled-harness-plugin")]
fn a_model_that_the_harness_takes_without_listing_it_is_used() {
    let cli = Cli::registered("multi_turn");
    let refused = cli.start_with("--model=claude-missing-1", "turn-1");
    assert!(!refused.ok);
    assert!(
        refused.output.contains("claude-fixture (Claude Fixture)"),
        "{}",
        refused.output
    );
    let started = cli.start_with("--model=claude-fixture-9", "turn-2");
    assert!(started.ok, "{} {}", started.output, cli.daemon_warnings());
    cli.await_effect("turn-2");
    assert!(
        cli.native
            .join("set-model-claude-fixture-9.effect")
            .exists()
    );
    assert!(!cli.native.join("turn-1.effect").exists());
    cli.stop();
}

#[test]
#[cfg(feature = "static-bundled-harness-plugin")]
fn a_model_that_could_not_be_checked_is_asked_for_again() {
    for (model, message) in [("claude-busy-1", "turn-1"), ("claude-slow-1", "turn-2")] {
        let cli = Cli::registered("multi_turn");
        let started = cli.start_with(&format!("--model={model}"), message);
        assert!(started.ok, "{} {}", started.output, cli.daemon_warnings());
        cli.await_effect(message);
        assert!(cli.native.join(format!("{model}.failed")).exists());
        assert!(
            cli.native
                .join(format!("set-model-{model}.effect"))
                .exists()
        );
        assert!(!cli.native.join(format!("{message}.duplicate")).exists());
        cli.stop();
    }
}

#[test]
#[cfg(feature = "static-bundled-harness-plugin")]
fn a_question_waits_in_an_unattended_session_until_somebody_cancels() {
    let cli = Cli::registered("question");
    let session = cli.start_unattended("fixture-only");
    cli.await_activity(&session, |states| states.contains(&"input_wait"));
    let cancelled = cli.run(&cli.config, &["cancel", &session]);
    assert!(cancelled.ok, "{}", cancelled.output);
    cli.await_effect("interrupt");
    cli.await_activity(&session, at_rest);
    cli.stop();
}

#[test]
fn mid_session_model_and_permission_mode_changes_are_acknowledged() {
    let cli = Cli::new("multi_turn");
    let (confirmed, after) = cli.confirmed_first_turn();
    let model = cli.configure(
        &confirmed,
        "configure-model-1",
        &json!({"kind":"model","model_id":"claude-fixture"}),
    );
    assert!(model.ok, "model switch failed: {}", model.output);
    assert_eq!(
        model.value["kind"],
        json!({"kind":"acknowledged","mutation_id":"configure-model-1"}),
        "{}",
        model.value
    );
    assert!(cli.native.join("set-model-claude-fixture.effect").exists());
    let mode = cli.configure(
        &confirmed,
        "configure-mode-1",
        &json!({"kind":"permission_mode","mode":"plan"}),
    );
    assert!(mode.ok, "permission mode change failed: {}", mode.output);
    assert_eq!(
        mode.value["kind"],
        json!({"kind":"acknowledged","mutation_id":"configure-mode-1"}),
        "{}",
        mode.value
    );
    assert!(cli.native.join("set-permission-mode-plan.effect").exists());
    // An identical retry returns retained evidence without a second native effect.
    let retry = cli.configure(
        &confirmed,
        "configure-model-1",
        &json!({"kind":"model","model_id":"claude-fixture"}),
    );
    assert!(
        retry.ok,
        "retained configure retry failed: {}",
        retry.output
    );
    assert_eq!(retry.value["kind"], model.value["kind"]);
    assert!(
        !cli.native
            .join("set-model-claude-fixture.duplicate")
            .exists()
    );
    // The session keeps working under the new settings.
    let reply = cli.send_turn(
        &confirmed,
        "turn-2",
        "submit-2",
        "55555555-5555-4555-8555-000000000002",
    );
    assert_eq!(reply.value["kind"]["kind"], "receipt", "{}", reply.value);
    let _ = cli.await_terminal(&confirmed, after, "submit-2");
    cli.stop();
}

#[test]
fn held_observation_returns_live_stream_before_durable_rich_turn() {
    let cli = Cli::new("multi_turn");
    std::fs::write(cli.native.join("rich-output"), "enabled").unwrap();
    std::fs::write(cli.native.join("hold-stream"), "enabled").unwrap();
    let prepared = cli.open(SESSION, None);
    let first = cli.send_turn(
        &prepared,
        "turn-1",
        "submit-1",
        "55555555-5555-4555-8555-000000000001",
    );
    assert_eq!(first.value["kind"]["kind"], "receipt", "{}", first.value);
    // The fixture holds after streaming deltas: only live text can describe the segment now.
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut target = prepared;
    let mut after: Option<String> = None;
    let live = loop {
        let page = cli.observe_waiting(&target, after.as_deref(), 5_000);
        for item in page["observations"].as_array().unwrap() {
            if item["kind"]["kind"] == "binding_confirmed" {
                target = json!({"state":"confirmed","session":item["kind"]["binding"]});
            }
        }
        after = page["next_after"].as_str().map(str::to_owned);
        let updates = page["live"].as_array().cloned().unwrap_or_default();
        if updates.iter().any(|update| update["stream"] == "text") {
            break updates;
        }
        assert!(
            Instant::now() < deadline,
            "a held page must carry the live text sidecar while the segment streams; last page={page}"
        );
    };
    let text: String = live
        .iter()
        .filter(|update| update["stream"] == "text")
        .map(|update| update["text"].as_str().unwrap())
        .collect();
    assert!(
        !text.is_empty() && "Streaming reply turn-1".starts_with(&text),
        "live text must be a contiguous prefix of the streamed segment: {text:?}"
    );
    assert!(
        live.iter()
            .filter(|update| update["stream"] == "text")
            .all(|update| update["segment_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty()))
    );
    std::fs::write(cli.native.join("release-stream"), "released").unwrap();
    // Durable observations then finalize reasoning, the native tool, its result and usage.
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut kinds = std::collections::BTreeSet::new();
    let mut tool_input_shown = false;
    let mut terminal = false;
    while !terminal {
        let page = cli.observe_waiting(&target, after.as_deref(), 2_000);
        for item in page["observations"].as_array().unwrap() {
            let kind = &item["kind"];
            if kind["kind"] == "binding_confirmed" {
                target = json!({"state":"confirmed","session":kind["binding"]});
            }
            kinds.insert(kind["kind"].as_str().unwrap_or_default().to_owned());
            // The tool appears as running when its block starts streaming, before its input
            // is complete; the complete assistant frame updates it in place with the input.
            if kind["kind"] == "tool" {
                match kind["input_json"].as_str() {
                    Some(input) => {
                        assert!(
                            input.contains("/fixture/notes.txt"),
                            "native tool input is retained for display: {kind}"
                        );
                        tool_input_shown = true;
                    }
                    None => assert_eq!(kind["status"], "running", "{kind}"),
                }
            }
            if kind["kind"] == "usage" {
                assert_eq!(kind["input_tokens"], 12);
                assert_eq!(kind["output_tokens"], 34);
            }
            terminal |= kind["kind"] == "execution"
                && kind["event"]["event"] == "submission_terminal"
                && kind["event"]["attempt"]["submission_id"] == "submit-1";
        }
        after = page["next_after"].as_str().map(str::to_owned);
        assert!(
            Instant::now() < deadline,
            "rich turn must reach a terminal observation; kinds={kinds:?}"
        );
    }
    assert!(
        tool_input_shown,
        "native tool input is retained for display"
    );
    for expected in ["reasoning", "tool", "tool_result", "usage", "text"] {
        assert!(
            kinds.contains(expected),
            "durable {expected} observation missing; observed {kinds:?}"
        );
    }
    cli.stop();
}

#[test]
fn ordinary_child_managed_start_uses_actual_parentage_boundary() {
    let cli = Cli::new("cancel");
    let _ = cli.open(SESSION, None);
    let binding = cli.open(CHILD, Some(SESSION));
    assert_eq!(binding["session"]["session_id"], CHILD);
    let children = cli.run(
        &cli.config,
        &["session", "children", SESSION, "--limit", "2", "--json"],
    );
    assert!(children.ok);
    let items = children.value["children"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], CHILD);
    assert_eq!(items[0]["parent_id"], SESSION);
    // Retrying as a top-level open must never silently reparent this session.
    let conflicting_parent = cli.call(
        "start",
        json!({"operation":"open","request":{
        "open_id":format!("open-{CHILD}"),"session_id":CHILD,"generation":1,
        "working_directory":cli.root.path(),"resume":null}}),
        CHILD,
        None,
    );
    if conflicting_parent.ok {
        let retained = cli.run(
            &cli.config,
            &["session", "children", SESSION, "--limit", "2", "--json"],
        );
        assert!(retained.ok);
        assert_eq!(retained.value["children"][0]["parent_id"], SESSION);
    }
}

#[test]
fn lost_native_ack_restart_reconciles_without_second_effect() {
    let cli = Cli::new("lost_ack");
    let binding = cli.open(SESSION, None);
    let first = cli.send(&binding, "fixture-only");
    assert!(
        first.ok,
        "initial delivery must have canonical receipt evidence"
    );
    assert_eq!(first.value["kind"]["kind"], "receipt");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cli.native.join("submit.effect").exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    cli.stop();
    let reconciled = cli.reconcile(&binding);
    // Unavailable/uncertain is honest when native process is gone; not-applied
    // is not established merely by a restart or missing native cache entry.
    if reconciled.ok {
        assert_eq!(reconciled.value["kind"]["kind"], "reconciled");
        assert!(
            matches!(
                reconciled.value["kind"]["response"]["state"].as_str(),
                Some("known" | "known_prepared" | "uncertain")
            ),
            "restart did not establish no-effect proof"
        );
    }
    let retry = cli.send(&binding, "fixture-only");
    assert!(
        retry.ok,
        "an identical recorded submission must return canonical evidence without native delivery; value={} output={}",
        retry.value, retry.output
    );
    assert_eq!(
        retry.value, first.value,
        "retained receipt must survive daemon restart"
    );
    assert!(!cli.native.join("submit.duplicate").exists());
    assert_eq!(
        std::fs::read(cli.native.join("submit.effect")).unwrap(),
        b"observed\n"
    );
}

#[test]
fn prepared_transport_can_be_interrupted_without_inventing_native_identity() {
    let cli = Cli::new("cancel");
    let prepared = cli.open(SESSION, None);
    let observed = cli.observe(&prepared, None);
    assert!(
        !observed["observations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["kind"]["kind"] == "binding_confirmed")
    );
    let cancelled = cli.call(
        "cancel",
        json!({"operation":"interrupt","request":{
        "target":prepared,"mutation_id":"prepared-interrupt"}}),
        SESSION,
        None,
    );
    assert!(cancelled.ok);
    assert_eq!(cancelled.value["kind"]["kind"], "acknowledged");
    assert!(cli.native.join("interrupt.effect").exists());
    let closed = cli.call(
        "close",
        json!({"operation":"close","request":{
        "target":prepared,"mutation_id":"prepared-close"}}),
        SESSION,
        None,
    );
    assert!(closed.ok);
    assert_eq!(closed.value["kind"]["kind"], "acknowledged");
    assert!(!cli.native.join("submit.effect").exists());
    assert!(!cli.native.join("binding-confirmed.emitted").exists());
}

#[test]
fn process_loss_before_native_confirmation_does_not_promote_or_recreate_prepared_transport() {
    let cli = Cli::new("lost_before_confirmation");
    let prepared = cli.open(SESSION, None);
    let first = cli.send(&prepared, "fixture-only");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cli.native.join("submit.effect").exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!cli.native.join("binding-confirmed.emitted").exists());
    let launches_before = std::fs::read_dir(&cli.native)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|item| item.file_name().to_string_lossy().starts_with("launch-"))
        .count();
    cli.stop();
    let reconciled = cli.reconcile(&prepared);
    if reconciled.ok {
        assert_eq!(reconciled.value["kind"]["kind"], "reconciled");
        assert_eq!(reconciled.value["kind"]["response"]["state"], "uncertain");
    }
    let retry = cli.send(&prepared, "fixture-only");
    if retry.ok {
        assert_eq!(retry.value["kind"]["kind"], "receipt");
        assert!(
            matches!(
                retry.value["kind"]["response"]["state"].as_str(),
                Some("delivery_attempted" | "uncertain")
            ),
            "no native acceptance proof exists"
        );
        if first.ok {
            assert_eq!(retry.value, first.value);
        }
    }
    // Even a fresh business ID is not authority to recreate a dead Prepared
    // transport. The request remains tied to the exact original live owner.
    let fresh = cli.call(
        "send",
        json!({"operation":"submit",
        "target":prepared,"submission":{"submission_id":"not-replay-authority",
        "attempt_id":"new-attempt","session_id":SESSION,"generation":1,
        "text":"fixture-only","placement":{"kind":"next_turn"}}}),
        SESSION,
        None,
    );
    assert!(!fresh.ok || fresh.value["kind"]["kind"] == "failure");
    assert!(!cli.native.join("submit.duplicate").exists());
    assert!(!cli.native.join("binding-confirmed.emitted").exists());
    let launches_after = std::fs::read_dir(&cli.native)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|item| item.file_name().to_string_lossy().starts_with("launch-"))
        .count();
    assert_eq!(
        launches_after, launches_before,
        "Prepared cannot recreate native transport after process loss"
    );
    let history = cli.run(
        &cli.config,
        &["harness", "history", SESSION, "--limit", "16"],
    );
    assert!(history.ok);
    for item in history.value["observations"].as_array().unwrap() {
        assert_ne!(item["kind"]["kind"], "binding_confirmed");
    }
}

#[test]
fn sensitive_native_failure_does_not_enter_public_error_or_history() {
    let cli = Cli::new("sensitive_error");
    let binding = cli.open(SESSION, None);
    let result = cli.send(&binding, "fixture-only");
    assert!(!result.output.contains(SECRET));
    // Observe may correctly fail after the injected process loss. Neither path
    // may retain raw native diagnostics as canonical conversation content.
    let observed = cli.call(
        "observe",
        json!({"operation":"observe","request":{
        "target":binding,"after":null,"limit":16,"wait_millis":0}}),
        SESSION,
        None,
    );
    assert!(!observed.output.contains(SECRET));
    cli.stop();
    let history = cli.run(
        &cli.offline,
        &["harness", "history", SESSION, "--limit", "16"],
    );
    assert!(history.ok);
    assert!(!history.output.contains(SECRET));
}

#[test]
fn daemon_auth_status_is_sanitized_and_missing_native_admission_blocks_shared_begin() {
    let cli = Cli::new("cancel");
    let _ = cli.open(SESSION, None);
    let _ = cli.open(CHILD, Some(SESSION));
    let before = cli.run(
        &cli.config,
        &["harness", "history", SESSION, "--limit", "16"],
    );
    assert!(before.ok);
    for session_id in [SESSION, CHILD] {
        let ready = cli.auth("status", session_id, false);
        assert!(
            ready.ok,
            "native status inspection failed; value={} output={}",
            ready.value, ready.output
        );
        assert_eq!(ready.value["readiness"]["state"], "ready");
        assert_eq!(ready.value["custody"], "native_managed");
        assert_eq!(ready.value["namespace"]["plugin_id"], "bcode.claude-code");
        assert_eq!(
            ready.value["namespace"]["credential_namespace"],
            cli.native.to_str().unwrap()
        );
        assert!(ready.value.get("diagnostic").is_none());
        assert!(ready.value.get("handle").is_none());
    }
    // Readiness is deliberately independent of proof that no native login is
    // active. A supported status output supplies no method/inactivity evidence.
    std::fs::write(cli.native.join("auth-login-required"), "expired-fixture").unwrap();
    for session_id in [SESSION, CHILD] {
        let expired = cli.auth("status", session_id, false);
        assert!(
            expired.ok,
            "expired status inspection failed: {}",
            expired.output
        );
        // A connected native process for the instance answers readiness itself, without a
        // fresh native `auth status` probe (c17994233); the expired login is observed once no
        // native process is live, after the restart below.
        assert_eq!(expired.value["readiness"]["state"], "ready");
        let begin = cli.auth("begin", session_id, false);
        assert!(
            !begin.ok,
            "missing native inactivity evidence must not authorize fresh login; value={}",
            begin.value
        );
        assert!(begin.value.get("handle").is_none());
        let cancel = cli.auth("cancel", session_id, false);
        assert!(!cancel.ok, "no live admitted auth handle exists to cancel");
        let sensitive = cli.auth("status", session_id, true);
        assert!(
            !sensitive.ok,
            "ordinary CLI stdout must reject dedicated sensitive-interaction requests"
        );
    }
    assert!(!cli.native.join("unexpected-auth-login").exists());
    let after = cli.run(
        &cli.config,
        &["harness", "history", SESSION, "--limit", "16"],
    );
    assert!(after.ok);
    assert_eq!(
        before.value, after.value,
        "transient auth inspection/rejection must not become canonical history"
    );
    // Restart re-inspects native readiness, not a persisted callback or prior
    // daemon registry. No successful flow or credential reconciliation is faked.
    cli.stop();
    let restarted = cli.auth("status", SESSION, false);
    assert!(restarted.ok, "restart status failed: {}", restarted.output);
    assert_eq!(restarted.value["readiness"]["state"], "login_required");
    assert!(!cli.auth("begin", SESSION, false).ok);
    assert!(!cli.native.join("unexpected-auth-login").exists());
}

#[cfg(all(unix, feature = "daemon-client"))]
#[test]
// One ordered acceptance scenario: each step depends on the canonical state the
// previous one left, so splitting it would only scatter that sequence.
#[allow(clippy::too_many_lines)]
fn client_terminal_handoff_is_offline_one_shot_and_history_clean() {
    const PROBE: &str = "BCODE_HARNESS_TERMINAL_PROBE";
    if std::env::var_os(PROBE).is_some() {
        install_terminal_probe_panic_hook();
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            tokio::time::timeout(Duration::from_secs(90), terminal_claim_probe())
                .await
                .expect("same-socket claim probe exceeded bounded deadline");
        });
        return;
    }
    let cli = Cli::new("terminal_auth");
    let _ = cli.open(SESSION, None);
    let _ = cli.open(CHILD, Some(SESSION));
    // Native stream startup requires locally ready auth before initialize.
    // Expire only after both actual transports have negotiated Prepared; the
    // terminal handoff then restores readiness without fabricating initialization.
    std::fs::write(cli.native.join("auth-login-required"), "offline-expired").unwrap();
    let before = cli.run(
        &cli.config,
        &["harness", "history", SESSION, "--limit", "16"],
    );
    assert!(before.ok);
    let before_child = cli.run(&cli.config, &["harness", "history", CHILD, "--limit", "16"]);
    assert!(before_child.ok);
    // The connected native processes answer readiness themselves, without a fresh native
    // `auth status` probe (c17994233), so the expiry shows only once none is live (below).
    let status = cli.auth("status", SESSION, false);
    assert!(status.ok);
    assert_eq!(status.value["readiness"]["state"], "ready");
    let request = cli.root.path().join("terminal-request.json");
    std::fs::write(
        &request,
        serde_json::to_vec(&json!({
            "session_id":SESSION,"instance_id":"offline-claude",
            "interface_id":"harness-terminal-auth/v1"
        }))
        .unwrap(),
    )
    .unwrap();
    // The shipped CLI requires both explicit consent and a real client terminal.
    // A bounded PTY driver observes native output but exports no transcript.
    let wrapper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/harness/terminal_auth.py");
    let handoff = cli.run_program(
        &cli.config,
        &[
            "harness",
            "auth",
            "handoff",
            "--request",
            request.to_str().unwrap(),
            "--execute",
        ],
        Some(&wrapper),
        Stdio::null(),
    );
    assert!(
        handoff.ok,
        "dedicated offline terminal failed: {}",
        handoff.output
    );
    assert_eq!(
        handoff.value,
        json!({"terminal_ready":true,"duplicate_rejected":true,
        "native_executions":1,"dedicated_output_seen":true})
    );
    let ready = cli.auth("status", SESSION, false);
    assert!(ready.ok);
    assert_eq!(ready.value["readiness"]["state"], "ready");
    // Separate process isolates config/state globals and verifies the actual
    // Cargo-built daemon target rather than claiming this test binary's identity.
    std::fs::write(cli.native.join("auth-login-required"), "offline-expired").unwrap();
    // Reap removed the first terminal's fence. A fresh daemon must inspect the
    // fixture again, not revive the acknowledged flow's terminal registry entry.
    cli.stop();
    let expired = cli.auth("status", SESSION, false);
    assert!(expired.ok);
    assert_eq!(expired.value["readiness"]["state"], "login_required");
    // Readonly inspection above does not reacquire the old daemon's prepared
    // transport. Create distinct current-daemon sessions, never replay old opens.
    std::fs::remove_file(cli.native.join("auth-login-required")).unwrap();
    let _ = cli.open(PROBE_SESSION, None);
    let _ = cli.open(PROBE_CHILD, Some(PROBE_SESSION));
    std::fs::write(cli.native.join("auth-login-required"), "offline-expired").unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "client_terminal_handoff_is_offline_one_shot_and_history_clean",
        ])
        .env_clear()
        .env(PROBE, "1")
        .env("BCODE_HARNESS_FIXTURE_PYTHON", fixture_python::python())
        .env("HOME", cli.root.path())
        .env("BCODE_STATE_DIR", cli.root.path().join("state"))
        .env("BCODE_CONFIG", &cli.config)
        .env("XDG_CONFIG_HOME", cli.root.path().join("config"))
        .env("XDG_DATA_HOME", cli.root.path().join("data"))
        .env("PATH", "/usr/bin:/bin")
        .current_dir(cli.root.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(94);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            let mut diagnostics = String::new();
            if let Ok(file) = std::fs::File::open(cli.root.path().join("terminal-probe-stages.txt"))
            {
                file.take(8192).read_to_string(&mut diagnostics).unwrap();
            }
            assert!(
                !diagnostics.contains(SECRET),
                "probe diagnostics must be secret-safe"
            );
            eprintln!(
                "same-socket probe exit={:?}\n{}",
                status.code(),
                diagnostics
            );
            assert!(
                status.success(),
                "same-socket one-plan/replay probe failed (payloads withheld)"
            );
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("same-socket one-plan/replay probe exceeded watchdog");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let after = cli.run(
        &cli.config,
        &["harness", "history", SESSION, "--limit", "16"],
    );
    assert!(after.ok);
    assert_eq!(
        before.value, after.value,
        "terminal auth must not become canonical history"
    );
    assert!(!after.output.contains("handoff:"));
    assert!(!after.output.contains("interaction_id"));
    let after_child = cli.run(&cli.config, &["harness", "history", CHILD, "--limit", "16"]);
    assert!(after_child.ok);
    assert_eq!(
        before_child.value, after_child.value,
        "shared waiter auth must not become canonical history"
    );
    assert!(!cli.native.join("terminal-login.duplicate").exists());
}

#[cfg(all(unix, feature = "daemon-client"))]
fn install_terminal_probe_panic_hook() {
    // Preserve only numeric source location, never panic text or payload-bearing values.
    std::panic::set_hook(Box::new(|panic| {
        use std::io::Write as _;
        let Ok(root) = std::env::current_dir() else {
            return;
        };
        let path = root.join("terminal-probe-stages.txt");
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            && file.metadata().is_ok_and(|metadata| metadata.len() < 8192)
        {
            let line = panic.location().map_or(0, std::panic::Location::line);
            let _ = writeln!(file, "probe:panic_line:{line}");
        }
    }));
}

#[cfg(all(unix, feature = "daemon-client"))]
fn terminal_probe_stage(stage: &str) {
    use std::io::Write as _;
    // Only source-authored labels enter this bounded sidecar. Child stdout,
    // panic output, error messages, handles and plans remain suppressed.
    let path = std::env::current_dir()
        .unwrap()
        .join("terminal-probe-stages.txt");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    assert!(
        file.metadata().unwrap().len() < 8192,
        "probe diagnostic bound"
    );
    writeln!(file, "{stage}").unwrap();
}

#[cfg(all(unix, feature = "daemon-client"))]
fn terminal_probe_error(error: &bcode_client::ClientError) {
    use bcode_client::ClientError as E;
    let label = match error {
        E::Server { code, .. } => match code.as_str() {
            "managed_session_uncertain" => "error:managed_session_uncertain",
            "managed_session_conflict" => "error:managed_session_conflict",
            "managed_session_stale_owner" => "error:managed_session_stale_owner",
            "managed_session_invalid" => "error:managed_session_invalid",
            "managed_session_unavailable" => "error:managed_session_unavailable",
            "managed_session_deadline" => "error:managed_session_deadline",
            "managed_session_storage_unavailable" => "error:managed_session_storage_unavailable",
            "managed_session_scope_mismatch" => "error:managed_session_scope_mismatch",
            "managed_session_sensitive_transport_required" => {
                "error:managed_session_sensitive_transport_required"
            }
            "managed_session_unsupported" => "error:managed_session_unsupported",
            "managed_configuration_unavailable" => "error:managed_configuration_unavailable",
            "managed_session_continue_issue_uncertain" => "error:continue_issue_uncertain",
            "managed_session_continue_delivery_uncertain" => "error:continue_delivery_uncertain",
            "managed_session_ack_stale" => "error:ack_stale",
            "managed_session_ack_not_found" => "error:ack_not_found",
            "managed_session_ack_not_settled" => "error:ack_not_settled",
            _ => "error:server_other",
        },
        E::Transport(_) => "error:transport",
        E::Codec(_) => "error:codec",
        E::Protocol(_) => "error:protocol",
        E::IncompatibleDaemon { .. } => "error:incompatible_daemon",
        E::ConnectTimeout { .. } => "error:connect_timeout",
        E::RequestTimeout { .. } => "error:request_timeout",
        E::UnexpectedResponse => "error:unexpected_response",
        E::UnexpectedEnvelope => "error:unexpected_envelope",
        _ => "error:client_other",
    };
    terminal_probe_stage(label);
}

/// The client-terminal login operations of `managed-session/v1`.
#[cfg(all(unix, feature = "daemon-client"))]
mod terminal_op {
    pub const PREPARE: &str = "terminal-prepare";
    pub const INTERACTION: &str = "terminal-interaction";
    pub const HANDOFF: &str = "terminal-handoff";
    pub const REAPED: &str = "terminal-reaped";
    pub const CONTINUE: &str = "terminal-continue";
    pub const ACKNOWLEDGE: &str = "terminal-acknowledge";
}

/// Send one client-terminal login operation, whose request is the JSON form of its contract
/// record, on the dedicated sensitive connection, and return its response as JSON.
#[cfg(all(unix, feature = "daemon-client"))]
async fn terminal_auth_call(
    client: &mut bcode_client::ClientConnection,
    operation: &str,
    value: &Value,
) -> Result<Value, bcode_client::ClientError> {
    use bcode_plugin_sdk::managed_session::contract::client as endpoint;
    let invalid = || bcode_client::ClientError::Protocol("invalid auth exchange".into());
    macro_rules! exchange {
        ($endpoint:ident, $request:ident) => {{
            let request =
                bcode_ipc::ManagedSessionRequest::new::<endpoint::$endpoint>(&endpoint::$request {
                    request: serde_json::from_value(value.clone()).map_err(|_| invalid())?,
                })
                .map_err(|_| invalid())?;
            let response = client
                .managed_session_auth(request)
                .await
                .inspect_err(terminal_probe_error)?;
            serde_json::to_value(
                response
                    .decode::<endpoint::$endpoint>()
                    .map_err(|_| invalid())?,
            )
            .map_err(|_| invalid())?
        }};
    }
    let value = match operation {
        terminal_op::PREPARE => exchange!(TerminalPrepareEndpoint, TerminalPrepareRequest),
        terminal_op::INTERACTION => {
            exchange!(TerminalInteractionEndpoint, TerminalInteractionRequest)
        }
        terminal_op::HANDOFF => exchange!(TerminalHandoffEndpoint, TerminalHandoffRequest),
        terminal_op::REAPED => exchange!(TerminalReapedEndpoint, TerminalReapedRequest),
        terminal_op::CONTINUE => exchange!(TerminalContinueEndpoint, TerminalContinueRequest),
        terminal_op::ACKNOWLEDGE => {
            exchange!(TerminalAcknowledgeEndpoint, TerminalAcknowledgeRequest)
        }
        _ => return Err(invalid()),
    };
    terminal_probe_stage(if value.get("handle").is_some() {
        "response:flow_snapshot"
    } else if value.get("executable").is_some() {
        "response:native_plan"
    } else if value.get("interaction").is_some() {
        "response:interaction"
    } else if value.is_null() {
        "response:no_interaction_or_acknowledgement"
    } else {
        "response:other"
    });
    Ok(value)
}

#[cfg(all(unix, feature = "daemon-client"))]
async fn diagnose_terminal_identity(executable: &Path, expected: Option<&bcode_ipc::ArtifactId>) {
    use tokio::io::AsyncReadExt as _;
    terminal_probe_stage("identity_diagnostic:start");
    let started = Instant::now();
    let child = tokio::process::Command::new(executable)
        .arg("artifact-id")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn();
    let Ok(mut child) = child else {
        terminal_probe_stage("identity_diagnostic:spawn_failed");
        return;
    };
    let Some(mut stdout) = child.stdout.take() else {
        terminal_probe_stage("identity_diagnostic:stdout_missing");
        let _ = child.kill().await;
        let _ = child.wait().await;
        return;
    };
    // Diagnostic only: distinguish an identity that arrives after the verifier's
    // five-second bound. Never use this result to construct or admit a target.
    let mut bytes = Vec::new();
    let result = tokio::time::timeout(Duration::from_secs(12), async {
        (&mut stdout).take(257).read_to_end(&mut bytes).await?;
        if bytes.len() > 256 {
            return Ok::<_, std::io::Error>(None);
        }
        child.wait().await.map(Some)
    })
    .await;
    terminal_probe_stage(if started.elapsed() > Duration::from_secs(5) {
        "identity_diagnostic:exceeded_verifier_5s"
    } else {
        "identity_diagnostic:within_verifier_5s"
    });
    match result {
        Err(_) => terminal_probe_stage("identity_diagnostic:timeout_12s"),
        Ok(Err(_)) => terminal_probe_stage("identity_diagnostic:io_failed"),
        Ok(Ok(None)) => terminal_probe_stage("identity_diagnostic:output_exceeds_256"),
        Ok(Ok(Some(status))) if !status.success() => {
            terminal_probe_stage("identity_diagnostic:exit_unsuccessful");
        }
        Ok(Ok(Some(_))) => match std::str::from_utf8(&bytes) {
            Err(_) => terminal_probe_stage("identity_diagnostic:non_utf8"),
            Ok(text) => match text.strip_suffix('\n') {
                None => terminal_probe_stage("identity_diagnostic:missing_newline"),
                Some(id) if id.contains(['\r', '\n']) => {
                    terminal_probe_stage("identity_diagnostic:multiple_lines");
                }
                Some(id) => match bcode_ipc::ArtifactId::parse(id) {
                    Err(_) => terminal_probe_stage("identity_diagnostic:invalid_artifact_id"),
                    Ok(id) => terminal_probe_stage(if expected == Some(&id) {
                        "identity_diagnostic:valid_matches_advertisement"
                    } else {
                        "identity_diagnostic:valid_advertisement_mismatch"
                    }),
                },
            },
        },
    }
    // Even on oversized output or timeout, reap this exact diagnostic process.
    if child.try_wait().ok().flatten().is_none() {
        let _ = child.kill().await;
    }
    let _ = child.wait().await;
}

#[cfg(all(unix, feature = "daemon-client"))]
// One ordered acceptance scenario: each step depends on the canonical state the
// previous one left, so splitting it would only scatter that sequence.
#[allow(clippy::too_many_lines)]
async fn terminal_claim_probe() {
    use terminal_op as Op;
    terminal_probe_stage("setup:config");
    let root = std::env::current_dir().unwrap();
    let config = bcode_config::load_config_from_paths(&[root.join("online.toml")]).unwrap();
    let location = bcode_config::resolve_state_location_set(
        &config.state,
        &bcode_config::StateLocationSelection {
            root: Some(root.join("state")),
            profile: None,
        },
    )
    .unwrap()
    .primary()
    .clone();
    terminal_probe_stage("setup:executable_digest");
    let fixture_executable = PathBuf::from(env!("CARGO_BIN_EXE_bcode"));
    let digest = bcode_daemon_lifecycle::executable_sha256(&fixture_executable).unwrap();
    terminal_probe_stage("setup:canonical_daemon_executable");
    // Registry paths are discovery candidates, never authority. Select only
    // this fixture's exact bytes/scope, then let DaemonTarget independently
    // probe executable identity and verify the serving daemon's live handshake.
    let scope =
        bcode_config::runtime_scope_id(location.root(), &bcode_config::default_config_dir());
    let mut candidates = bcode_daemon_lifecycle::read_records_strict(location.root(), 64)
        .unwrap()
        .into_iter()
        .filter(|record| {
            record.executable_digest.as_deref() == Some(digest.as_str())
                && record.state_location_id.as_deref() == Some(scope.as_str())
        });
    let record = candidates
        .next()
        .expect("exact fixture daemon discovery candidate required");
    assert!(
        candidates.next().is_none(),
        "ambiguous fixture daemon discovery"
    );
    let advertised_artifact = record.artifact_id.clone();
    let executable = record
        .executable_path
        .expect("fixture daemon executable path required")
        .canonicalize()
        .expect("fixture daemon executable must exist");
    assert!(
        executable.is_absolute(),
        "fixture daemon executable must be absolute"
    );
    let images = root
        .join("state")
        .join("daemon-images")
        .canonicalize()
        .expect("fixture daemon image root must exist");
    assert!(
        executable.starts_with(&images),
        "daemon candidate must remain inside fixture image root"
    );
    assert!(
        bcode_daemon_lifecycle::executable_sha256(&executable).unwrap() == digest,
        "serving executable must equal selected fixture bytes"
    );
    let config_directory = bcode_config::default_config_dir();
    // An explicit BCODE_CONFIG file does not necessarily create the XDG
    // configuration directory. Target verification requires that real directory;
    // create it in this isolated fixture, preserving the exact scope/path.
    terminal_probe_stage("setup:config_directory");
    std::fs::create_dir_all(&config_directory).unwrap();
    terminal_probe_stage("setup:verify_target");
    let verification = bcode_daemon_lifecycle::DaemonTarget::verify(
        executable.clone(),
        digest,
        location,
        config_directory,
    )
    .await;
    if matches!(
        &verification,
        Err(bcode_daemon_lifecycle::DaemonTargetError::IdentityUnavailable)
    ) {
        diagnose_terminal_identity(&executable, advertised_artifact.as_ref()).await;
    }
    // Diagnostic evidence never substitutes for successful canonical verification.
    let target = verification
        .inspect_err(|error| {
            use bcode_daemon_lifecycle::DaemonTargetError as E;
            terminal_probe_stage(match error {
                E::InvalidSelection => "error:target_invalid_selection",
                E::IdentityUnavailable => "error:target_identity_unavailable",
                E::Unavailable => "error:target_unavailable",
                E::Incompatible => "error:target_incompatible",
                E::ProtocolMismatch { .. } => "error:target_protocol_mismatch",
            });
        })
        .unwrap();
    terminal_probe_stage("setup:client");
    let client = bcode_client::BcodeClient::for_daemon(target, &config, root)
        .inspect_err(terminal_probe_error)
        .unwrap();
    terminal_probe_stage("setup:owner_connect");
    let mut owner = client
        .connect("offline-terminal-owner")
        .await
        .inspect_err(terminal_probe_error)
        .unwrap();
    terminal_probe_stage("setup:waiter_connect");
    let mut waiter = client
        .connect("offline-terminal-waiter")
        .await
        .inspect_err(terminal_probe_error)
        .unwrap();
    terminal_completion_matrix(&mut owner, &mut waiter).await;
    let prepare = json!({"session_id":PROBE_SESSION,"instance_id":"offline-claude",
        "interface_id":"harness-terminal-auth/v1"});
    terminal_probe_stage("owner:prepare");
    let first = terminal_auth_call(&mut owner, Op::PREPARE, &prepare)
        .await
        .unwrap();
    terminal_probe_stage("owner:repeat_prepare");
    let retained = terminal_auth_call(&mut owner, Op::PREPARE, &prepare)
        .await
        .unwrap();
    assert!(
        first["handle"] == retained["handle"],
        "repeat prepare reserves one namespace flow (payloads withheld)"
    );
    let mut shared = prepare.clone();
    shared["session_id"] = json!(PROBE_CHILD);
    terminal_probe_stage("waiter:prepare");
    let joined = terminal_auth_call(&mut waiter, Op::PREPARE, &shared)
        .await
        .unwrap();
    assert!(
        first["handle"] == joined["handle"],
        "same namespace must share reservation (payloads withheld)"
    );
    let mut selection = prepare;
    selection["handle"] = first["handle"].clone();
    selection["interaction_id"] = json!("");
    terminal_probe_stage("owner:interaction");
    let interaction = terminal_auth_call(&mut owner, Op::INTERACTION, &selection)
        .await
        .unwrap();
    selection["interaction_id"] = interaction["interaction"]["request_id"].clone();
    assert!(
        selection["interaction_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
    terminal_probe_stage("owner:stale_claim_reject");
    let mut stale = selection.clone();
    stale["interaction_id"] = json!("stale-offline-interaction");
    assert!(
        terminal_auth_call(&mut owner, Op::HANDOFF, &stale)
            .await
            .is_err()
    );
    terminal_probe_stage("owner:claim");
    let plan = terminal_auth_call(&mut owner, Op::HANDOFF, &selection)
        .await
        .unwrap();
    terminal_probe_stage("owner:validate_plan");
    let validated: bcode_harness_models::HarnessLoginPlan =
        serde_json::from_value(plan.clone()).unwrap();
    validated.validate().unwrap();
    assert_eq!(plan["method"]["execution"], "client_terminal");
    assert_eq!(plan["method"]["native_inactivity"], "unknown");
    assert_eq!(plan["expected_version"], "2.1.308");
    assert_eq!(
        plan["executable"],
        json!(std::env::current_dir().unwrap().join("offline-claude"))
    );
    assert_eq!(plan["arguments"], json!(["auth", "login"]));
    assert_eq!(
        plan["namespace"]["credential_namespace"],
        json!(std::env::current_dir().unwrap().join("native"))
    );
    assert_eq!(
        plan["environment"]["CLAUDE_CONFIG_DIR"],
        plan["namespace"]["credential_namespace"]
    );
    assert!(
        terminal_auth_call(&mut owner, Op::CONTINUE, &selection)
            .await
            .is_err(),
        "readiness continuation must wait for exact claimed-child reap"
    );
    terminal_probe_stage("owner:continue_before_reap_reject");
    assert!(
        terminal_auth_call(&mut owner, Op::CONTINUE, &selection)
            .await
            .is_err(),
        "continuation must not bypass exact child reap"
    );
    terminal_probe_stage("owner:repeat_claim_reject");
    assert!(
        terminal_auth_call(&mut owner, Op::HANDOFF, &selection)
            .await
            .is_err()
    );
    terminal_probe_stage("waiter:claim_reject");
    let mut other_selection = selection.clone();
    other_selection["session_id"] = json!(PROBE_CHILD);
    assert!(
        terminal_auth_call(&mut waiter, Op::HANDOFF, &other_selection)
            .await
            .is_err()
    );
    terminal_probe_stage("waiter:prepare_after_claim_reject");
    assert!(
        terminal_auth_call(&mut waiter, Op::PREPARE, &shared)
            .await
            .is_err()
    );
    // Claim was deliberately NOT executed. Never invent reap/inactivity to
    // clear its durable fence: disconnect leaves ambiguous delivery fail-closed.
    terminal_probe_stage("owner:disconnect");
    drop(owner);
    terminal_probe_stage("replacement:connect");
    let mut replacement = client
        .connect("offline-terminal-replacement")
        .await
        .inspect_err(terminal_probe_error)
        .unwrap();
    terminal_probe_stage("replacement:claim_reject");
    assert!(
        terminal_auth_call(&mut replacement, Op::HANDOFF, &selection)
            .await
            .is_err()
    );
    terminal_probe_stage("replacement:prepare_reject");
    assert!(
        terminal_auth_call(&mut replacement, Op::PREPARE, &shared)
            .await
            .is_err()
    );
    terminal_probe_stage("complete");
}

#[cfg(all(unix, feature = "daemon-client"))]
async fn terminal_completion_matrix(
    owner: &mut bcode_client::ClientConnection,
    foreign: &mut bcode_client::ClientConnection,
) {
    let native = std::env::current_dir().unwrap().join("native");
    assert!(native.join("terminal-login.release").is_file());
    for exit_success in [true, false] {
        for ready in [true, false] {
            terminal_probe_stage(match (exit_success, ready) {
                (true, true) => "completion:success_ready",
                (true, false) => "completion:success_login_required",
                (false, true) => "completion:failure_ready",
                (false, false) => "completion:failure_login_required",
            });
            let case = format!("-completion-{}-{}", u8::from(exit_success), u8::from(ready));
            std::fs::write(native.join("terminal-login.case"), &case).unwrap();
            std::fs::write(
                native.join("terminal-login.exit-code"),
                if exit_success { "0" } else { "7" },
            )
            .unwrap();
            std::fs::write(native.join("auth-login-required"), "offline-expired").unwrap();
            terminal_completion_case(owner, foreign, &native, exit_success, ready).await;
            assert!(
                native
                    .join(format!("terminal-login{case}.effect"))
                    .is_file()
            );
            assert!(
                !native
                    .join(format!("terminal-login{case}.duplicate"))
                    .exists()
            );
        }
    }
    std::fs::remove_file(native.join("terminal-login.case")).unwrap();
    std::fs::remove_file(native.join("terminal-login.exit-code")).unwrap();
    // Preserve the original unexecuted-claim recovery probe's login-required premise.
    std::fs::write(native.join("auth-login-required"), "offline-expired").unwrap();
}

#[cfg(all(unix, feature = "daemon-client"))]
async fn terminal_completion_case(
    owner: &mut bcode_client::ClientConnection,
    foreign: &mut bcode_client::ClientConnection,
    native: &Path,
    exit_success: bool,
    ready: bool,
) {
    use terminal_op as Op;
    let prepare = json!({"session_id":PROBE_SESSION,"instance_id":"offline-claude",
        "interface_id":"harness-terminal-auth/v1"});
    let first = terminal_auth_call(owner, Op::PREPARE, &prepare)
        .await
        .unwrap();
    let mut selection = prepare;
    selection["handle"] = first["handle"].clone();
    selection["interaction_id"] = json!("");
    let interaction = terminal_auth_call(owner, Op::INTERACTION, &selection)
        .await
        .unwrap();
    selection["interaction_id"] = interaction["interaction"]["request_id"].clone();
    let plan = terminal_auth_call(owner, Op::HANDOFF, &selection)
        .await
        .unwrap();
    let pinned = selection.clone();
    terminal_probe_stage("completion:claim_denials");
    assert_terminal_claim_denials(owner, foreign, &selection).await;
    terminal_probe_stage("completion:execute_plan");
    let status = execute_terminal_fixture_plan(plan, native).await;
    terminal_probe_stage("completion:physical_reap_returned");
    assert_eq!(status.code(), Some(if exit_success { 0 } else { 7 }));
    // Change only the offline producer's local readiness, not exit evidence or the claim.
    // Even a failed child can leave locally usable configuration; success need not do so.
    if !ready {
        std::fs::write(native.join("auth-login-required"), "offline-expired").unwrap();
    }
    assert_eq!(selection, pinned);
    finish_terminal_fixture_claim(owner, &selection, native, ready).await;
    assert_eq!(selection, pinned);
}

#[cfg(all(unix, feature = "daemon-client"))]
async fn finish_terminal_fixture_claim(
    owner: &mut bcode_client::ClientConnection,
    selection: &Value,
    native: &Path,
    ready: bool,
) {
    use terminal_op as Op;
    terminal_probe_stage("completion:report_reap");
    let reaped = terminal_auth_call(owner, Op::REAPED, selection)
        .await
        .unwrap();
    // Reaping is acknowledged with no payload: it is never readiness or acknowledgement.
    assert_eq!(reaped, Value::Null);
    terminal_probe_stage("completion:readiness_continue");
    let inspected = terminal_auth_call(owner, Op::CONTINUE, selection)
        .await
        .unwrap();
    assert_eq!(
        inspected["readiness"]["state"],
        if ready { "ready" } else { "login_required" }
    );
    assert_eq!(
        inspected["phase"],
        if ready { "settled" } else { "pending" }
    );
    if !ready {
        assert!(
            terminal_auth_call(owner, Op::ACKNOWLEDGE, selection)
                .await
                .is_err()
        );
        // Explicitly reinspect changed fixture readiness; never relaunch the claimed child.
        std::fs::remove_file(native.join("auth-login-required")).unwrap();
        let settled = terminal_auth_call(owner, Op::CONTINUE, selection)
            .await
            .unwrap();
        assert_eq!(settled["readiness"]["state"], "ready");
        assert_eq!(settled["phase"], "settled");
    }
    terminal_probe_stage("completion:acknowledge");
    let acknowledged = terminal_auth_call(owner, Op::ACKNOWLEDGE, selection)
        .await
        .unwrap();
    assert_eq!(acknowledged, Value::Null);
    assert!(
        terminal_auth_call(owner, Op::REAPED, selection)
            .await
            .is_err()
    );
    assert!(
        terminal_auth_call(owner, Op::CONTINUE, selection)
            .await
            .is_err()
    );
}

#[cfg(all(unix, feature = "daemon-client"))]
async fn assert_terminal_claim_denials(
    owner: &mut bcode_client::ClientConnection,
    foreign: &mut bcode_client::ClientConnection,
    selection: &Value,
) {
    use terminal_op as Op;
    assert!(
        terminal_auth_call(owner, Op::CONTINUE, selection)
            .await
            .is_err()
    );
    assert!(
        terminal_auth_call(foreign, Op::REAPED, selection)
            .await
            .is_err()
    );
    let mut stale = selection.clone();
    stale["handle"]["daemon_epoch"] = json!("stale-offline-epoch");
    for operation in [Op::REAPED, Op::CONTINUE, Op::ACKNOWLEDGE] {
        assert!(terminal_auth_call(owner, operation, &stale).await.is_err());
    }
}

#[cfg(all(unix, feature = "daemon-client"))]
async fn execute_terminal_fixture_plan(plan: Value, native: &Path) -> std::process::ExitStatus {
    terminal_probe_stage("completion:descriptor_decode");
    let plan: bcode_harness_models::HarnessLoginPlan = serde_json::from_value(plan).unwrap();
    plan.validate().unwrap();
    terminal_probe_stage("completion:descriptor_verify");
    let digest = verify_terminal_fixture_plan(&plan, native).await;
    terminal_probe_stage("completion:pty_spawn");
    // A PTY supplies the exact returned native plan's terminal. The bounded driver owns
    // and physically waits for that child; no output or secret is returned to the test.
    let driver = r"
import os, pty, subprocess, sys
master, slave = pty.openpty()
child = None
try:
    child = subprocess.Popen(sys.argv[1:], stdin=slave, stdout=slave, stderr=slave)
    os.close(slave)
    slave = None
    code = child.wait(timeout=10)
finally:
    if child is not None and child.poll() is None:
        child.kill()
        child.wait()
    if slave is not None:
        os.close(slave)
    os.close(master)
sys.exit(code if code >= 0 else 128 - code)
";
    terminal_probe_stage("completion:python_resolve");
    let python = fixture_python::python();
    terminal_probe_stage("completion:python_resolved");
    let status = tokio::time::timeout(
        Duration::from_secs(15),
        tokio::process::Command::new(python)
            .args(["-c", driver])
            .arg(&plan.executable)
            .args(&plan.arguments)
            .env_clear()
            .envs(&plan.environment)
            .current_dir(&plan.working_directory)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        bcode_daemon_lifecycle::executable_sha256(Path::new(&plan.executable)).unwrap(),
        digest
    );
    status
}

#[cfg(all(unix, feature = "daemon-client"))]
async fn verify_terminal_fixture_plan(
    plan: &bcode_harness_models::HarnessLoginPlan,
    native: &Path,
) -> String {
    let root = std::env::current_dir().unwrap();
    terminal_probe_stage("completion:descriptor_binding");
    assert_eq!(Path::new(&plan.executable), root.join("offline-claude"));
    assert_eq!(Path::new(&plan.working_directory), native);
    assert_eq!(
        plan.namespace.credential_namespace,
        native.to_str().unwrap()
    );
    assert_eq!(
        plan.environment.get("CLAUDE_CONFIG_DIR").unwrap(),
        native.to_str().unwrap()
    );
    assert_eq!(plan.arguments, ["auth", "login"]);
    assert_eq!(plan.namespace.plugin_id, "bcode.claude-code");
    assert_eq!(plan.method.method_id, "native-login");
    assert!(matches!(
        plan.method.execution,
        bcode_harness_models::HarnessLoginExecution::ClientTerminal
    ));
    assert_eq!(plan.expected_version, "2.1.308");
    let digest = bcode_daemon_lifecycle::executable_sha256(Path::new(&plan.executable)).unwrap();
    terminal_probe_stage("completion:version_probe");
    let version = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::process::Command::new(&plan.executable)
            .arg("--version")
            .env_clear()
            .envs(&plan.environment)
            .current_dir(&plan.working_directory)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    terminal_probe_stage("completion:version_result");
    assert!(version.status.success());
    assert!(version.stdout.len() <= 4096);
    assert_eq!(
        std::str::from_utf8(&version.stdout).unwrap().trim(),
        plan.expected_version
    );
    assert_eq!(
        bcode_daemon_lifecycle::executable_sha256(Path::new(&plan.executable)).unwrap(),
        digest
    );
    digest
}

#[test]
fn malformed_secret_bearing_auth_and_oversized_requests_fail_without_echo() {
    let cli = Cli::new("cancel");
    let path = cli.root.path().join("sensitive.json");
    std::fs::write(&path, format!("{{\"secret\":\"{SECRET}\"}}")).unwrap();
    let bad = cli.run(
        &cli.config,
        &[
            "harness",
            "auth",
            "continue",
            "--request",
            path.to_str().unwrap(),
        ],
    );
    assert!(!bad.ok);
    assert!(!bad.output.contains(SECRET));
    std::fs::write(&path, vec![b'x'; 1_048_577]).unwrap();
    assert!(
        !cli.run(
            &cli.config,
            &["harness", "send", "--request", path.to_str().unwrap()]
        )
        .ok
    );
}

/// Observed durable kinds and live sidecar streams for one drained turn.
#[derive(Default)]
struct TurnEvidence {
    kinds: std::collections::BTreeSet<String>,
    live_streams: std::collections::BTreeSet<String>,
    observations: Vec<Value>,
    approvals: usize,
}

impl Cli {
    /// Drain one turn to its terminal observation, approving native tool permission requests
    /// through the canonical respond operation and collecting durable and live evidence.
    fn drive_turn(
        &self,
        target: &mut Value,
        after: &mut Option<String>,
        submission_id: &str,
        evidence: &mut TurnEvidence,
    ) {
        let deadline = Instant::now() + Duration::from_secs(90);
        let mut answered = std::collections::BTreeSet::new();
        loop {
            let page = self.observe_waiting(target, after.as_deref(), 5_000);
            for update in page["live"].as_array().into_iter().flatten() {
                if let Some(stream) = update["stream"].as_str() {
                    evidence.live_streams.insert(stream.to_owned());
                }
            }
            let mut terminal = false;
            for item in page["observations"].as_array().unwrap() {
                let kind = &item["kind"];
                evidence
                    .kinds
                    .insert(kind["kind"].as_str().unwrap_or_default().to_owned());
                evidence.observations.push(item.clone());
                match kind["kind"].as_str() {
                    Some("binding_confirmed") => {
                        *target = json!({"state":"confirmed","session":kind["binding"]});
                    }
                    Some("interaction")
                        if kind["interaction"]["kind"] == "approval"
                            && answered.insert(
                                kind["interaction"]["request_id"]
                                    .as_str()
                                    .unwrap_or_default()
                                    .to_owned(),
                            ) =>
                    {
                        let interaction = &kind["interaction"];
                        assert_eq!(interaction["tool_name"], "Read", "{interaction}");
                        assert!(
                            interaction["input_preview"]
                                .as_str()
                                .is_some_and(|preview| preview.contains("/fixture/notes.txt")),
                            "approval carries the untrusted native input preview: {interaction}"
                        );
                        let response_id = format!("approve-{submission_id}");
                        let approval = self.call(
                            "respond",
                            json!({"operation":"respond","target":target,
                            "response":{"response_id":response_id,
                                "request_id":interaction["request_id"],
                                "session_id":interaction["session_id"],
                                "generation":interaction["generation"],
                                "value":{"kind":"approval","approved":true}}}),
                            target["session"]["session_id"].as_str().unwrap(),
                            None,
                        );
                        assert_eq!(
                            approval.value["kind"]["kind"], "acknowledged",
                            "approval must be acknowledged; value={} output={}",
                            approval.value, approval.output
                        );
                        evidence.approvals += 1;
                    }
                    Some("execution")
                        if kind["event"]["event"] == "submission_terminal"
                            && kind["event"]["attempt"]["submission_id"] == submission_id =>
                    {
                        terminal = true;
                    }
                    _ => {}
                }
            }
            *after = page["next_after"].as_str().map(str::to_owned);
            if terminal {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{submission_id} must reach a terminal observation; kinds={:?} last page={page}",
                evidence.kinds
            );
        }
    }
}

/// North star: a native Claude Code conversation behaves like a Bcode session end to end.
///
/// Uses the default setup-generated configuration (unverified session state) against the
/// real CLI, daemon and bundled plugin with the offline fake `claude`.
#[test]
#[allow(clippy::too_many_lines)] // One ordered journey; splitting it would hide the sequence.
fn native_claude_conversation_streams_approves_configures_and_resumes_after_restart() {
    const HOLD_MILLIS: u32 = 25_000;
    let cli = Cli::new("multi_turn");
    for oracle in [
        "rich-output",
        "gate-stream",
        "hold-stream",
        "approve-turn-1",
    ] {
        std::fs::write(cli.native.join(oracle), "enabled").unwrap();
    }
    let prepared = cli.open(SESSION, None);
    let first = cli.send_turn(
        &prepared,
        "turn-1",
        "submit-1",
        "55555555-5555-4555-8555-000000000001",
    );
    assert_eq!(first.value["kind"]["kind"], "receipt", "{}", first.value);

    // Turn 1, streaming phase. Drain durable lifecycle evidence while the fixture gates all
    // turn output, so the next held observation is genuinely waiting for native output.
    let mut target = prepared;
    let mut after: Option<String> = None;
    let mut turn1 = TurnEvidence::default();
    let record = |page: &Value, target: &mut Value, evidence: &mut TurnEvidence| {
        for item in page["observations"].as_array().unwrap() {
            let kind = &item["kind"];
            evidence
                .kinds
                .insert(kind["kind"].as_str().unwrap_or_default().to_owned());
            evidence.observations.push(item.clone());
            if kind["kind"] == "binding_confirmed" {
                *target = json!({"state":"confirmed","session":kind["binding"]});
            }
        }
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    while !cli.native.join("stream-gated.monotonic_ns").exists() {
        assert!(
            Instant::now() < deadline,
            "first turn never reached the stream gate"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    loop {
        let page = if target["state"] == "confirmed" {
            cli.observe(&target, after.as_deref())
        } else {
            cli.observe_waiting(&target, after.as_deref(), 2_000)
        };
        record(&page, &mut target, &mut turn1);
        after = page["next_after"].as_str().map(str::to_owned);
        if target["state"] == "confirmed"
            && page["observations"].as_array().is_some_and(Vec::is_empty)
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "first turn must confirm identity and reach the stream gate; last page={page}"
        );
    }
    // A held observation is released by the first live native delta, before its deadline,
    // and carries the transient live text sidecar while nothing durable describes it yet.
    let mut gate_opened = false;
    let live_text = loop {
        let (page, elapsed) = std::thread::scope(|scope| {
            let observer = scope.spawn(|| {
                let started = Instant::now();
                let page = cli.observe_waiting(&target, after.as_deref(), HOLD_MILLIS);
                (page, started.elapsed())
            });
            if !gate_opened {
                std::thread::sleep(Duration::from_secs(8));
                std::fs::write(cli.native.join("open-stream"), "opened").unwrap();
                gate_opened = true;
            }
            observer.join().unwrap()
        });
        record(&page, &mut target, &mut turn1);
        after = page["next_after"].as_str().map(str::to_owned);
        let text: String = page["live"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|update| update["stream"] == "text")
            .filter_map(|update| update["text"].as_str())
            .collect();
        if !text.is_empty() {
            assert!(
                elapsed < Duration::from_millis(u64::from(HOLD_MILLIS)),
                "live output must release the held page before its deadline ({elapsed:?})"
            );
            break text;
        }
        assert!(
            Instant::now() < deadline,
            "held page must carry live text while the segment streams; last page={page}"
        );
    };
    assert!(
        "Streaming reply turn-1".starts_with(&live_text),
        "live text is a contiguous prefix of the streamed segment: {live_text:?}"
    );
    assert!(
        !turn1.kinds.contains("text"),
        "no durable text exists while the segment is held"
    );
    std::fs::write(cli.native.join("release-stream"), "released").unwrap();

    // Turn 1, durable phase: native tool permission is answered through the canonical
    // respond path; the tool then produces its result and the turn reports usage.
    cli.drive_turn(&mut target, &mut after, "submit-1", &mut turn1);
    assert_eq!(target["state"], "confirmed", "first turn confirms identity");
    assert_eq!(turn1.approvals, 1, "exactly one native permission request");
    assert!(cli.native.join("approved-turn-1.effect").exists());
    assert!(!cli.native.join("approved-turn-1.duplicate").exists());
    for expected in [
        "interaction",
        "reasoning",
        "text",
        "tool",
        "tool_result",
        "usage",
    ] {
        assert!(
            turn1.kinds.contains(expected),
            "durable {expected} observation missing; observed {:?}",
            turn1.kinds
        );
    }
    let observations = &turn1.observations;
    let durable = |kind: &'static str| {
        observations
            .iter()
            .map(|item| &item["kind"])
            .filter(move |item| item["kind"] == kind)
    };
    assert!(
        durable("text").any(|item| item["text"] == "Streaming reply turn-1"),
        "durable text finalizes the streamed segment"
    );
    assert!(durable("reasoning").any(|item| item["text"] == "Considering turn-1"));
    assert!(durable("tool").any(|item| {
        item["native_tool_id"] == "toolu_fixture_turn-1"
            && item["name"] == "Read"
            && item["input_json"]
                .as_str()
                .is_some_and(|input| input.contains("/fixture/notes.txt"))
    }));
    assert!(
        durable("tool_result").any(|item| item["native_tool_id"] == "toolu_fixture_turn-1"
            && item["output"] == "fixture notes"
            && item["is_error"] == false)
    );
    assert!(durable("usage").any(|item| item["input_tokens"] == 12
        && item["output_tokens"] == 34
        && item["cache_read_input_tokens"] == 5
        && item["cache_creation_input_tokens"] == 6));

    // Turn 2 on the same live native process, without approval.
    let second = cli.send_turn(
        &target,
        "turn-2",
        "submit-2",
        "55555555-5555-4555-8555-000000000002",
    );
    assert_eq!(second.value["kind"]["kind"], "receipt", "{}", second.value);
    let mut turn2 = TurnEvidence::default();
    cli.drive_turn(&mut target, &mut after, "submit-2", &mut turn2);
    assert_eq!(turn2.approvals, 0);
    assert!(turn2.kinds.contains("text") && turn2.kinds.contains("tool_result"));

    // Model switch and plan mode are acknowledged native effects.
    for (mutation, setting, oracle) in [
        (
            "configure-model-1",
            json!({"kind":"model","model_id":"claude-fixture"}),
            "set-model-claude-fixture.effect",
        ),
        (
            "configure-mode-1",
            json!({"kind":"permission_mode","mode":"plan"}),
            "set-permission-mode-plan.effect",
        ),
    ] {
        let reply = cli.configure(&target, mutation, &setting);
        assert_eq!(
            reply.value["kind"],
            json!({"kind":"acknowledged","mutation_id":mutation}),
            "value={} output={}",
            reply.value,
            reply.output
        );
        assert!(cli.native.join(oracle).exists());
    }

    // Quit and reopen: the daemon stops, recovery resumes the exact native conversation.
    cli.graceful_stop();
    let restarted = cli.run(&cli.config, &["server", "start"]);
    assert!(restarted.ok, "daemon restart failed: {}", restarted.output);
    let recovered = cli.run(
        &cli.config,
        &[
            "harness",
            "recover",
            SESSION,
            "--instance",
            "offline-claude",
            "--generation",
            "1",
            "--recovery-id",
            "recover-north-star",
        ],
    );
    assert_eq!(
        recovered.value["kind"]["kind"], "opened",
        "value={} output={}",
        recovered.value, recovered.output
    );
    let binding = recovered.value["kind"]["response"].clone();
    assert_eq!(binding["generation"], 2);
    assert_eq!(
        binding["native_session_id"], target["session"]["native_session_id"],
        "recovery resumes the exact native conversation"
    );
    assert!(cli.native.join("launch-1").exists());
    assert!(!cli.native.join("launch-2").exists());
    let mut resumed = json!({"state":"confirmed","session":binding});
    let third = cli.send_turn(
        &resumed,
        "turn-3",
        "submit-3",
        "55555555-5555-4555-8555-000000000003",
    );
    assert_eq!(
        third.value["kind"]["kind"], "receipt",
        "value={} output={}",
        third.value, third.output
    );
    let mut resumed_after = None;
    let mut turn3 = TurnEvidence::default();
    cli.drive_turn(&mut resumed, &mut resumed_after, "submit-3", &mut turn3);
    assert!(turn3.kinds.contains("text"), "{:?}", turn3.kinds);
    assert!(
        turn3
            .observations
            .iter()
            .any(|item| item["kind"]["kind"] == "text" && item["kind"]["text"] == "reply turn-3")
    );
    // Host-tool bridge telemetry is retained vendor evidence, never a user-facing diagnostic.
    for evidence in [&turn1, &turn2, &turn3] {
        assert!(
            !evidence.kinds.contains("diagnostic"),
            "routine native turns emit no diagnostic notices: {:?}",
            evidence.kinds
        );
    }
    for turn in 1..=3 {
        assert!(cli.native.join(format!("turn-{turn}.effect")).exists());
        assert!(!cli.native.join(format!("turn-{turn}.duplicate")).exists());
    }
    assert!(!cli.native.join("unexpected-user.rejected").exists());
    cli.stop();
}

#[cfg(all(
    feature = "static-bundled-harness-plugin",
    feature = "static-bundled-codex-harness-plugin",
    feature = "static-bundled-question-plugin"
))]
mod recovered_question {
    use super::*;

    #[test]
    fn native_callback() {
        check("question");
    }

    #[test]
    fn bridged_tool() {
        check("bridged-question");
    }

    fn with_questions() -> Cli {
        let cli = Cli::codex();
        let config = std::fs::read_to_string(&cli.config).unwrap();
        std::fs::write(
            &cli.config,
            config.replace(
                r#"enabled = ["bcode.codex-harness", "bcode.harness"]"#,
                r#"enabled = ["bcode.codex-harness", "bcode.harness", "bcode.question"]"#,
            ),
        )
        .unwrap();
        cli
    }

    fn recover(cli: &Cli, input: &str) -> (String, Value, Value) {
        let run = |args: &[&str]| cli.run(&cli.config, args);
        let started = run(&[
            "session",
            "start",
            "--harness=offline-codex",
            "--model=gpt-fixture",
            "--cwd",
            cli.root.path().to_str().unwrap(),
            "--json",
            input,
        ]);
        assert!(started.ok, "{} {}", started.output, cli.daemon_warnings());
        let session = started.value["session_id"].as_str().unwrap();
        let list = || run(&["interaction", "list", "--json"]).value;
        let question = || {
            let listed = list();
            assert_eq!(listed.as_array().unwrap().len(), 1, "{listed}");
            assert_eq!(listed[0]["session_id"], session);
            listed[0]["request"].clone()
        };
        cli.await_activity(session, |states| states.contains(&"input_wait"));
        let old = question();
        let start = Instant::now();
        cli.graceful_stop();
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(run(&["server", "start"]).ok);
        assert_eq!(list(), json!([]));
        let recovered = run(&[
            "harness",
            "recover",
            session,
            "--instance",
            "offline-codex",
            "--generation",
            "1",
            "--recovery-id",
            "resume-question",
        ]);
        assert!(
            recovered.ok,
            "{} {}",
            recovered.output,
            cli.daemon_warnings()
        );
        let binding = &recovered.value["kind"]["response"];
        assert_eq!(binding["generation"], 2);
        assert_eq!(
            binding["native_session_id"],
            "abcd1234-0000-4000-8000-000000000001"
        );
        let new = question();
        assert_ne!(old["exchange_id"], new["exchange_id"]);
        assert_eq!(new["schema"], "bcode.harness.follow-up");
        let prompt = new["payload"]["question"].as_str().unwrap();
        assert!(
            prompt.contains("Choose one") && prompt.contains("First"),
            "{prompt}"
        );
        (session.to_owned(), old, new)
    }

    #[test]
    fn ordinary_input_finishes_without_answering_the_reminder() {
        use std::io::Write as _;

        let cli = with_questions();
        let (session, _, _) = recover(&cli, "question");
        let mut message = tempfile::tempfile().unwrap();
        message.write_all(b"I choose First").unwrap();
        message.rewind().unwrap();
        let attended = cli.run_program(
            &cli.config,
            &["session", "attend", &session],
            None,
            Stdio::from(message),
        );
        assert!(attended.ok, "{}", attended.output);
        assert_eq!(attended.value, json!({"delivered":{"queued":false}}));
        assert_one_follow_up(&cli);
        let activity = cli.run(&cli.config, &["session", "activity", &session, "--json"]);
        let own = &activity.value["own"];
        assert_eq!(own["evidence"]["input_waits"], 0);
        let states = own["states"].as_array().unwrap();
        assert!(
            !states.is_empty() && states.iter().all(|s| s == "idle" || s == "settled"),
            "{own}"
        );
        cli.stop();
    }

    fn check(input: &str) {
        let cli = with_questions();
        let (session, old, new) = recover(&cli, input);
        let run = |args: &[&str]| cli.run(&cli.config, args);
        let list = || run(&["interaction", "list", "--json"]).value;
        let answer = cli.root.path().join("answer.json");
        let respond = |request: &Value| {
            run(&[
                "interaction",
                "respond",
                request["exchange_id"].as_str().unwrap(),
                "--payload",
                answer.to_str().unwrap(),
            ])
        };
        for invalid in [
            json!({"text":"ignored"}),
            json!({"next_turn":""}),
            json!({"next_turn":" \t\n\u{2003}"}),
        ] {
            std::fs::write(&answer, invalid.to_string()).unwrap();
            assert!(!respond(&new).ok);
            assert_eq!(list()[0]["request"], new);
        }
        std::fs::write(&answer, r#"{"next_turn":"I choose First"}"#).unwrap();
        assert!(!respond(&old).ok);
        let response = respond(&new);
        assert!(response.ok, "{} {}", response.output, cli.daemon_warnings());
        assert!(!respond(&new).ok);
        assert_eq!(list(), json!([]));
        assert_one_follow_up(&cli);
        let deadline = Instant::now() + Duration::from_secs(15);
        cli.await_activity(&session, |states| {
            assert!(
                Instant::now() < deadline,
                "{states:?} {}",
                cli.daemon_warnings()
            );
            assert!(!states.contains(&"failed") && !states.contains(&"interrupted"));
            at_rest(states)
        });
        cli.stop();
    }

    fn assert_one_follow_up(cli: &Cli) {
        let log = std::fs::read_to_string(cli.root.path().join("methods.jsonl")).unwrap();
        let calls: Vec<Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let turns: Vec<_> = calls
            .iter()
            .filter(|c| c["method"] == "turn/start")
            .collect();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[1]["followUp"], true);
        assert_eq!(turns[1]["threadId"], "abcd1234-0000-4000-8000-000000000001");
        assert!(
            !calls
                .iter()
                .any(|c| c["callback"] == 91 || c["callback"] == 96 || c["method"] == "turn/steer")
        );
    }
}
