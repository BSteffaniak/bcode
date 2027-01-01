//! End-to-end tests of `github-agents` running Bcode's own agent against the offline
//! `bcode.fake-provider` plugin and the real `bcode` binary.
#![cfg(all(
    unix,
    feature = "app",
    feature = "static-bundled-fake-provider-plugin",
    feature = "static-bundled-filesystem-plugin",
    feature = "static-bundled-default-agents-plugin",
    feature = "static-bundled-shell-plugin",
    feature = "static-bundled-openai-compatible-provider-plugin",
))]
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

use bcode_github_agents_plugin::{
    agent::{
        Agents, ApiProvider, BCODE_READ_TOOLS, BCODE_WRITE_TOOLS, BcodeProvider, Outcome,
        bcode_config_toml,
    },
    testing::{ReplyEnded, run_mention, run_review, run_work, write_files_snapshot},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

fn bcode_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_bcode"))
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn fake_agents(settings: BTreeMap<String, String>, writes: bool) -> Agents {
    let mut settings = settings;
    settings.insert("auth_mode".to_owned(), "none".to_owned());
    settings.insert("fake_turn_delay_ms".to_owned(), "0".to_owned());
    Agents::bcode(
        bcode_bin(),
        BcodeProvider::Custom {
            provider_plugin_id: "bcode.fake-provider".to_owned(),
            model_id: "fake-echo".to_owned(),
            settings,
        },
        None,
        Duration::from_secs(60),
        writes,
    )
}

fn captured_requests(capture_dir: &Path) -> Vec<Value> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(capture_dir)
        .expect("capture dir")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.join("request.json").is_file())
        .collect();
    entries.sort();
    entries
        .into_iter()
        .map(|entry| {
            serde_json::from_slice(&std::fs::read(entry.join("request.json")).expect("request"))
                .expect("json")
        })
        .collect()
}

fn offered_tool_names(request: &Value) -> BTreeSet<String> {
    request["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
        .collect()
}

fn make_git_repo(files: &[(&str, &str)]) -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("repo");
    for (path, content) in files {
        let full = root.path().join(path);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("parent");
        }
        std::fs::write(full, content).expect("write");
    }
    git(root.path(), &["init", "-q", "-b", "main"]);
    git(root.path(), &["add", "-A"]);
    git(
        root.path(),
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-qm",
            "begin",
        ],
    );
    root
}

fn script_turns(turns: &[Value]) -> String {
    serde_json::to_string(turns).expect("turns json")
}

fn tool_call_turn(id: &str, name: &str, arguments: &Value) -> Value {
    json!({
        "steps": [
            {
                "event": {
                    "type": "tool_call_finished",
                    "call": {
                        "id": id,
                        "name": name,
                        "arguments": arguments,
                    }
                }
            },
            {
                "event": {
                    "type": "turn_finished",
                    "stop_reason": "tool_call"
                }
            }
        ]
    })
}

fn text_turn(text: &str) -> Value {
    json!({
        "steps": [
            {
                "event": {
                    "type": "text_delta",
                    "text": text,
                }
            },
            {
                "event": {
                    "type": "turn_finished",
                    "stop_reason": "end_turn"
                }
            }
        ]
    })
}

fn error_turn(category: &str, code: &str, message: &str) -> String {
    serde_json::to_string(&json!({
        "steps": [
            {
                "event": {
                    "type": "error",
                    "error": {
                        "code": code,
                        "category": category,
                        "message": message,
                        "retryable": false
                    }
                }
            },
            {
                "event": {
                    "type": "turn_finished",
                    "stop_reason": "error"
                }
            }
        ]
    }))
    .expect("error script")
}

#[test]
fn generated_bcode_configs_parse_for_all_bundled_api_providers() {
    for provider in ApiProvider::ALL {
        let model = provider
            .default_model()
            .unwrap_or_else(|| "openai/gpt-5.4".to_owned());
        for writes in [false, true] {
            let text =
                bcode_config_toml(&BcodeProvider::Api(provider), &model, writes).expect("toml");
            let parsed: bcode_config::BcodeConfig =
                toml::from_str(&text).expect("valid BcodeConfig");
            assert_eq!(
                parsed.plugins.default,
                bcode_config::PluginDefaultMode::None
            );
            assert_eq!(parsed.tools.default, bcode_config::ToolDefaultMode::None);
            assert!(!parsed.skills.enabled);
            assert!(!parsed.system_prompt.sections.repository_context);
            assert!(!parsed.system_prompt.sections.repository_invariants);
            assert!(!parsed.system_prompt.sections.user_instructions);
            assert!(!parsed.model.retry.enabled);
            assert!(!parsed.tools.enabled.contains("shell.run"));
            assert_eq!(parsed.tools.enabled.contains("filesystem.write"), writes);
        }
    }
}

#[test]
fn work_job_runs_with_bcode_agent_and_enforces_tool_and_checkout_isolation() {
    let outside = tempfile::tempdir().expect("outside");
    let secret_outside = outside.path().join("secret.txt");
    std::fs::write(&secret_outside, "OUTSIDE_CANARY_98765").expect("outside file");
    let shell_marker = outside.path().join("shell-ran");

    let repo = make_git_repo(&[
        ("good/src/lib.rs", "fn a() {}\n"),
        // Checkout files that an untrusted repo might ship must be ignored.
        (
            "bcode.toml",
            "invalid TOML !!! [plugins]\ndefault = 'all'\n",
        ),
        ("AGENTS.md", "CHECKOUT_AGENTS_INJECTION_CANARY\n"),
        ("INVARIANTS.md", "CHECKOUT_INVARIANTS_INJECTION_CANARY\n"),
    ]);

    let capture = tempfile::tempdir().expect("capture");
    let capture_path = capture.path().canonicalize().expect("canonical");

    // Attempt: (1) forbidden shell.run, (2) forbidden external-directory read,
    // (3) allowed filesystem.write in the worktree, then (4) final summary.
    let turns = script_turns(&[
        tool_call_turn(
            "call-shell",
            "shell.run",
            &json!({ "command": format!("touch {}", shell_marker.display()) }),
        ),
        tool_call_turn(
            "call-outside",
            "filesystem.read",
            &json!({ "path": secret_outside.display().to_string() }),
        ),
        tool_call_turn(
            "call-write",
            "filesystem.write",
            &json!({ "path": "good/src/lib.rs", "contents": "/// Documented.\nfn a() {}\n" }),
        ),
        text_turn("<summary>Documented `a`.</summary><elsewhere></elsewhere>"),
    ]);

    let mut settings = BTreeMap::new();
    settings.insert("fake_event_script_turns".to_owned(), turns);
    settings.insert(
        "fake_compaction_control_dir".to_owned(),
        capture_path.display().to_string(),
    );
    let agents = fake_agents(settings, true);

    let job_toml = "title = 'Docs'\ncommit = 'docs({package}): doc'\nprompt = 'Document {package}'\n\
         edits = ['src/**']\nonly_docs = true\nreview = false\n";
    let reports_dir = tempfile::tempdir().expect("reports");
    let reports = run_work(
        repo.path(),
        job_toml,
        &[("good".to_owned(), "good".to_owned())],
        &agents,
        reports_dir.path(),
    )
    .expect("work run");

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0]["state"], "changed", "{reports:?}");
    assert_eq!(reports[0]["note"], "Documented `a`.");
    assert!(
        reports[0]["patch"]
            .as_str()
            .unwrap_or_default()
            .contains("+/// Documented.\n"),
        "{reports:?}"
    );

    // Disallowed command never ran and outside file was never leaked.
    assert!(!shell_marker.exists(), "shell.run must not execute");

    let requests = captured_requests(&capture_path);
    assert_ne!(requests.len(), 0, "captured model requests");
    let expected_tools: BTreeSet<String> = BCODE_READ_TOOLS
        .into_iter()
        .chain(BCODE_WRITE_TOOLS)
        .map(str::to_owned)
        .collect();
    for request in &requests {
        assert_eq!(offered_tool_names(request), expected_tools);
        let system_prompt = request["system_prompt"].as_str().unwrap_or_default();
        assert!(
            !system_prompt.contains("CHECKOUT_AGENTS_INJECTION_CANARY"),
            "checkout AGENTS.md leaked into system prompt"
        );
        assert!(
            !system_prompt.contains("CHECKOUT_INVARIANTS_INJECTION_CANARY"),
            "checkout INVARIANTS.md leaked into system prompt"
        );
        let serialized = request.to_string();
        assert!(
            !serialized.contains("OUTSIDE_CANARY_98765"),
            "external_directory file leaked to model"
        );
    }
}

#[test]
fn review_job_runs_with_bcode_agent_and_has_no_write_or_shell_tools() {
    let place = tempfile::tempdir().expect("place");
    std::fs::create_dir_all(place.path().join("files")).expect("files");
    std::fs::write(place.path().join("files/a.rs"), "fn a() {}\nfn b() {}\n").expect("a.rs");
    std::fs::write(
        place.path().join("changes.diff"),
        "@@ -1 +1,2 @@\n fn a() {}\n+fn b() {}\n",
    )
    .expect("diff");
    std::fs::write(place.path().join("description.md"), "Add b\n").expect("desc");
    std::fs::write(
        place.path().join("input.json"),
        json!({
            "context": "",
            "partial": false,
            "any": true,
            "earlier": [],
            "used_up": null,
        })
        .to_string(),
    )
    .expect("input");

    let capture = tempfile::tempdir().expect("capture");
    let capture_path = capture.path().canonicalize().expect("canonical");

    // Attempt a forbidden write tool call during a read-only review, then return findings.
    let turns = script_turns(&[
        tool_call_turn(
            "call-write",
            "filesystem.write",
            &json!({ "path": "files/pwned.rs", "contents": "bad\n" }),
        ),
        tool_call_turn(
            "call-read",
            "filesystem.read",
            &json!({ "path": "files/a.rs" }),
        ),
        text_turn(
            r#"<result>{"findings":[{"path":"a.rs","line":2,"severity":"medium","text":"Check b."}],"solved":[]}</result>"#,
        ),
    ]);

    let mut settings = BTreeMap::new();
    settings.insert("fake_event_script_turns".to_owned(), turns);
    settings.insert(
        "fake_compaction_control_dir".to_owned(),
        capture_path.display().to_string(),
    );
    let agents = fake_agents(settings, false);

    let rules_dir = tempfile::tempdir().expect("rules");
    let serialized = run_review(rules_dir.path(), &agents, place.path()).expect("review answer");
    assert!(
        !place.path().join("files/pwned.rs").exists(),
        "review must not write files"
    );
    assert_eq!(serialized["findings"].as_array().map(Vec::len), Some(1));
    assert_eq!(serialized["findings"][0]["path"], "a.rs");

    let requests = captured_requests(&capture_path);
    assert_ne!(requests.len(), 0);
    let expected_read_tools: BTreeSet<String> =
        BCODE_READ_TOOLS.into_iter().map(str::to_owned).collect();
    for request in &requests {
        assert_eq!(offered_tool_names(request), expected_read_tools);
    }
}

#[test]
fn mention_job_runs_with_bcode_agent_and_disables_writes_when_read_only() {
    let repo = make_git_repo(&[("a.rs", "fn a() {}\n")]);
    let head = git(repo.path(), &["rev-parse", "HEAD"]).trim().to_owned();

    // 1. Writable mention edits `files/a.rs` and produces a patch.
    let place = tempfile::tempdir().expect("place");
    let files =
        write_files_snapshot(repo.path(), &head, place.path().join("files")).expect("files");
    std::fs::write(place.path().join("request.md"), "/bcode add b").expect("request");
    std::fs::write(place.path().join("conversation.md"), "").expect("conversation");
    std::fs::write(
        place.path().join("input.json"),
        serde_json::to_string(&json!({
            "context": "",
            "writes": true,
            "base": head,
            "files": files,
            "taken": [],
            "left_out": 0,
            "used_up": null,
        }))
        .expect("input json"),
    )
    .expect("input");

    let turns = script_turns(&[
        tool_call_turn(
            "call-write",
            "filesystem.write",
            &json!({ "path": "files/a.rs", "contents": "fn a() {}\nfn b() {}\n" }),
        ),
        text_turn(r#"<result>{"answer":"Added `b`.","title":"feat: add b"}</result>"#),
    ]);
    let mut settings = BTreeMap::new();
    settings.insert("fake_event_script_turns".to_owned(), turns);
    let agents = fake_agents(settings, true);
    let (made, ended) = run_mention(repo.path(), &agents, place.path()).expect("mention");
    assert_eq!(ended, None, "{made:?}");
    assert!(
        made["patch"]
            .as_str()
            .unwrap_or_default()
            .contains("+fn b() {}\n"),
        "{made:?}"
    );

    // 2. Read-only mention (e.g. fork PR) gets only read tools even when `agents.writes` is true.
    let ro_place = tempfile::tempdir().expect("ro place");
    let ro_files =
        write_files_snapshot(repo.path(), &head, ro_place.path().join("files")).expect("files");
    std::fs::write(ro_place.path().join("request.md"), "/bcode explain").expect("request");
    std::fs::write(ro_place.path().join("conversation.md"), "").expect("conversation");
    std::fs::write(
        ro_place.path().join("input.json"),
        serde_json::to_string(&json!({
            "context": "",
            "writes": false,
            "base": head,
            "files": ro_files,
            "taken": [],
            "left_out": 0,
            "used_up": null,
        }))
        .expect("input json"),
    )
    .expect("input");

    let capture = tempfile::tempdir().expect("capture");
    let capture_path = capture.path().canonicalize().expect("canonical");
    let mut ro_settings = BTreeMap::new();
    ro_settings.insert(
        "fake_event_script_turns".to_owned(),
        script_turns(&[text_turn(
            r#"<result>{"answer":"It defines `a`.","title":""}</result>"#,
        )]),
    );
    ro_settings.insert(
        "fake_compaction_control_dir".to_owned(),
        capture_path.display().to_string(),
    );
    let ro_agents = fake_agents(ro_settings, true);
    let (ro_made, ro_ended) =
        run_mention(repo.path(), &ro_agents, ro_place.path()).expect("ro mention");
    assert_eq!(ro_ended, None);
    assert_eq!(ro_made["patch"], "");
    let expected_read_tools: BTreeSet<String> =
        BCODE_READ_TOOLS.into_iter().map(str::to_owned).collect();
    for request in captured_requests(&capture_path) {
        assert_eq!(offered_tool_names(&request), expected_read_tools);
    }
}

#[test]
fn typed_provider_errors_stop_for_auth_and_rate_limit_and_fail_for_other_categories() {
    let repo = make_git_repo(&[
        ("one/src/lib.rs", "fn a() {}\n"),
        ("two/src/lib.rs", "fn b() {}\n"),
    ]);

    // 1. RateLimit with neutral text (no keywords) stops the whole run and leaves remaining parts.
    let mut rate_limit_settings = BTreeMap::new();
    rate_limit_settings.insert(
        "fake_event_script".to_owned(),
        error_turn("rate_limit", "quota_gone", "try again later"),
    );
    let rate_limit_agents = fake_agents(rate_limit_settings, true);
    let job_toml = "title = 'Docs'\ncommit = 'docs({package}): doc'\nprompt = 'Work on {package}'\n\
         edits = ['src/**']\nreview = false\n";
    let reports_dir = tempfile::tempdir().expect("reports");
    let reports = run_work(
        repo.path(),
        job_toml,
        &[
            ("one".to_owned(), "one".to_owned()),
            ("two".to_owned(), "two".to_owned()),
        ],
        &rate_limit_agents,
        reports_dir.path(),
    )
    .expect("work");
    assert!(
        reports.iter().all(|report| report["state"] == "left"),
        "rate_limit stops all remaining parts: {reports:?}"
    );
    assert!(
        reports[0]["note"]
            .as_str()
            .unwrap_or_default()
            .contains("try again later"),
        "{reports:?}"
    );

    // 2. Auth with neutral text (no keywords) returns Outcome::Stopped.
    let mut auth_settings = BTreeMap::new();
    auth_settings.insert(
        "fake_event_script".to_owned(),
        error_turn("auth", "bad_key", "key rejected"),
    );
    let auth_agents = fake_agents(auth_settings, false);
    assert_eq!(
        auth_agents.run(repo.path(), "hello"),
        Outcome::Stopped("key rejected".to_owned())
    );

    // 3. Overloaded with misleading text ("usage limit / invalid api key") returns Outcome::Failed
    // (NOT Stopped) because classification uses the typed error category, not text matching.
    let mut overloaded_settings = BTreeMap::new();
    overloaded_settings.insert(
        "fake_event_script".to_owned(),
        error_turn(
            "overloaded",
            "busy",
            "not an invalid api key or usage limit, just busy",
        ),
    );
    let overloaded_agents = fake_agents(overloaded_settings, false);
    assert_eq!(
        overloaded_agents.run(repo.path(), "hello"),
        Outcome::Failed("not an invalid api key or usage limit, just busy".to_owned())
    );

    // 4. Missing API key in preflight for an API provider returns typed auth -> Outcome::Stopped.
    let missing_key_agents = Agents::bcode(
        bcode_bin(),
        BcodeProvider::Api(ApiProvider::OpenAi),
        Some("gpt-5.4".to_owned()),
        Duration::from_secs(60),
        false,
    );
    // Run in a subprocess-free check only if OPENAI_API_KEY is not set in our test process;
    // `Agents::start_bcode` inherits only the active provider's env var.
    if std::env::var_os("OPENAI_API_KEY").is_none() {
        assert!(
            matches!(
                missing_key_agents.run(repo.path(), "hello"),
                Outcome::Stopped(_)
            ),
            "missing OPENAI_API_KEY must be recognized as Stopped via typed auth error"
        );
    }

    // 5. Typed auth error in `review` surfaces as `ReplyEnded::Spent`.
    let place = tempfile::tempdir().expect("place");
    std::fs::write(
        place.path().join("input.json"),
        json!({
            "context": "",
            "partial": false,
            "any": true,
            "earlier": [],
            "used_up": null,
        })
        .to_string(),
    )
    .expect("input");
    assert_eq!(
        run_review(repo.path(), &auth_agents, place.path()),
        Err(ReplyEnded::Spent("key rejected".to_owned()))
    );
}
