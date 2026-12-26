//! What `bcode session start` tells about the beginning of its first turn.
//!
//! The daemon is a real one that the command starts by itself. No real model provider, account or
//! network is used.
#![cfg(all(
    unix,
    feature = "app",
    feature = "static-bundled-fake-provider-plugin",
    feature = "static-bundled-default-agents-plugin"
))]
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

#[path = "support/stop_daemon.rs"]
mod stop_daemon;

use serde_json::Value;
use std::process::{Command, Output, Stdio};

struct Fixture {
    root: tempfile::TempDir,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        stop_daemon::stop_daemon(&mut self.command(), &self.root.path().join("state"));
    }
}

impl Fixture {
    fn new(settings: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("bcode.toml"), settings).unwrap();
        Self { root }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_bcode"));
        command
            .env_clear()
            .env("HOME", self.root.path())
            .env("XDG_CONFIG_HOME", self.root.path().join("config"))
            .env("XDG_DATA_HOME", self.root.path().join("data"))
            .env("PATH", "/usr/bin:/bin")
            .env("BCODE_CONFIG", self.root.path().join("bcode.toml"))
            .env("BCODE_DISABLE_REMOTE_MODEL_CATALOG", "1")
            .arg("--state-root")
            .arg(self.root.path().join("state"))
            .current_dir(self.root.path())
            .stdin(Stdio::null());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }
}

#[test]
fn a_turn_that_cannot_reach_a_model_is_a_failed_start() {
    let fixture = Fixture::new(
        r#"[plugins]
default = "none"
enabled = ["bcode.default-agents"]

[model]
provider_plugin_id = "missing.provider"
model_id = "missing-model"
"#,
    );
    let started = fixture.run(&["session", "start", "Do it.", "--json"]);
    let answer: Value = serde_json::from_slice(&started.stdout).expect("an answer");
    assert!(!started.status.success(), "{answer}");
    assert!(answer["session_id"].is_null(), "{answer}");
    let error = answer["error"].as_str().unwrap();
    assert!(error.contains("model provider unavailable"), "{error}");
    // Nobody works on it, so it can be given again.
    assert_eq!(answer["message_may_have_arrived"], false);

    let started = fixture.run(&["session", "start", "Do it."]);
    assert!(!started.status.success());
    assert_eq!(started.stdout, [] as [u8; 0]);
    let said = String::from_utf8_lossy(&started.stderr);
    assert!(said.contains("model provider unavailable"), "{said}");
}

#[test]
fn a_start_does_not_wait_for_the_answer_of_the_model() {
    // Its turn runs until this test cancels it.
    let fixture = Fixture::new(
        r#"[plugins]
default = "none"
enabled = ["bcode.fake-provider", "bcode.default-agents"]

[model]
provider_plugin_id = "bcode.fake-provider"
model_id = "fake-echo"

[model.prompt_cache]
mode = "off"

[model.settings]
fake_turn_delay_ms = "600000"
"#,
    );
    let started = fixture.run(&["session", "start", "Do it.", "--json"]);
    assert!(started.status.success(), "{started:?}");
    let answer: Value = serde_json::from_slice(&started.stdout).expect("an answer");
    let session = answer["session_id"].as_str().unwrap();
    let history = fixture.run(&["session", "history", session, "--limit", "200", "--json"]);
    let history = String::from_utf8_lossy(&history.stdout);
    assert!(!history.contains("model_turn_finished"), "{history}");
    // This is what ends the wait, long before its bound and before the model says anything.
    assert!(history.contains("request_context_observed"), "{history}");
    let cancelled = fixture.run(&["cancel", session]);
    assert!(cancelled.status.success(), "{cancelled:?}");
}
