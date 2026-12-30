//! Offline acceptance of chains of agents: a Claude Code session delegates to Codex, which
//! delegates to Antigravity, each through Bcode's own tools.
//!
//! All three are fixtures that speak the native protocols. No model provider, native agent, account
//! or network is used.
#![cfg(all(
    unix,
    feature = "app",
    feature = "static-bundled-antigravity-harness-plugin",
    feature = "static-bundled-claude-code-plugin",
    feature = "static-bundled-codex-harness-plugin",
    feature = "static-bundled-default-agents-plugin",
    feature = "static-bundled-harness-plugin"
))]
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
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Far more than a chain needs, also on a loaded machine.
const PATIENCE: Duration = Duration::from_secs(240);

const ALLOW_DELEGATION: &str = r#"
[agent.build.permission.tools]
"harness.delegate" = "allow"
"harness.continue" = "allow"
"harness.interrupt" = "allow"
"#;

/// Three agents that are set up in one Bcode with a state of its own.
struct Chain {
    root: tempfile::TempDir,
}

/// The message that makes the first or second agent call one tool. With `follow` it waits for the
/// child that the call starts and answers with its result.
fn orders(tool: &str, arguments: &Value, follow: bool) -> String {
    let order = json!({"tool": tool, "arguments": arguments, "follow": follow});
    format!("turn-orders {order}")
}

/// The message for the first agent that has the third one do `task`, through the second.
fn through_all(task: &str) -> String {
    let last = json!({"instance_id": "last-agy", "prompt": task});
    let middle = orders("harness_delegate", &last, true);
    let middle = json!({"instance_id": "middle-codex", "prompt": middle});
    orders("harness_delegate", &middle, true)
}

impl Chain {
    fn new(rules: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        // Paths are compared by their real names.
        let real = root.path().canonicalize().unwrap();
        let python = fixture_python::python();
        for name in ["first", "middle", "last", "work"] {
            std::fs::create_dir(real.join(name)).unwrap();
        }
        std::fs::write(real.join("first/scenario"), "multi_turn").unwrap();
        std::fs::write(real.join("first/application-idle-seconds"), "120").unwrap();
        std::fs::write(real.join("work/chatgpt-account"), "").unwrap();
        let mut config = format!(
            "[plugins]\ndefault = \"none\"\nenabled = [\"bcode.claude-code\", \
             \"bcode.codex-harness\", \"bcode.antigravity-harness\", \"bcode.harness\", \
             \"bcode.default-agents\"]\n{rules}\n[plugins.config.\"bcode.harness\"]\nenabled = true\n"
        );
        for (instance, namespace, plugin, source, settings, auth) in [
            (
                "first-claude",
                "first",
                "bcode.claude-code",
                include_str!("fixtures/harness/claude_native.py"),
                "exact_version = \"2.1.308 (Claude Code)\"\nverified_session_state = false\n\
                 verified_native_auth = true\nsetting_sources = []\nconfig_directory",
                "claude-code",
            ),
            (
                "middle-codex",
                "middle",
                "bcode.codex-harness",
                include_str!("../../../plugins/codex-harness-plugin/tests/fixtures/app_server.py"),
                "exact_version = \"0.0.0-pinned-fixture\"\ncodex_home",
                "bcode.codex",
            ),
            (
                "last-agy",
                "last",
                "bcode.antigravity-harness",
                include_str!(
                    "../../../plugins/antigravity-harness-plugin/tests/fixtures/acp_server.py"
                ),
                "exact_version = \"1.5.15\"\ngemini_dir",
                "bcode.antigravity",
            ),
        ] {
            let executable = real.join(format!("{namespace}-program"));
            let (_, body) = source.split_once('\n').unwrap();
            fixture_executable::link_warm_executable(
                &format!("#!{}\n{body}", python.display()),
                &["--version"],
                &executable,
            );
            let executable = json!(executable);
            let directory = json!(real.join(namespace));
            write!(
                config,
                "[plugins.config.\"{plugin}\".instances.{instance}]\nexecutable = {executable}\n\
                 {settings} = {directory}\n\
                 [plugins.config.\"bcode.harness\".instances.{instance}]\nenabled = true\n\
                 [plugins.config.\"bcode.harness\".instances.{instance}.instance]\n\
                 instance_id = \"{instance}\"\nplugin_id = \"{plugin}\"\n\
                 executable = {executable}\nconfig_namespace = {directory}\n\
                 [plugins.config.\"bcode.harness\".instances.{instance}.instance.auth]\n\
                 provider_id = \"{auth}\"\nprofile = \"native\"\n\
                 credential_namespace = {directory}\ncustody = \"native_managed\"\n"
            )
            .unwrap();
        }
        std::fs::write(real.join("bcode.toml"), config).unwrap();
        let chain = Self { root };
        chain.run(&["server", "prepare-image"]);
        chain.run(&["server", "start"]);
        chain
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().canonicalize().unwrap().join(name)
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_bcode"));
        command
            .env_clear()
            .env("HOME", self.path(""))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_DATA_HOME", self.path("data"))
            .env("PATH", "/usr/bin:/bin")
            .env("BCODE_CONFIG", self.path("bcode.toml"))
            .env("BCODE_DISABLE_REMOTE_MODEL_CATALOG", "1")
            .env("BCODE_LOG", "warn,bcode_server::harness=debug")
            .arg("--state-root")
            .arg(self.path("state"))
            .current_dir(self.path("work"))
            .stdin(Stdio::null());
        command
    }

    fn run(&self, args: &[&str]) -> String {
        let output = self.command().args(args).output().unwrap();
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        assert!(
            output.status.success(),
            "{args:?}: {}{}",
            text(&output.stdout),
            text(&output.stderr)
        );
        text(&output.stdout)
    }

    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.run(args)).unwrap()
    }

    /// Start the first agent with `message`, as `bcode machine task` does.
    fn start(&self, message: &str) -> String {
        let started = self.json(&[
            "session",
            "start",
            "--harness",
            "first-claude",
            "--json",
            message,
        ]);
        started["session_id"].as_str().unwrap().to_owned()
    }

    /// Look until `found` finds something.
    fn wait<T>(&self, what: &str, mut found: impl FnMut() -> Option<T>) -> T {
        let started = Instant::now();
        loop {
            if let Some(found) = found() {
                return found;
            }
            if started.elapsed() > PATIENCE {
                panic!("{what} never happened");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn lines(&self, file: &str) -> Vec<Value> {
        std::fs::read_to_string(self.path(file))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    /// What the first agent says at the end of the turn that `message` gave it.
    fn reply(&self, message: &str) -> String {
        let order: Value = serde_json::from_str(&message["turn-orders ".len()..]).unwrap();
        self.wait("the end of the first agent's turn", || {
            let mut turns = self.lines("first/replies.jsonl").into_iter();
            let turn = turns.find(|turn| turn["order"] == order)?;
            Some(turn["reply"].as_str().unwrap().to_owned())
        })
    }

    /// Send `message` to the first agent, and what it says at the end of that turn.
    fn ask(&self, first: &str, message: &str) -> String {
        self.run(&["send", first, message]);
        self.reply(message)
    }

    /// The one child of a session, once there is one.
    fn child(&self, parent: &str) -> String {
        self.wait("a child", || {
            let children = self.json(&["session", "children", parent, "--json"]);
            Some(
                children["children"].get(0)?["id"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            )
        })
    }

    fn permissions(&self) -> Vec<Value> {
        let listed = self.json(&["permission", "list", "--json"]);
        listed.as_array().unwrap().clone()
    }

    fn approve(&self, request: &Value) {
        let id = request["permission_id"].as_str().unwrap();
        self.run(&["permission", "approve", id]);
    }

    fn waiting_permission(&self) -> Value {
        self.wait("a permission request", || self.permissions().pop())
    }
}

impl Drop for Chain {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let mut logs = String::new();
            collect_logs(&self.path("state"), &mut logs, 0);
            let answers = self.lines("first/tool-answers.jsonl");
            eprintln!("tools answered {answers:#?}\nlogs: {logs}");
        }
        stop_daemon::stop_daemon(&mut self.command(), &self.path("state"));
    }
}

/// The ends of the daemon's logs.
fn collect_logs(directory: &Path, logs: &mut String, depth: usize) {
    for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() && depth < 6 {
            collect_logs(&path, logs, depth + 1);
        } else if path.extension().is_some_and(|extension| extension == "log")
            && let Ok(text) = std::fs::read(&path)
        {
            let end = String::from_utf8_lossy(&text[text.len().saturating_sub(16 * 1024)..]);
            let _ = write!(logs, "\n== {}\n{end}", path.display());
        }
    }
}

#[test]
fn the_result_of_the_third_agent_reaches_the_first() {
    let chain = Chain::new(ALLOW_DELEGATION);
    let task = through_all("hello from the third");
    let first = chain.start(&task);
    let reply = chain.reply(&task);
    assert!(reply.starts_with("settled: settled: "), "{reply}");
    assert!(reply.contains("hello from the third"), "{reply}");
    // Each agent is the child of the one that started it.
    let last = chain.child(&chain.child(&first));
    let shown = chain.json(&["session", "children", &last, "--json"]);
    assert_eq!(shown["children"], json!([]));
}

#[test]
fn a_permission_that_the_third_agent_asks_for_reaches_the_user_and_the_answer_comes_back() {
    let chain = Chain::new(ALLOW_DELEGATION);
    let task = through_all("TRIGGER_PERMISSION");
    let first = chain.start(&task);
    let request = chain.waiting_permission();
    let last = chain.child(&chain.child(&first));
    assert_eq!(request["session_id"], json!(last), "{request}");
    chain.approve(&request);
    let reply = chain.reply(&task);
    assert!(reply.contains("DONE_APPROVED"), "{reply}");
}

#[test]
fn a_permission_that_the_third_agent_asks_for_is_refused_when_nobody_attends() {
    let chain = Chain::new(&format!(
        "[agent.build.permission]\nrefuse_instead_of_asking = true\n{ALLOW_DELEGATION}"
    ));
    let task = through_all("TRIGGER_PERMISSION");
    chain.start(&task);
    let reply = chain.reply(&task);
    assert!(reply.contains("DONE_DENIED"), "{reply}");
    assert_eq!(chain.permissions(), Vec::<Value>::new());
}

#[test]
fn a_parent_approves_for_its_child_only_what_it_may_do_itself() {
    let chain = Chain::new(&format!(
        "{ALLOW_DELEGATION}\"harness.respond\" = \"allow\"\n"
    ));
    let child = json!({"instance_id": "last-agy", "prompt": "TRIGGER_PERMISSION"});
    let task = orders("harness_delegate", &child, false);
    let first = chain.start(&task);
    chain.reply(&task);
    let request = chain.waiting_permission();
    let child = chain.child(&first);
    let respond = |approve: bool| {
        let id = &request["native_request"]["request_id"];
        let answer = json!({"session_id": child, "request_id": id, "approve": approve});
        chain.ask(&first, &orders("harness_respond", &answer, false))
    };
    let reply = respond(true);
    assert!(reply.contains("managed_session_user_answers"), "{reply}");
    assert!(reply.contains("Nothing was approved"), "{reply}");
    assert_eq!(chain.permissions(), vec![request.clone()]);
    let reply = respond(false);
    assert!(reply.contains("acknowledged"), "{reply}");
    chain.wait("the end of the request", || {
        chain.permissions().is_empty().then_some(())
    });
}

#[test]
fn a_parent_approves_for_its_child_what_its_own_rules_allow() {
    // The child keeps the agent `build`, which asks; the parent goes on with one that may do it.
    let chain = Chain::new(&format!(
        "{ALLOW_DELEGATION}[agent.plan.tools]\n\"harness.respond\" = true\n\
         [agent.plan.permission]\n\
         command = {{ \"*\" = \"ask\", \"echo *\" = \"allow\" }}\n\
         [agent.plan.permission.tools]\n\"harness.respond\" = \"allow\"\n\
         \"harness.result\" = \"allow\"\n"
    ));
    let child = json!({"instance_id": "last-agy", "prompt": "TRIGGER_PERMISSION"});
    let task = orders("harness_delegate", &child, false);
    let first = chain.start(&task);
    chain.reply(&task);
    let request = chain.waiting_permission();
    let child = chain.child(&first);
    chain.run(&["session", "set-agent", &first, "plan"]);
    let id = &request["native_request"]["request_id"];
    let answer = json!({"session_id": child, "request_id": id, "approve": true});
    let reply = chain.ask(&first, &orders("harness_respond", &answer, false));
    assert!(reply.contains("acknowledged"), "{reply}");
    let look = orders("harness_result", &json!({"session_id": child}), true);
    let reply = chain.ask(&first, &look);
    assert!(reply.contains("DONE_APPROVED"), "{reply}");
    assert_eq!(chain.permissions(), Vec::<Value>::new());
}

#[test]
fn an_agent_that_may_not_delegate_is_told_which_rule_says_so_and_that_nothing_was_started() {
    let chain = Chain::new("[agent.build.permission.tools]\n\"harness.delegate\" = \"deny\"\n");
    let task = through_all("hello");
    let first = chain.start(&task);
    assert_eq!(
        chain.reply(&task),
        "refused, and nothing was started: the rule `\"harness.delegate\" = \"deny\"` in \
         permission.tools of the build agent denies harness.delegate; go on without it, or tell \
         the user that this rule is in the way"
    );
    // A name that does not exist is corrected first, as it needs no permission to say so.
    let wrong = json!({"instance_id": "codex", "prompt": "hello"});
    let reply = chain.ask(&first, &orders("harness_delegate", &wrong, false));
    for name in [
        "\"codex\" is not configured",
        "first-claude",
        "middle-codex",
        "last-agy",
        "bcode (a Bcode child)",
    ] {
        assert!(reply.contains(name), "{reply}");
    }
    let children = chain.json(&["session", "children", &first, "--json"]);
    assert_eq!(children["children"], json!([]));
    assert_eq!(chain.permissions(), Vec::<Value>::new());
}

#[test]
fn an_agent_that_nobody_attends_is_told_why_it_may_not_delegate() {
    let chain = Chain::new("[agent.build.permission]\nrefuse_instead_of_asking = true\n");
    let task = through_all("hello");
    chain.start(&task);
    let reply = chain.reply(&task);
    assert!(
        reply.starts_with("refused, and nothing was started: "),
        "{reply}"
    );
    for part in ["harness.delegate", "nobody is there to answer"] {
        assert!(reply.contains(part), "{reply}");
    }
}

#[test]
fn interrupting_the_agent_in_the_middle_ends_its_turn_and_leaves_the_others() {
    let chain = Chain::new(ALLOW_DELEGATION);
    let task = through_all("TRIGGER_PERMISSION");
    let first = chain.start(&task);
    let request = chain.waiting_permission();
    let middle = chain.child(&first);
    chain.run(&["cancel", &middle]);
    let reply = chain.reply(&task);
    assert!(reply.starts_with("interrupted: "), "{reply}");
    // The third agent still waits for its answer, and takes it.
    let last = chain.child(&middle);
    assert_eq!(chain.permissions(), vec![request.clone()]);
    chain.approve(&request);
    let look = orders("harness_result", &json!({"session_id": last}), false);
    let again = json!({"session_id": middle, "prompt": look});
    let reply = chain.ask(&first, &orders("harness_continue", &again, true));
    assert!(reply.contains("DONE_APPROVED"), "{reply}");
}

#[test]
fn a_child_that_finished_before_a_restart_of_the_daemon_is_not_called_stopped() {
    let chain = Chain::new(ALLOW_DELEGATION);
    let child = json!({"instance_id": "last-agy", "prompt": "hello before"});
    let task = orders("harness_delegate", &child, true);
    let first = chain.start(&task);
    let reply = chain.reply(&task);
    assert!(reply.contains("hello before"), "{reply}");
    let child = chain.child(&first);
    chain.run(&["server", "stop", "--force", "--yes"]);
    chain.run(&["server", "start"]);
    let look = orders("harness_result", &json!({"session_id": child}), false);
    let reply = chain.ask(&first, &look);
    assert!(reply.contains("\"activity\":\"settled\""), "{reply}");
    let read: Value = serde_json::from_str(&reply).unwrap();
    let further = json!({"session_id": child, "after": read["cursor"]});
    let reply = chain.ask(&first, &orders("harness_result", &further, false));
    assert!(
        reply.contains("\"activity\":\"no_new_activity\""),
        "{reply}"
    );
}

#[test]
fn a_restart_of_the_daemon_in_the_middle_leaves_a_chain_that_can_go_on() {
    let chain = Chain::new(ALLOW_DELEGATION);
    let first = chain.start(&through_all("TRIGGER_PERMISSION"));
    chain.waiting_permission();
    let middle = chain.child(&first);
    chain.run(&["server", "stop", "--force", "--yes"]);
    chain.run(&["server", "start"]);
    // What the interrupted agents were asked is gone with them.
    assert_eq!(chain.permissions(), Vec::<Value>::new());
    let look = orders("harness_result", &json!({"session_id": middle}), false);
    let reply = chain.ask(&first, &look);
    assert!(reply.contains("\"activity\":\"stopped\""), "{reply}");
    let again = json!({"session_id": middle, "prompt": "hello again"});
    let reply = chain.ask(&first, &orders("harness_continue", &again, true));
    assert!(
        reply.contains("Start another child with harness.delegate"),
        "{reply}"
    );
    let reply = chain.ask(&first, &through_all("hello from the third"));
    assert!(reply.contains("hello from the third"), "{reply}");
}
