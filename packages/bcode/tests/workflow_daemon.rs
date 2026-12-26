//! Workflows hosted in a real daemon, driven through `bcode workflows`.
//!
//! A TOML workflow runs a `shell.exec` step and then an `agent` step against the offline fake
//! model provider. The daemon is killed while the agent's turn runs, and a new daemon on the
//! same state finishes the run, reattaching to the agent's session instead of starting another
//! (the turn the killed daemon was running is continued in that session).
//!
//! A plain session is killed mid-turn the same way: the next daemon ends the lost turn as
//! interrupted on its own, without any client attaching to the session, and schedules it again.
//!
//! An agent asked for structured output answers it the hard way: text before a tool call, then an
//! answer that is not JSON, then the right one in a correction round.
//!
//! A `shared` agent step whose turn still waits behind the calling session's own turn is aborted:
//! its turn never starts, and the running one ends by itself.
//!
//! The step comes from the shell plugin, which must be bundled and enabled for it to exist.
//!
//! No real model provider, account or network is used.
#![cfg(all(
    unix,
    feature = "app",
    feature = "static-bundled-workflow-plugin",
    feature = "static-bundled-shell-plugin",
    feature = "static-bundled-fake-provider-plugin",
    feature = "static-bundled-default-agents-plugin"
))]
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

use std::fmt::Write as _;
use std::io::{Read as _, Seek as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{PoisonError, RwLock};
use std::time::{Duration, Instant};

use serde_json::Value;

const OUTPUT_BUDGET: u64 = 4 * 1024 * 1024;

const WORKFLOW: &str = r#"
name = "build-and-review"
output_from = "{'build': steps.build.output.stdout, 'review': steps.review.output.text}"

[[steps]]
key = "build"
kind = "shell.exec"
config = { command = 'printf "built$GITHUB_TOKEN$CONFIGURED_PRIVATE$PUBLIC"' }

[[steps]]
key = "review"
kind = "agent"
needs = "build"
prompt = "Review the build."
input = "{'stdout': steps.build.output.stdout}"
"#;

const STRUCTURED: &str = r#"
name = "summarize"
output_from = "steps.summary.output"

[[steps]]
key = "summary"
kind = "agent"
prompt = "Summarize the change."

[steps.response]
type = "schema"
schema = { type = "object", properties = { risky = { type = "boolean" } }, required = ["risky"] }
"#;

const SHARED: &str = r#"
name = "shared-review"

[[steps]]
key = "review"
kind = "agent"
prompt = "Review in this session."
context = "shared"
"#;

/// Held shared by the tests that kill a daemon, and alone by the others: recovering from a kill
/// depends on time, so no further daemon may slow it down.
static MACHINE: RwLock<()> = RwLock::new(());

/// A daemon this test started; killed (SIGKILL) and reaped when dropped.
struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Reply {
    ok: bool,
    stdout: String,
    stderr: String,
}

struct Fixture {
    root: tempfile::TempDir,
    config: PathBuf,
    workspace: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::with_settings("fake_turn_delay_ms = \"4000\"")
    }

    /// A workspace with the workflows, and a fake model configured by `settings` (TOML).
    fn with_settings(settings: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let workspace = std::fs::canonicalize(root.path())
            .unwrap()
            .join("workspace");
        let workflows = workspace.join(".bcode").join("workflows");
        std::fs::create_dir_all(&workflows).unwrap();
        std::fs::write(workflows.join("build-and-review.workflow.toml"), WORKFLOW).unwrap();
        std::fs::write(workflows.join("summarize.workflow.toml"), STRUCTURED).unwrap();
        std::fs::write(workflows.join("shared-review.workflow.toml"), SHARED).unwrap();
        std::fs::write(
            workspace.join("bcode.toml"),
            "[tools.shell]\nremove_env = [\"CONFIGURED_PRIVATE\"]\n",
        )
        .unwrap();
        // By default the fake model answers each turn after a delay, long enough to kill the daemon
        // while the agent's turn runs. Short leases let the next daemon take the run over
        // quickly.
        let config = std::fs::canonicalize(root.path())
            .unwrap()
            .join("bcode.toml");
        std::fs::write(
            &config,
            format!(
                r#"[plugins]
default = "none"
enabled = [
    "bcode.workflow",
    "bcode.shell",
    "bcode.fake-provider",
    "bcode.default-agents",
]

[model]
provider_plugin_id = "bcode.fake-provider"
model_id = "fake-echo"

[model.prompt_cache]
mode = "off"

[model.settings]
{settings}

[plugins.config."bcode.workflow"]
lease_ttl_ms = 2000
"#
            ),
        )
        .unwrap();
        Self {
            root,
            config,
            workspace,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_bcode"));
        command
            .env_clear()
            .env("HOME", self.root.path())
            .env("XDG_CONFIG_HOME", self.root.path().join("config"))
            .env("XDG_DATA_HOME", self.root.path().join("data"))
            .env("PATH", "/usr/bin:/bin")
            .env("BCODE_CONFIG", &self.config)
            .env("BCODE_DISABLE_REMOTE_MODEL_CATALOG", "1")
            // A step's command inherits only the last of these.
            .env("GITHUB_TOKEN", "-token")
            .env("CONFIGURED_PRIVATE", "-configured")
            .env("PUBLIC", "-public")
            .arg("--state-root")
            .arg(self.root.path().join("state"))
            .current_dir(&self.workspace)
            .stdin(Stdio::null());
        command
    }

    /// Whether the daemon with this process id serves the state's endpoint: a daemon records
    /// itself once it has the socket.
    fn serves(&self, pid: u32) -> bool {
        let records = self.root.path().join("state").join("daemons");
        std::fs::read_dir(records).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                std::fs::read(entry.path())
                    .ok()
                    .and_then(|record| serde_json::from_slice::<Value>(&record).ok())
                    .is_some_and(|record| record["pid"] == pid)
            })
        })
    }

    /// Start a daemon and wait until it answers the workflow service.
    ///
    /// No command runs before this daemon has the socket: a command that finds no daemon starts
    /// one of its own, which could serve in this one's place and outlive its kill.
    fn daemon(&self, name: &str) -> Daemon {
        let log = std::fs::File::create(self.root.path().join(format!("{name}.log"))).unwrap();
        let child = self
            .command()
            .args(["server", "run"])
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let mut daemon = Daemon(child);
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            assert!(
                daemon.0.try_wait().unwrap().is_none(),
                "daemon {name} exited{}",
                self.logs()
            );
            if self.serves(daemon.0.id())
                && self.run(&["server", "status"]).ok
                && self.run(&["workflows", "list"]).ok
            {
                return daemon;
            }
            assert!(
                Instant::now() < deadline,
                "daemon {name} never answered{}",
                self.logs()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn run(&self, args: &[&str]) -> Reply {
        let mut out = tempfile::tempfile().unwrap();
        let mut err = tempfile::tempfile().unwrap();
        let mut child = self
            .command()
            .args(args)
            .stdout(Stdio::from(out.try_clone().unwrap()))
            .stderr(Stdio::from(err.try_clone().unwrap()))
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(90);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("bounded CLI operation timed out: {args:?}");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        out.rewind().unwrap();
        err.rewind().unwrap();
        let mut stdout = String::new();
        let mut stderr = String::new();
        out.take(OUTPUT_BUDGET).read_to_string(&mut stdout).unwrap();
        err.take(OUTPUT_BUDGET).read_to_string(&mut stderr).unwrap();
        Reply {
            ok: status.success(),
            stdout,
            stderr,
        }
    }

    fn json(&self, args: &[&str]) -> Value {
        let reply = self.run(args);
        assert!(
            reply.ok,
            "{args:?} failed: {}{}{}",
            reply.stdout,
            reply.stderr,
            self.logs()
        );
        serde_json::from_str(&reply.stdout)
            .unwrap_or_else(|error| panic!("{args:?} printed no JSON ({error}): {}", reply.stdout))
    }

    /// Inspect `run` until `done` holds.
    fn inspect_until(&self, run: &str, what: &str, done: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let snapshot = self.json(&["workflows", "inspect", run, "--json"]);
            if done(&snapshot) {
                return snapshot;
            }
            assert!(
                Instant::now() < deadline,
                "run {run} never reached {what}: {snapshot:#}{}",
                self.logs()
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn logs(&self) -> String {
        let mut logs = String::new();
        collect_logs(self.root.path(), &mut logs, 0);
        logs
    }
}

fn collect_logs(directory: &Path, logs: &mut String, depth: usize) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() && depth < 6 {
            collect_logs(&path, logs, depth + 1);
        } else if path.extension().is_some_and(|extension| extension == "log")
            && let Ok(text) = std::fs::read_to_string(&path)
        {
            let start = text.len().saturating_sub(16 * 1024);
            let start = (start..text.len())
                .find(|index| text.is_char_boundary(*index))
                .unwrap_or(text.len());
            let _ = write!(logs, "\n== {}\n{}", path.display(), &text[start..]);
        }
    }
}

/// The child session of the task executing `step`.
fn child_session(snapshot: &Value, step: &str) -> Option<String> {
    snapshot["tasks"]
        .as_array()?
        .iter()
        .find(|task| task["record"]["step_key"] == step)?
        .get("child_session")?
        .as_str()
        .map(str::to_owned)
}

fn status(snapshot: &Value) -> &str {
    snapshot["summary"]["status"].as_str().unwrap_or_default()
}

/// Every activated submission (a prompt the session started a turn for) under `value`, as
/// text.
fn activated_prompts(value: &Value, found: &mut Vec<String>) {
    match value {
        Value::Object(object) => {
            if let Some(text) = object
                .get("submission_activated")
                .and_then(|activated| activated.get("text"))
                .and_then(Value::as_str)
            {
                found.push(text.to_owned());
            }
            for field in object.values() {
                activated_prompts(field, found);
            }
        }
        Value::Array(items) => {
            for item in items {
                activated_prompts(item, found);
            }
        }
        _ => {}
    }
}

/// How many times the session received the step's prompt.
fn prompts(fixture: &Fixture, session: &str) -> usize {
    let history = fixture.json(&["session", "history", session, "--limit", "200", "--json"]);
    let mut found = Vec::new();
    activated_prompts(&history, &mut found);
    found
        .iter()
        .filter(|message| message.contains("Review the build."))
        .count()
}

#[test]
fn a_workflow_survives_its_daemon_being_killed_mid_agent_turn() {
    let _machine = MACHINE.read().unwrap_or_else(PoisonError::into_inner);
    let fixture = Fixture::new();
    let first = fixture.daemon("first");

    let started = fixture.json(&["workflows", "run", "build-and-review", "--json"]);
    let run = started["run_id"].as_str().expect("a run id").to_owned();
    let running = fixture.inspect_until(&run, "a running agent step", |snapshot| {
        child_session(snapshot, "review").is_some()
    });
    assert_eq!(status(&running), "active");
    let session = child_session(&running, "review").unwrap();

    // Kill the daemon outright while the agent's turn runs.
    drop(first);

    let _second = fixture.daemon("second");
    let done = fixture.inspect_until(&run, "its end", |snapshot| status(snapshot) != "active");
    assert_eq!(status(&done), "completed", "{done:#}{}", fixture.logs());
    assert_eq!(done["output"]["build"], "built-public", "{done:#}");
    let review = done["output"]["review"].as_str().unwrap_or_default();
    assert!(
        review.starts_with("fake: "),
        "the fake model answered: {done:#}"
    );
    assert_eq!(
        child_session(&done, "review").as_deref(),
        Some(session.as_str()),
        "the agent step kept its session"
    );
    // The killed daemon lost the turn it was running; the step continued it in the same
    // session rather than starting the agent again.
    assert_eq!(
        prompts(&fixture, &session),
        1,
        "the agent's prompt was sent once"
    );
}

/// Every model turn the session finished, as `(outcome, message)`, oldest first.
fn finished_turns(fixture: &Fixture, session: &str) -> Vec<(String, String)> {
    let history = fixture.json(&["session", "history", session, "--limit", "200", "--json"]);
    let mut finished = Vec::new();
    collect_finished(&history, &mut finished);
    finished
}

fn collect_finished(value: &Value, found: &mut Vec<(String, String)>) {
    match value {
        Value::Object(object) => {
            if let Some(finished) = object.get("model_turn_finished") {
                found.push((
                    finished["outcome"].as_str().unwrap_or_default().to_owned(),
                    finished["message"].as_str().unwrap_or_default().to_owned(),
                ));
            }
            for field in object.values() {
                collect_finished(field, found);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_finished(item, found);
            }
        }
        _ => {}
    }
}

#[test]
fn a_new_daemon_recovers_a_killed_daemons_turn_without_a_client() {
    let _machine = MACHINE.read().unwrap_or_else(PoisonError::into_inner);
    let fixture = Fixture::new();
    let first = fixture.daemon("first");
    let session = fixture.json(&["session", "create", "orphan", "--json"])["id"]
        .as_str()
        .expect("a session id")
        .to_owned();
    let sent = fixture.run(&["send", &session, "first", "--json"]);
    assert!(sent.ok, "{}{}{}", sent.stdout, sent.stderr, fixture.logs());
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let activity = fixture.json(&["session", "activity", &session, "--json"]);
        let states = activity["own"]["states"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if states.iter().any(|state| state == "running") {
            break;
        }
        assert!(Instant::now() < deadline, "the turn never started");
        std::thread::sleep(Duration::from_millis(100));
    }
    // Kill the daemon while the turn runs.
    drop(first);

    // The next daemon ends the lost turn on its own: nothing attaches to the session, and
    // reading its history does not.
    let _second = fixture.daemon("second");
    let deadline = Instant::now() + Duration::from_secs(60);
    let finished = loop {
        let finished = finished_turns(&fixture, &session);
        if !finished.is_empty() {
            break finished;
        }
        assert!(
            Instant::now() < deadline,
            "the lost turn was never recovered{}",
            fixture.logs()
        );
        std::thread::sleep(Duration::from_millis(250));
    };
    assert_eq!(finished.len(), 1, "{finished:?}");
    assert_eq!(finished[0].0, "error", "{finished:?}");
    assert!(
        bcode_session_models::is_interrupted_turn_message(&finished[0].1),
        "the turn ended as interrupted: {finished:?}"
    );
    // The session is scheduled again: a new turn runs to completion.
    let sent = fixture.run(&["send", &session, "again", "--json"]);
    assert!(sent.ok, "{}{}{}", sent.stdout, sent.stderr, fixture.logs());
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let finished = finished_turns(&fixture, &session);
        if finished.len() >= 2 {
            assert_eq!(finished[1].0, "completed", "{finished:?}");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the next turn never ran: {finished:?}"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Every response segment the session's turns ended with, oldest first.
fn segments(value: &Value, found: &mut Vec<String>) {
    match value {
        Value::Object(object) => {
            if let Some(text) = object
                .get("positioned_assistant_response_segment")
                .and_then(|segment| segment.get("text"))
                .and_then(Value::as_str)
            {
                found.push(text.to_owned());
            }
            for field in object.values() {
                segments(field, found);
            }
        }
        Value::Array(items) => {
            for item in items {
                segments(item, found);
            }
        }
        _ => {}
    }
}

#[test]
fn a_structured_answer_is_read_past_earlier_text_and_a_correction() {
    let _machine = MACHINE.write().unwrap_or_else(PoisonError::into_inner);
    // The first request of the turn writes a sentence and calls a tool; the answer after it is
    // malformed once, and the correction round gives the value.
    let call = serde_json::json!({ "id": "call-1", "name": "workflow.context", "arguments": {} });
    // The delay leaves time to read the running step's session. The script is selected by the
    // step's prompt, so the round that corrects the answer does not run it again.
    let script = serde_json::json!({ "Summarize the change.": [{ "steps": [
        { "delay_ms": 3000, "event": { "type": "text_delta", "text": "I will look at the run first." } },
        { "event": { "type": "tool_call_started", "call_id": "call-1", "name": "workflow.context" } },
        { "event": { "type": "tool_call_finished", "call": call } },
        { "event": { "type": "turn_finished", "stop_reason": "tool_call" } },
    ] }] });
    let fixture = Fixture::with_settings(&format!(
        "fake_event_script_turns_by_prompt_marker = '{script}'\n\
         fake_malformed_structured_output = \"once\"\n\
         fake_structured_output_json = '{{\"risky\": true}}'"
    ));
    let _daemon = fixture.daemon("daemon");
    let started = fixture.json(&["workflows", "run", "summarize", "--json"]);
    let run = started["run_id"].as_str().expect("a run id").to_owned();
    let running = fixture.inspect_until(&run, "its agent turn", |snapshot| {
        child_session(snapshot, "summary").is_some() || status(snapshot) != "active"
    });
    let session = child_session(&running, "summary").expect("a session");
    let done = fixture.inspect_until(&run, "its end", |snapshot| status(snapshot) != "active");
    assert_eq!(status(&done), "completed", "{done:#}{}", fixture.logs());
    assert_eq!(done["output"], serde_json::json!({ "risky": true }));

    // The turn did hold the earlier texts.
    let history = fixture.json(&["session", "history", &session, "--limit", "200", "--json"]);
    let mut found = Vec::new();
    segments(&history, &mut found);
    assert!(found[0].contains("look at the run"), "{found:?}");
    assert!(found.len() > 2, "{found:?}");
    let last = found.last().expect("a final answer");
    assert_eq!(
        serde_json::from_str::<Value>(last).expect("JSON"),
        done["output"]
    );
    assert_eq!(finished_turns(&fixture, &session).len(), 1, "one turn");
}

/// The run a `workflow.run` call in `history` started.
fn started_run(history: &Value) -> Option<String> {
    // The tool's result is JSON inside a JSON string.
    let text = history.to_string().replace('\\', "");
    let (_, rest) = text.split_once("\"run\":\"")?;
    rest.split_once('"').map(|(run, _)| run.to_owned())
}

#[test]
fn aborting_a_shared_step_takes_its_waiting_turn_out_of_the_calling_session() {
    let _machine = MACHINE.write().unwrap_or_else(PoisonError::into_inner);
    // The calling session's turn starts the workflow and goes on, so the step's turn waits.
    let call = serde_json::json!({
        "id": "call-1",
        "name": "workflow.run",
        "arguments": { "workflow": "shared-review" },
    });
    let script = serde_json::json!({ "Start the review.": [
        { "steps": [
            { "event": { "type": "tool_call_started", "call_id": "call-1", "name": "workflow.run" } },
            { "event": { "type": "tool_call_finished", "call": call } },
            { "event": { "type": "turn_finished", "stop_reason": "tool_call" } },
        ] },
        { "steps": [
            { "delay_ms": 15000, "event": { "type": "text_delta", "text": "Started." } },
            { "event": { "type": "turn_finished", "stop_reason": "end_turn" } },
        ] },
    ] });
    let fixture = Fixture::with_settings(&format!(
        "fake_event_script_turns_by_prompt_marker = '{script}'"
    ));
    let _daemon = fixture.daemon("daemon");
    let session = fixture.json(&["session", "create", "caller", "--json"])["id"]
        .as_str()
        .expect("a session id")
        .to_owned();
    let sent = fixture.run(&[
        "--dangerously-bypass-all-permissions",
        "send",
        &session,
        "Start the review.",
        "--json",
    ]);
    assert!(sent.ok, "{}{}{}", sent.stdout, sent.stderr, fixture.logs());
    let read_history =
        || fixture.json(&["session", "history", &session, "--limit", "200", "--json"]);
    let deadline = Instant::now() + Duration::from_secs(60);
    let run = loop {
        let history = read_history();
        if let Some(run) = started_run(&history) {
            break run;
        }
        assert!(
            Instant::now() < deadline,
            "the run never started: {history:#}{}",
            fixture.logs()
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    let waiting = fixture.inspect_until(&run, "its turn", |snapshot| {
        snapshot["tasks"].as_array().is_some_and(|tasks| {
            tasks
                .iter()
                .any(|task| task["record"]["state"]["checkpoint"]["turn_id"].is_string())
        }) || status(snapshot) != "active"
    });
    assert_eq!(status(&waiting), "active", "{waiting:#}{}", fixture.logs());
    let aborted = fixture.run(&["workflows", "abort", &run]);
    assert!(aborted.ok, "{}{}", aborted.stdout, aborted.stderr);
    let done = fixture.inspect_until(&run, "its end", |snapshot| status(snapshot) != "active");
    assert_eq!(status(&done), "aborted", "{done:#}{}", fixture.logs());

    // What the step's lookup reads: the admission with its producer and key.
    let history = read_history().to_string();
    assert!(
        history.contains(&format!("\"idempotency_key\":\"workflow/{run}/")),
        "{history}"
    );
    assert!(history.contains("\"submission_cancelled\""), "{history}");
    assert_eq!(
        finished_turns(&fixture, &session),
        [],
        "the calling turn still runs"
    );

    let deadline = Instant::now() + Duration::from_secs(60);
    let finished = loop {
        let finished = finished_turns(&fixture, &session);
        if !finished.is_empty() {
            break finished;
        }
        assert!(Instant::now() < deadline, "the calling turn never ended");
        std::thread::sleep(Duration::from_millis(250));
    };
    assert_eq!(finished[0].0, "completed", "{finished:?}");
    // Long enough for a turn that was still queued to start.
    std::thread::sleep(Duration::from_secs(2));
    let mut prompts = Vec::new();
    activated_prompts(&read_history(), &mut prompts);
    assert_eq!(prompts, ["Start the review."], "the step's turn never ran");
}
