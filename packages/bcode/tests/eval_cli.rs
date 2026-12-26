//! `bcode eval` as a user runs it, with the default, relative output paths.
//!
//! The evaluated agent runs with a restricted tool set in real isolated daemons, against the
//! offline fake model provider.
//!
//! No real model provider, account or network is used.
#![cfg(all(
    unix,
    feature = "app",
    feature = "static-bundled-eval-plugin",
    feature = "static-bundled-shell-plugin",
    feature = "static-bundled-fake-provider-plugin",
    feature = "static-bundled-default-agents-plugin"
))]
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

use std::io::{Read as _, Seek as _};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use bcode_eval_models::{EvalImprovementVerdictStatus, EvalOutcome};

const RUNS: &str = "target/bcode-evals/runs";
const CAMPAIGN: &str = "target/bcode-evals/improvements/notes";

const CONFIG: &str = r#"[plugins]
default = "none"
enabled = [
    "bcode.default-agents",
    "bcode.eval",
    "bcode.fake-provider",
    "bcode.shell",
]

[model]
provider_plugin_id = "bcode.fake-provider"
model_id = "fake-echo"

[model.prompt_cache]
mode = "off"
"#;

const SUITE: &str = r#"schema_version = 1
id = "notes"
name = "Notes"

[run]
repetitions = 1
timeout_ms = 60000
isolation = "temp_copy"
randomize_case_order = false
fail_fast = false

[[variants]]
id = "build"
executor = "agent"
allowed_tools = ["shell.run"]
metadata = { agent_id = "build" }

[[cases]]
id = "note"
fixture = "input"
prompt = "Review the note."

[[cases.judges]]
type = "command"
command = "grep -q fixed note.txt"
timeout_ms = 10000

[[cases.judges]]
type = "metric_threshold"
metric = "wall_time_ms"
max = 60000
"#;

struct Project {
    root: tempfile::TempDir,
}

impl Project {
    fn new() -> Self {
        let project = Self {
            root: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir_all(project.path("work/evals/notes/input")).unwrap();
        std::fs::write(project.path("bcode.toml"), CONFIG).unwrap();
        std::fs::write(project.path("work/evals/notes/suite.toml"), SUITE).unwrap();
        project
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.path().canonicalize().unwrap().join(relative)
    }

    fn write_note(&self, text: &str) {
        std::fs::write(self.path("work/evals/notes/input/note.txt"), text).unwrap();
    }

    /// Run `bcode` in the project and return its exit status and output.
    fn bcode(&self, args: &[&str]) -> (Option<i32>, String) {
        let mut output = tempfile::tempfile().unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_bcode"))
            .env_clear()
            .env("HOME", self.root.path())
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_DATA_HOME", self.path("data"))
            .env("PATH", "/usr/bin:/bin")
            .env("BCODE_CONFIG", self.path("bcode.toml"))
            .env("BCODE_DISABLE_REMOTE_MODEL_CATALOG", "1")
            .arg("--state-root")
            .arg(self.path("state"))
            .args(args)
            .current_dir(self.path("work"))
            .stdin(Stdio::null())
            .stdout(output.try_clone().unwrap())
            .stderr(output.try_clone().unwrap())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(180);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{args:?} did not finish");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        output.rewind().unwrap();
        let mut text = Vec::new();
        output.read_to_end(&mut text).unwrap();
        (status.code(), String::from_utf8_lossy(&text).into_owned())
    }

    #[track_caller]
    fn expect(&self, code: i32, args: &[&str]) -> String {
        let (status, output) = self.bcode(args);
        assert_eq!(status, Some(code), "{args:?}:\n{output}");
        output
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        // The daemon the commands started outlives them.
        let _ = self.bcode(&["server", "stop"]);
    }
}

#[test]
fn a_campaign_runs_from_start_to_promotion_with_default_paths() {
    let project = Project::new();
    let suite = "evals/notes/suite.toml";

    project.write_note("broken\n");
    let output = project.expect(10, &["eval", "run", suite, "--run-id", "before"]);
    assert!(output.contains("result: failed (1 failed)"), "{output}");
    let before = format!("{RUNS}/before");
    project.expect(
        0,
        &[
            "eval",
            "improve",
            "start",
            suite,
            "--campaign-id",
            "notes",
            "--baseline-run",
            &before,
        ],
    );

    project.write_note("fixed\n");
    let output = project.expect(0, &["eval", "run", suite, "--run-id", "after"]);
    assert!(output.contains("result: passed (1 passed)"), "{output}");
    let after = format!("{RUNS}/after");
    let output = project.expect(
        0,
        &[
            "eval",
            "improve",
            "record",
            CAMPAIGN,
            "--summary",
            "Fix the note",
            "--run",
            &after,
        ],
    );
    assert!(output.contains("verdict: Improved"), "{output}");
    let status = project.expect(0, &["eval", "improve", "status", CAMPAIGN]);
    assert!(status.contains("Fix the note"), "{status}");
    assert!(!project.path("work").join(CAMPAIGN).join("target").exists());

    // The viewer promotes through this function; the command line has no promotion.
    let promoted =
        bcode_eval::decide_improvement_generation(&bcode_eval::EvalImprovementDecisionOptions {
            campaign: project.path("work").join(CAMPAIGN),
            generation_id: "0001".into(),
            status: EvalImprovementVerdictStatus::Promoted,
            rationale: "The note is fixed.".into(),
            actor: None,
        })
        .unwrap();
    assert_eq!(
        promoted.verdict.status,
        EvalImprovementVerdictStatus::Promoted
    );
    let status = project.expect(0, &["eval", "improve", "status", CAMPAIGN]);
    assert!(status.contains("* Best generation: `0001`"), "{status}");

    let run = bcode_eval::load_run_result(project.path("work").join(after)).unwrap();
    assert_eq!(run.outcome, Some(EvalOutcome::Passed));
}

/// The tools an agent is restricted from are its own, not those of the build agent.
///
/// No plugin here offers the agent to sessions, so the run ends as not measured right after the
/// check of its tools.
#[test]
fn a_custom_agent_is_restricted_from_its_own_tools() {
    let project = Project::new();
    std::fs::write(
        project.path("bcode.toml"),
        format!(
            "{CONFIG}\n[agent.reviewer.tools]\n\"shell.run\" = true\n\"notes.publish\" = true\n"
        ),
    )
    .unwrap();
    let suite = SUITE.replace("agent_id = \"build\"", "agent_id = \"reviewer\"");
    std::fs::write(project.path("work/evals/notes/suite.toml"), suite).unwrap();
    project.write_note("fixed\n");

    let output = project.expect(
        13,
        &[
            "eval",
            "run",
            "evals/notes/suite.toml",
            "--run-id",
            "custom",
        ],
    );
    assert!(output.contains("unknown prompt profile"), "{output}");
    let run = project.path("work").join(RUNS).join("custom");
    let overlay = find(&run, "permissions.toml").expect("tool restriction");
    let overlay: toml::Value = toml::from_str(&std::fs::read_to_string(overlay).unwrap()).unwrap();
    let expected: toml::Value =
        toml::from_str("\"shell.run\" = true\n\"notes.publish\" = false\n").unwrap();
    assert_eq!(overlay["agent"]["reviewer"]["tools"], expected);
}

fn find(directory: &std::path::Path, name: &str) -> Option<PathBuf> {
    std::fs::read_dir(directory)
        .ok()?
        .flatten()
        .find_map(|entry| {
            let path = entry.path();
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                find(&path, name)
            } else {
                (entry.file_name() == name).then_some(path)
            }
        })
}
