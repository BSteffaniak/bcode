//! Commands whose settings differ from those a running daemon started with, and `bcode run`,
//! which brings settings of its own.
//!
//! The daemon is a real one that the commands start by themselves, with the offline fake model
//! provider. No real model provider, account or network is used.
#![cfg(all(
    unix,
    feature = "app",
    feature = "static-bundled-shell-plugin",
    feature = "static-bundled-fake-provider-plugin",
    feature = "static-bundled-default-agents-plugin"
))]
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

#[path = "support/stop_daemon.rs"]
mod stop_daemon;

use serde_json::Value;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const PATIENCE: Duration = Duration::from_secs(60);

/// The provider is overloaded each time it is asked, and says that trying again may help.
const OVERLOADED: &str = r#"{"steps":[{"event":{"type":"error","error":{"code":"overloaded","category":"overloaded","message":"busy","retryable":true}}},{"event":{"type":"turn_finished","stop_reason":"error"}}]}"#;

struct Reply {
    ok: bool,
    stdout: String,
    /// Everything it printed.
    output: String,
}

fn reply_of(output: &std::process::Output) -> Reply {
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    Reply {
        ok: output.status.success(),
        output: format!("{stdout}{}", String::from_utf8_lossy(&output.stderr)),
        stdout,
    }
}

struct Fixture {
    root: tempfile::TempDir,
    config: PathBuf,
    turn_delay_ms: u32,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        stop_daemon::stop_daemon(&mut self.command(), &self.root.path().join("state"));
    }
}

impl Fixture {
    /// Settings without the shell plugin, and a model whose turns take `turn_delay_ms`.
    fn new(turn_delay_ms: u32) -> Self {
        let root = tempfile::tempdir().unwrap();
        let fixture = Self {
            config: root.path().join("bcode.toml"),
            root,
            turn_delay_ms,
        };
        fixture.write_settings("");
        fixture
    }

    fn write_settings(&self, more_plugins: &str) {
        std::fs::write(
            &self.config,
            format!(
                r#"[plugins]
default = "none"
enabled = ["bcode.fake-provider", "bcode.default-agents"{more_plugins}]

[model]
provider_plugin_id = "bcode.fake-provider"
model_id = "fake-echo"

[model.prompt_cache]
mode = "off"

[model.settings]
fake_turn_delay_ms = "{}"
fake_prompt_tool_directives = "true"

[agent.build.permission.command]
"*" = "allow"

[model.profiles.quick]
provider_plugin_id = "bcode.fake-provider"
model_id = "fake-echo"

[model.profiles.quick.settings]
fake_turn_delay_ms = "0"
fake_prompt_tool_directives = "true"

[model.profiles.ci]
provider_plugin_id = "bcode.fake-provider"
model_id = "fake-echo"

[model.profiles.ci.settings]
auth_mode = "none"
fake_turn_delay_ms = "0"
fake_prompt_tool_directives = "true"

[model.profiles.overloaded]
provider_plugin_id = "bcode.fake-provider"
model_id = "fake-echo"

[model.profiles.overloaded.settings]
auth_mode = "none"
fake_turn_delay_ms = "0"
fake_event_script = '{OVERLOADED}'

[auth.profiles.mine]
backend = "sshenv"
owner_plugin_id = "bcode.fake-provider"

[auth.profiles.mine.map]
access_token = {{ env = "FAKE_ACCESS_TOKEN" }}

[contexts.entries.quick.auth.profiles.ours]
backend = "sshenv"
owner_plugin_id = "bcode.fake-provider"

[contexts.entries.quick.auth.profiles.ours.map]
access_token = {{ env = "FAKE_ACCESS_TOKEN" }}

[contexts.entries.quick.model]
provider_plugin_id = "bcode.fake-provider"
model_id = "fake-echo"

[contexts.entries.quick.model.prompt_cache]
mode = "off"

[contexts.entries.quick.model.settings]
fake_turn_delay_ms = "0"
fake_prompt_tool_directives = "true"

[contexts.entries.other.model]
provider_plugin_id = "other.provider"
model_id = "other-model"
"#,
                self.turn_delay_ms
            ),
        )
        .unwrap();
    }

    /// Without a configuration or a state root.
    fn bare_command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_bcode"));
        command
            .env_clear()
            .env("HOME", self.root.path())
            .env("XDG_CONFIG_HOME", self.root.path().join("config"))
            .env("XDG_DATA_HOME", self.root.path().join("data"))
            .env("PATH", "/usr/bin:/bin")
            .env("BCODE_DISABLE_REMOTE_MODEL_CATALOG", "1")
            .env("FAKE_ACCESS_TOKEN", "fake-token")
            .current_dir(self.root.path())
            .stdin(Stdio::null());
        command
    }

    fn command(&self) -> Command {
        let mut command = self.bare_command();
        command
            .env("BCODE_CONFIG", &self.config)
            .arg("--state-root")
            .arg(self.root.path().join("state"));
        command
    }

    fn run(&self, args: &[&str]) -> Reply {
        reply_of(&self.command().args(args).output().unwrap())
    }

    /// Start a session as `bcode machine task` does.
    fn start_session(&self, message: &str) -> String {
        self.start_session_with(&[], message)
    }

    fn start_session_with(&self, options: &[&str], message: &str) -> String {
        let reply = self.run(&[options, &["session", "start", message, "--json"]].concat());
        assert!(reply.ok, "{}", reply.output);
        let started: Value = serde_json::from_str(&reply.stdout).unwrap();
        started["session_id"].as_str().unwrap().to_owned()
    }

    /// The instance of the only daemon there is.
    fn daemon(&self) -> String {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let live = bcode_daemon_lifecycle::read_records(&self.root.path().join("state"))
            .into_iter()
            .map(|(_, record)| record)
            .filter(|record| {
                runtime.block_on(bcode_daemon_lifecycle::classify_daemon_record(record))
                    != bcode_daemon_lifecycle::DaemonRecordClassification::UnreachableStale
            })
            .map(|record| record.instance_id)
            .collect::<Vec<_>>();
        assert_eq!(live.len(), 1, "one daemon runs: {live:?}");
        live.into_iter().next().unwrap()
    }

    fn history(&self, session: &str) -> String {
        let reply = self.run(&["session", "history", session, "--limit", "200", "--json"]);
        assert!(reply.ok, "{}", reply.output);
        reply.stdout
    }

    /// Wait until the first turn of the session ended, and require that it completed.
    fn await_answer(&self, session: &str) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let history: Value = serde_json::from_str(&self.history(session)).unwrap();
            if let Some(outcome) = first_outcome(&history) {
                assert_eq!(outcome, "completed", "{history:#}");
                break;
            }
            assert!(Instant::now() < deadline, "no answer: {history:#}");
            std::thread::sleep(Duration::from_millis(100));
        }
        self.await_rest(session);
    }

    /// Wait until nothing runs in the session. The daemon still tidies up after a turn whose end
    /// it recorded.
    fn await_rest(&self, session: &str) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let status = self.run(&["session", "activity", session, "--json"]);
            assert!(status.ok, "{}", status.output);
            let activity: Value = serde_json::from_str(&status.stdout).unwrap();
            let doing = activity["own"]["states"].as_array().unwrap();
            if !doing.iter().any(|state| state == "running") {
                return;
            }
            assert!(Instant::now() < deadline, "never idle: {}", status.output);
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// How the first finished turn in `value` ended.
fn first_outcome(value: &Value) -> Option<String> {
    match value {
        Value::Object(object) => object
            .get("model_turn_finished")
            .and_then(|finished| finished["outcome"].as_str())
            .map(ToOwned::to_owned)
            .or_else(|| object.values().find_map(first_outcome)),
        Value::Array(items) => items.iter().find_map(first_outcome),
        _ => None,
    }
}

#[test]
fn a_session_starts_after_the_settings_changed_under_an_idle_daemon() {
    let fixture = Fixture::new(0);
    let before = fixture.start_session("first");
    fixture.await_answer(&before);
    let outdated = fixture.daemon();

    fixture.write_settings(r#", "bcode.shell""#);
    let after = fixture.start_session("second");
    fixture.await_answer(&after);
    let current = fixture.daemon();
    assert_ne!(outdated, current, "a daemon with the new plugins runs");

    // Settings of one command alone, which no new daemon would have, do not cost a running one.
    let refused = fixture.run(&["--context", "other", "session", "start", "third", "--json"]);
    assert!(!refused.ok, "{}", refused.output);
    assert!(
        refused.output.contains("incompatible_config"),
        "{}",
        refused.output
    );
    assert_eq!(fixture.daemon(), current);
    // The session of the earlier daemon is still there.
    assert!(fixture.history(&before).contains("first"));
}

#[test]
fn a_working_session_is_not_cut_off_by_changed_settings_and_is_named() {
    // The turn goes on until this test cancels it, however slow this computer is.
    let mut fixture = Fixture::new(600_000);
    let working = fixture.start_session("first");
    let daemon = fixture.daemon();

    fixture.write_settings(r#", "bcode.shell""#);
    let refused = fixture.run(&["session", "start", "second", "--json"]);
    assert!(!refused.ok, "{}", refused.output);
    let answer: Value = serde_json::from_str(refused.stdout.trim()).unwrap();
    let error = answer["error"].as_str().unwrap();
    assert!(error.contains(&working), "it names the session: {error}");
    assert!(
        error.contains("`bcode server stop`"),
        "it says what to do: {error}"
    );
    assert!(
        error.contains("project whose own settings"),
        "the settings need not have changed: {error}"
    );
    assert_eq!(answer["message_may_have_arrived"], false);
    // The same session is named to somebody who asks the daemon to stop, and can be found.
    let busy = fixture.run(&["server", "stop-if-idle"]);
    assert!(
        !busy.ok && busy.output.contains(&working),
        "{}",
        busy.output
    );
    let listed = fixture.run(&["session", "list", "--json"]);
    assert!(
        listed.ok && listed.output.contains(&working),
        "{}",
        listed.output
    );
    assert_eq!(fixture.daemon(), daemon, "the working daemon stays");

    // Nothing has ended it. When its work is done, the next session starts without help.
    let history: Value = serde_json::from_str(&fixture.history(&working)).unwrap();
    assert_eq!(first_outcome(&history), None, "{history:#}");
    fixture.turn_delay_ms = 0;
    fixture.write_settings("");
    let cancelled = fixture.run(&["cancel", &working]);
    assert!(cancelled.ok, "{}", cancelled.output);
    fixture.await_rest(&working);
    assert_eq!(fixture.daemon(), daemon);
    fixture.write_settings(r#", "bcode.shell""#);
    let third = fixture.start_session("third");
    fixture.await_answer(&third);
    assert_ne!(fixture.daemon(), daemon);
}

#[test]
fn sessions_that_start_together_after_a_change_share_one_new_daemon() {
    let fixture = Fixture::new(0);
    let before = fixture.start_session("first");
    fixture.await_answer(&before);
    let outdated = fixture.daemon();

    fixture.write_settings(r#", "bcode.shell""#);
    let together = std::thread::scope(|scope| {
        let starts =
            ["second", "third"].map(|message| scope.spawn(|| fixture.start_session(message)));
        starts.map(|start| start.join().unwrap())
    });
    for session in &together {
        fixture.await_answer(session);
    }
    assert_ne!(fixture.daemon(), outdated);
}

#[test]
fn a_session_starts_with_a_chosen_model_beside_a_working_one() {
    // Without a choice, a turn goes on until this test cancels it.
    let fixture = Fixture::new(600_000);
    let working = fixture.start_session("first");
    let daemon = fixture.daemon();

    for options in [
        ["--profile", "quick"].as_slice(),
        &["--context", "quick"],
        &["--profile", "quick", "--model", "fake-cache-prefix"],
        &["--profile", "quick", "--account", "mine"],
        &["--context", "quick", "--account", "ours"],
    ] {
        let chosen = fixture.start_session_with(options, "second");
        fixture.await_answer(&chosen);
        if options.contains(&"fake-cache-prefix") {
            assert!(fixture.history(&chosen).contains("fake-cache-prefix"));
        }
        // It goes on with the choice, and so does a session below it.
        let child = fixture.run(
            &[
                options,
                &["session", "create", "--parent", &chosen, "--json"],
            ]
            .concat(),
        );
        assert!(child.ok, "{}", child.output);
        let child: Value = serde_json::from_str(&child.stdout).unwrap();
        for session in [chosen.as_str(), child["id"].as_str().unwrap()] {
            let again = ["send", session, "again", "--wait", "--timeout-secs", "60"];
            let answered = fixture.run(&[options, &again].concat());
            assert!(answered.ok, "{options:?}: {}", answered.output);
        }
    }
    // A model alone, other than the one that the settings give without a profile.
    let other = fixture.start_session_with(&["--model", "fake-cache-prefix"], "third");
    assert!(fixture.history(&other).contains("fake-cache-prefix"));
    fixture.await_answer(&other);
    // They share the daemon, and the choice did not reach the session that was there before.
    assert_eq!(fixture.daemon(), daemon);
    let history: Value = serde_json::from_str(&fixture.history(&working)).unwrap();
    assert_eq!(first_outcome(&history), None, "{history:#}");
    let cancelled = fixture.run(&["cancel", &working]);
    assert!(cancelled.ok, "{}", cancelled.output);
}

#[test]
fn settings_that_a_running_daemon_cannot_check_are_refused_with_what_helps() {
    let mut fixture = Fixture::new(0);
    let before = fixture.start_session("first");
    fixture.await_answer(&before);
    let daemon = fixture.daemon();

    let mut command = fixture.command();
    command.env("BCODE_CONFIG_TOML", "[model]\nmodel_id = \"fake-tools\"\n");
    let output = command.args(["session", "create"]).output().unwrap();
    let refused = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{refused}");
    assert!(refused.contains("BCODE_CONFIG_TOML"), "{refused}");

    // A file that is neither the daemon's own nor in the user's configuration directory.
    fixture.config = fixture.root.path().join("elsewhere.toml");
    fixture.turn_delay_ms = 1;
    fixture.write_settings("");
    let refused = fixture.run(&["session", "create"]);
    assert!(!refused.ok, "{}", refused.output);
    assert!(
        refused.output.contains("managed_configuration_unavailable")
            && refused.output.contains("`bcode server stop-if-idle`"),
        "{}",
        refused.output
    );
    assert_eq!(
        fixture.daemon(),
        daemon,
        "a refusal does not cost the daemon"
    );

    let stopped = fixture.run(&["server", "stop-if-idle", "--wait"]);
    assert!(stopped.ok, "{}", stopped.output);
    let after = fixture.start_session("second");
    fixture.await_answer(&after);
    assert!(fixture.history(&before).contains("first"));
}

/// `bcode run` for `profile` as `docs/github-actions.md` describes it, with a state root of its own.
fn run_once(fixture: &Fixture, profile: &str) -> (Reply, Value) {
    run_prompt(fixture, profile, "echo this")
}

fn run_prompt(fixture: &Fixture, profile: &str, text: &str) -> (Reply, Value) {
    let state = fixture.root.path().join(format!("run-{profile}"));
    let prompt = fixture.root.path().join("prompt.txt");
    std::fs::write(&prompt, text).unwrap();
    let command = |arguments: &[&str]| {
        let mut command = fixture.bare_command();
        command
            .args(["--config-only", fixture.config.to_str().unwrap()])
            .args(["--profile", profile, "--state-root"])
            .arg(&state)
            .arg("--no-credential-discovery")
            .args(arguments);
        command
    };
    let mut run = command(&["run", "--cwd", ".", "--timeout-secs", "60", "--file"]);
    let reply = reply_of(&run.arg(&prompt).output().unwrap());
    stop_daemon::stop_daemon(&mut command(&[]), &state);
    let result = serde_json::from_str(&reply.stdout).unwrap();
    (reply, result)
}

#[test]
fn a_single_run_answers_beside_a_working_session() {
    let fixture = Fixture::new(600_000);
    let working = fixture.start_session("first");
    let daemon = fixture.daemon();

    let (reply, result) = run_once(&fixture, "ci");
    assert!(reply.ok, "{}", reply.output);
    assert_eq!(result["outcome"], "completed", "{}", reply.output);
    assert_eq!(fixture.daemon(), daemon);
    let cancelled = fixture.run(&["cancel", &working]);
    assert!(cancelled.ok, "{}", cancelled.output);
}

#[test]
fn a_single_run_reports_a_failure_instead_of_trying_again() {
    let fixture = Fixture::new(0);
    // A session goes on trying, so the end of the run below is not the provider's doing.
    let options = ["--profile", "overloaded"];
    let trying = fixture.start_session_with(&options, "first");
    let deadline = Instant::now() + PATIENCE;
    while !fixture.history(&trying).contains("Retrying automatically") {
        assert!(Instant::now() < deadline, "{}", fixture.history(&trying));
        std::thread::sleep(Duration::from_millis(100));
    }
    let cancelled = fixture.run(&["cancel", &trying]);
    assert!(cancelled.ok, "{}", cancelled.output);

    let (reply, result) = run_once(&fixture, "overloaded");
    assert!(!reply.ok, "{}", reply.output);
    assert_eq!(result["outcome"], "error", "{}", reply.output);
    // The provider's failure ended it, not the time that the run was given.
    assert!(!reply.output.contains("cancel"), "{}", reply.output);
}

/// The step of a GitHub workflow, which starts in a fresh home directory.
#[test]
fn the_github_action_gets_an_answer() {
    let fixture = Fixture::new(0);
    let root = fixture.root.path().canonicalize().unwrap();
    for directory in ["workspace", "runner"] {
        std::fs::create_dir(root.join(directory)).unwrap();
    }
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../.github/actions/run-bcode/run.sh");
    let output = Command::new("/bin/bash")
        .arg(script)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("BCODE_DISABLE_REMOTE_MODEL_CATALOG", "1")
        .env("BCODE_ACTION_BINARY", env!("CARGO_BIN_EXE_bcode"))
        .env("BCODE_ACTION_CONFIG", root.join("bcode.toml"))
        .env("BCODE_ACTION_PROFILE", "ci")
        .env("BCODE_ACTION_PROMPT", "echo this")
        .env("BCODE_ACTION_TIMEOUT", "60")
        .env("GITHUB_WORKSPACE", root.join("workspace"))
        .env("GITHUB_OUTPUT", root.join("output"))
        .env("RUNNER_TEMP", root.join("runner"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let scratch = std::fs::read_dir(root.join("runner")).unwrap().next();
    let scratch = scratch.expect("the step has a directory").unwrap().path();
    // The step ends its own daemon when that is idle; make sure of it.
    let mut stop = Command::new(env!("CARGO_BIN_EXE_bcode"));
    stop.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", scratch.join("home"))
        .env("XDG_CONFIG_HOME", scratch.join("home/config"))
        .env("XDG_DATA_HOME", scratch.join("home/data"))
        .env("XDG_STATE_HOME", scratch.join("home/state"))
        .arg("--config-only")
        .arg(root.join("bcode.toml"))
        .arg("--state-root")
        .arg(scratch.join("state"));
    stop_daemon::stop_daemon(&mut stop, &scratch.join("state"));
    let result = std::fs::read_to_string(scratch.join("result.json")).unwrap();
    let diagnostics = std::fs::read_to_string(scratch.join("diagnostics.json")).unwrap();
    assert!(output.status.success(), "{result}{diagnostics}");
    let result: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(result["outcome"], "completed", "{result}{diagnostics}");
}

/// Ask the agent to run a `bcode` that starts a session with `message`.
fn nested_start(message: &str) -> String {
    let command = format!(
        r#"printf 'seen=%s|%s|%s.\n' "${{BCODE_CONFIG##*/}}" "$BCODE_MODEL_PROFILE" "${{BCODE_CONFIG_TOML:+text}}"; printf 'nested=%s.\n' "$(bcode session start '{message}')""#
    );
    format!(
        "tool-call shell.run {}",
        serde_json::json!({ "command": command })
    )
}

/// The session that [`nested_start`] started, once its first turn ended.
fn nested_session(fixture: &Fixture, session: &str) -> String {
    fixture.await_answer(session);
    let history = fixture.history(session);
    let nested = history
        .split("nested=")
        .skip(1)
        .find_map(|rest| {
            let id = rest.split('.').next()?;
            (id.len() == 36 && !id.contains('%')).then(|| id.to_owned())
        })
        .unwrap_or_else(|| panic!("no nested session: {history}"));
    fixture.await_answer(&nested);
    nested
}

/// One daemon serves clients of different files, and has the variables of the one that started it.
#[test]
fn commands_of_a_session_get_the_file_of_its_own_client() {
    let mut fixture = Fixture::new(0);
    fixture.write_settings(r#", "bcode.shell""#);
    let first = fixture.config.clone();
    let directory = fixture.root.path().join("config/bcode");
    std::fs::create_dir_all(&directory).unwrap();
    let second = directory.join("second.toml");
    let stricter = std::fs::read_to_string(&first).unwrap().replace(
        "\"*\" = \"allow\"\n",
        "\"*\" = \"allow\"\n\"echo *\" = \"deny\"\n",
    );
    std::fs::write(&second, stricter).unwrap();

    let message = nested_start(r#"tool-call shell.run {"command":"echo ran-$((40 + 2))"}"#);
    let only_second = ["--config-only", second.to_str().unwrap()];
    // The first of them starts the daemon, whose rules allow what those of the other file deny.
    for (config, inherited, options, file, allowed) in [
        (&first, Some("quick"), vec![], "bcode.toml", true),
        (&second, None, vec![], "second.toml", false),
        (
            &second,
            None,
            vec!["--profile", "quick"],
            "second.toml",
            false,
        ),
        (
            &second,
            None,
            vec!["--context", "quick"],
            "second.toml",
            false,
        ),
        (
            &first,
            None,
            [&only_second[..], &["--profile", "quick"]].concat(),
            "second.toml",
            false,
        ),
    ] {
        fixture.config.clone_from(config);
        let mut command = fixture.command();
        if let Some(profile) = inherited {
            command.env("BCODE_MODEL_PROFILE", profile);
        }
        command
            .args(&options)
            .args(["session", "start", &message, "--json"]);
        let reply = reply_of(&command.output().unwrap());
        assert!(reply.ok, "{options:?}: {}", reply.output);
        let started: Value = serde_json::from_str(&reply.stdout).unwrap();
        let session = started["session_id"].as_str().unwrap();
        let nested = fixture.history(&nested_session(&fixture, session));
        let history = fixture.history(session);
        assert!(
            history.contains(&format!("seen={file}||.")),
            "{options:?}: {history}"
        );
        assert_eq!(nested.contains("ran-42"), allowed, "{options:?}: {nested}");
    }
}

/// Save `choice` as the user does with a slash command in the TUI.
fn save_startup_choice(directory: &std::path::Path, choice: bcode_config::preferences::Preference) {
    use std::io::Write as _;
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
    let preferences = bcode_config::preferences::SelectionPreferences {
        fixed: Some(choice),
        ..Default::default()
    };
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)
        .unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(directory.join("preferences.json"))
        .unwrap()
        .write_all(
            serde_json::json!({ "version": 1, "preferences": preferences })
                .to_string()
                .as_bytes(),
        )
        .unwrap();
}

/// The user's saved choice pins an account, and the model profile alone would use the pool.
#[test]
fn a_bcode_in_a_command_uses_the_account_that_the_user_pinned() {
    let fixture = Fixture::new(0);
    fixture.write_settings(r#", "bcode.shell""#);
    let settings = std::fs::read_to_string(&fixture.config).unwrap();
    let selection = "provider_plugin_id = \"bcode.fake-provider\"\nmodel_id = \"fake-echo\"\n";
    let own_settings =
        "[model.settings]\nfake_turn_delay_ms = \"0\"\nfake_prompt_tool_directives = \"true\"\n";
    // The file selects nothing itself, so that the saved choice counts.
    let mut settings = settings
        .replacen(selection, "", 1)
        .replacen(own_settings, "", 1);
    settings.push_str(
        r#"
[model.profiles.pooled]
provider_plugin_id = "bcode.fake-provider"
model_id = "fake-echo"
auth_pool = "all"

[model.profiles.pooled.settings]
fake_turn_delay_ms = "0"
fake_prompt_tool_directives = "true"
fake_expected_access_token = "pinned-token"

[auth.pools.all]
provider_plugin_id = "bcode.fake-provider"
profiles = ["paid", "pinned"]

[auth.profiles.paid]
backend = "env"
owner_plugin_id = "bcode.fake-provider"

[auth.profiles.paid.map]
access_token = { env = "PAID_TOKEN" }

[auth.profiles.paid.settings]
"env.PAID_TOKEN" = "paid-token"
"env.FAKE_ACCESS_TOKEN" = "paid-token"

[auth.profiles.pinned]
backend = "env"
owner_plugin_id = "bcode.fake-provider"

[auth.profiles.pinned.map]
access_token = { env = "PINNED_TOKEN" }

[auth.profiles.pinned.settings]
"env.PINNED_TOKEN" = "pinned-token"
"env.FAKE_ACCESS_TOKEN" = "pinned-token"
"#,
    );
    std::fs::write(&fixture.config, settings).unwrap();
    let config =
        bcode_config::load_config_from_paths(std::slice::from_ref(&fixture.config)).unwrap();
    let pin = bcode_config::preferences::Preference::account(&config, "pooled", "pinned").unwrap();
    save_startup_choice(&fixture.root.path().join("state/selection"), pin);

    // The provider answers a turn only with the pinned account.
    let session = fixture.start_session(&nested_start("hello"));
    let nested = nested_session(&fixture, &session);
    assert_ne!(nested, session);

    let pooled = fixture.start_session_with(&["--profile", "pooled"], "hello");
    let deadline = Instant::now() + PATIENCE;
    while !fixture.history(&pooled).contains("unexpected credentials") {
        assert!(Instant::now() < deadline, "{}", fixture.history(&pooled));
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn ordinary_and_headless_turns_enforce_server_rules_and_reject_changed_clients() {
    let fixture = Fixture::new(0);
    fixture.write_settings(r#", "bcode.shell""#);
    let settings = std::fs::read_to_string(&fixture.config).unwrap();
    let denied = settings.replace(r#""*" = "allow""#, r#""*" = "deny""#);
    std::fs::write(&fixture.config, &denied).unwrap();
    let marker = fixture.root.path().join("ran");
    let prompt = r#"tool-call shell.run {"command":"touch ran"}"#;
    let session = fixture.start_session(prompt);
    fixture.await_answer(&session);
    assert!(fixture.history(&session).contains("shell.run"));
    assert!(!marker.exists());
    let (reply, result) = run_prompt(&fixture, "ci", prompt);
    assert!(reply.ok, "{}", reply.output);
    assert_eq!(result["outcome"], "completed");
    assert!(!marker.exists());

    let refused = fixture
        .command()
        .env(
            "BCODE_CONFIG_TOML",
            r#"[agent.build.permission.command]
"*" = "allow""#,
        )
        .args(["send", &session, prompt, "--wait", "--timeout-secs", "60"])
        .output()
        .unwrap();
    let refused = reply_of(&refused);
    assert!(
        !refused.ok && refused.output.contains("permission"),
        "{}",
        refused.output
    );
    assert!(!marker.exists());

    let bypass = fixture.run(&[
        "--yolo",
        "send",
        &session,
        prompt,
        "--wait",
        "--timeout-secs",
        "60",
    ]);
    assert!(bypass.ok, "{}", bypass.output);
    assert!(marker.exists());
    std::fs::remove_file(&marker).unwrap();
    let allowed = Fixture::new(0);
    allowed.write_settings(r#", "bcode.shell""#);
    let (reply, _) = run_prompt(&allowed, "ci", prompt);
    assert!(
        reply.ok && allowed.root.path().join("ran").exists(),
        "{}",
        reply.output
    );
}

#[cfg(feature = "static-bundled-harness-plugin")]
#[test]
fn a_delegated_named_profile_cannot_grant_what_the_parent_denies() {
    let fixture = Fixture::new(0);
    fixture.write_settings(r#", "bcode.shell", "bcode.harness""#);
    let settings = std::fs::read_to_string(&fixture.config).unwrap();
    let settings = settings.replace(
        r#""*" = "allow""#,
        r#""*" = "deny"
[agent.build.permission.tools]
"harness.delegate" = "allow"
[agent.plan.permission.command]
"echo delegated" = "allow"
[plugins.config."bcode.harness"]
enabled = true"#,
    );
    std::fs::write(&fixture.config, settings).unwrap();
    let request = serde_json::json!({
        "instance_id": "bcode",
        "agent": "plan",
        "permissions": "agent_profile",
        "notify_parent": false,
        "prompt": r#"tool-call shell.run {"command":"echo delegated"}"#,
    });
    let parent = fixture.start_session(&format!("tool-call harness.delegate {request}"));
    fixture.await_answer(&parent);
    let reply = fixture.run(&["session", "children", &parent, "--json"]);
    assert!(reply.ok, "{}", reply.output);
    let page: Value = serde_json::from_str(&reply.stdout).unwrap();
    let child = page["children"][0]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{}", fixture.history(&parent)));
    fixture.await_answer(child);
    let history = fixture.history(child);
    assert!(
        history.contains("build") && history.contains("denied"),
        "{history}"
    );
}
