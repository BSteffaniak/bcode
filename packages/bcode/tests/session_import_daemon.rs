//! Claude Code and Codex sessions imported by a real daemon, driven through the CLI.
//!
//! Both sources are handmade fixtures in a temporary directory. Each session is imported twice
//! at once and once more, opened, and continued with the offline fake model provider.
//!
//! No real model provider, account, network or user data is used.
#![cfg(all(
    unix,
    feature = "app",
    feature = "static-bundled-claude-code-session-import-plugin",
    feature = "static-bundled-codex-session-import-plugin",
    feature = "static-bundled-fake-provider-plugin",
    feature = "static-bundled-default-agents-plugin"
))]
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

const CLAUDE_SESSION: &str = "11111111-2222-4333-8444-555555555555";
const CODEX_SESSION: &str = "01900000-0000-7000-8000-000000000001";

const CONFIG: &str = r#"[plugins]
default = "none"
enabled = [
    "bcode.claude-code-session-import",
    "bcode.codex-session-import",
    "bcode.fake-provider",
    "bcode.default-agents",
]

[model]
provider_plugin_id = "bcode.fake-provider"
model_id = "fake-echo"

[model.prompt_cache]
mode = "off"
"#;

/// A daemon this test started; killed and reaped when dropped.
struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            root: tempfile::tempdir().unwrap(),
        };
        fixture.write("bcode.toml", CONFIG);
        fixture.write("work/README.md", "work");
        fixture.write("claude/.credentials.json", "{\"secret\":\"claude-secret\"}");
        fixture.write("codex/auth.json", "{\"secret\":\"codex-secret\"}");
        fixture.write(
            &format!("claude/projects/-tmp-claude-project/{CLAUDE_SESSION}.jsonl"),
            include_str!(
                "../../../plugins/claude-code-session-import-plugin/fixtures/session.jsonl"
            ),
        );
        fixture.write(
            &format!("codex/sessions/2026/05/22/rollout-1-{CODEX_SESSION}.jsonl"),
            include_str!("../../../plugins/codex-session-import-plugin/fixtures/rollout.jsonl"),
        );
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn write(&self, name: &str, content: &str) {
        let path = self.path(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_bcode"));
        command
            .env_clear()
            .env("HOME", self.root.path())
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_DATA_HOME", self.path("data"))
            .env("PATH", "/usr/bin:/bin")
            .env("BCODE_CONFIG", self.path("bcode.toml"))
            .env("BCODE_DISABLE_REMOTE_MODEL_CATALOG", "1")
            .env("CLAUDE_CONFIG_DIR", self.path("claude"))
            .env("CODEX_HOME", self.path("codex"))
            .arg("--state-root")
            .arg(self.path("state"))
            .current_dir(self.path("work"))
            .stdin(Stdio::null());
        command
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.path("daemon.log")).unwrap_or_default()
    }

    fn daemon(&self) -> Daemon {
        let log = std::fs::File::create(self.path("daemon.log")).unwrap();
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
                "the daemon exited: {}",
                self.log()
            );
            let status = self.command().args(["server", "status"]).output().unwrap();
            if status.status.success() {
                return daemon;
            }
            assert!(Instant::now() < deadline, "no answer: {}", self.log());
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn run(&self, arguments: &[&str]) -> String {
        let output = self.command().args(arguments).output().unwrap();
        assert!(
            output.status.success(),
            "{arguments:?} failed: {}{}",
            String::from_utf8_lossy(&output.stderr),
            self.log()
        );
        String::from_utf8(output.stdout).unwrap()
    }

    /// Import a session and return the identity of the Bcode session.
    fn import(&self, source: &str, external: &str) -> String {
        let output = self.run(&["session", "import", "open", "--source", source, external]);
        output.lines().next().unwrap().to_owned()
    }

    fn history(&self, session: &str) -> String {
        self.run(&["session", "history", session, "--json", "--limit", "200"])
    }
}

/// Every file below `directory` with its content and time of change.
fn contents(directory: &Path) -> BTreeMap<PathBuf, (Vec<u8>, SystemTime)> {
    let mut found = BTreeMap::new();
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(contents(&path));
        } else {
            let changed = std::fs::metadata(&path).unwrap().modified().unwrap();
            found.insert(path.clone(), (std::fs::read(&path).unwrap(), changed));
        }
    }
    found
}

/// The values under `key` anywhere in a JSON value, in order.
fn values<'a>(value: &'a Value, key: &str, found: &mut Vec<&'a Value>) {
    match value {
        Value::Object(fields) => {
            for (name, field) in fields {
                if name == key {
                    found.push(field);
                }
                values(field, key, found);
            }
        }
        Value::Array(items) => {
            for item in items {
                values(item, key, found);
            }
        }
        _ => {}
    }
}

fn strings(history: &str, key: &str) -> BTreeSet<String> {
    let history = serde_json::from_str::<Value>(history).unwrap();
    let mut found = Vec::new();
    values(&history, key, &mut found);
    found
        .into_iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

#[test]
fn imported_sessions_open_and_continue_in_the_daemon() {
    let fixture = Fixture::new();
    let sources = [fixture.path("claude"), fixture.path("codex")];
    let before = sources.each_ref().map(|source| contents(source));
    let _daemon = fixture.daemon();

    for (source, external, directory, calls) in [
        ("claude-code", CLAUDE_SESSION, "/tmp/claude-project", 4),
        ("codex", CODEX_SESSION, "/tmp/codex-project", 8),
    ] {
        let found = fixture.run(&["session", "import", "discover", "--source", source]);
        for expected in [external, "Login test", directory] {
            assert!(found.contains(expected), "{expected} is not in {found}");
        }

        let (first, second) = std::thread::scope(|scope| {
            let other = scope.spawn(|| fixture.import(source, external));
            (fixture.import(source, external), other.join().unwrap())
        });
        assert_eq!(first, second, "imports at the same time make one session");
        assert_eq!(first, fixture.import(source, external));

        let history = fixture.history(&first);
        for expected in [
            "Fix the login test",
            "I will read the test.",
            "fn login() {}",
            "Now write the changelog",
            "The user fixed the login test.",
        ] {
            assert!(history.contains(expected), "{expected} is not in {history}");
        }
        assert!(!history.contains("-secret"));
        let requested = strings(&history, "tool_call_id");
        assert_eq!(requested.len(), calls);
        assert_eq!(requested, strings(&history, "invocation_id"));

        // Opening the session starts nothing: the imported calls and prompts are only history.
        fixture.run(&["session", "summary", &first]);
        assert_eq!(history, fixture.history(&first));

        fixture.run(&["send", &first, "ping-from-test", "--wait", "--json"]);
        let continued = fixture.history(&first);
        let answers = strings(&continued, "text")
            .into_iter()
            .filter(|text| text.contains("ping-from-test"))
            .count();
        assert!(answers >= 2, "no answer in {continued}");
        assert_eq!(strings(&continued, "invocation_id"), requested);
    }

    assert_eq!(before, sources.each_ref().map(|source| contents(source)));
}
