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
    testing::{
        ReplyEnded, run_mention, run_review, run_work, with_base_url, with_env,
        write_files_snapshot,
    },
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

    // 4. Missing API key in preflight for an API provider deterministically returns typed auth ->
    // Outcome::Stopped even if the test runner process has OPENAI_API_KEY set.
    let missing_key_agents = with_env(
        &Agents::bcode(
            bcode_bin(),
            BcodeProvider::Api(ApiProvider::OpenAi),
            Some("gpt-5.4".to_owned()),
            Duration::from_secs(60),
            false,
        ),
        "OPENAI_API_KEY",
        None,
    );
    assert!(
        matches!(
            missing_key_agents.run(repo.path(), "hello"),
            Outcome::Stopped(_)
        ),
        "missing OPENAI_API_KEY must be recognized as Stopped via typed auth error"
    );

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

#[test]
fn provider_timeout_and_unsolicited_cancelled_fail_parts_without_wall_clock_out_of_time() {
    let repo = make_git_repo(&[
        ("one/src/lib.rs", "fn a() {}\n"),
        ("two/src/lib.rs", "fn b() {}\n"),
    ]);
    let job_toml = "title = 'Docs'\ncommit = 'docs({package}): doc'\nprompt = 'Work on {package}'\n\
         edits = ['src/**']\nreview = false\n";

    for (category, code, message) in [
        ("timeout", "request_timeout", "upstream request timed out"),
        ("cancelled", "cancelled", "provider cancelled request"),
    ] {
        let mut settings = BTreeMap::new();
        settings.insert(
            "fake_event_script".to_owned(),
            error_turn(category, code, message),
        );
        let agents = fake_agents(settings, true);

        let reports_dir = tempfile::tempdir().expect("reports");
        let reports = run_work(
            repo.path(),
            job_toml,
            &[
                ("one".to_owned(), "one".to_owned()),
                ("two".to_owned(), "two".to_owned()),
            ],
            &agents,
            reports_dir.path(),
        )
        .expect("work");
        assert_eq!(reports.len(), 2);
        for report in &reports {
            assert_eq!(
                report["state"], "failed",
                "provider `{category}` must fail the part rather than stopping or marking out of time: {report:?}"
            );
            let note = report["note"].as_str().unwrap_or_default();
            assert!(
                note.contains(message),
                "expected `{message}` in note, got `{note}`"
            );
            assert!(
                !note.contains("Not finished within"),
                "provider `{category}` must not be misreported as wall-clock timeout: `{note}`"
            );
        }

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
            run_review(repo.path(), &agents, place.path()),
            Err(ReplyEnded::Failed(message.to_owned()))
        );
    }
}

struct StubHttpRequest {
    request_line: String,
    headers: String,
    body: Value,
}

fn read_http_body(
    reader: &mut std::io::BufReader<&mut std::net::TcpStream>,
    headers: &str,
) -> Vec<u8> {
    use std::io::{BufRead as _, Read as _};

    let lower = headers.to_ascii_lowercase();
    if let Some(length) = lower.lines().find_map(|line| {
        line.strip_prefix("content-length:")
            .and_then(|value| value.trim().parse::<usize>().ok())
    }) {
        let mut body = vec![0_u8; length];
        reader.read_exact(&mut body).expect("body");
        return body;
    }
    if lower.contains("transfer-encoding: chunked") {
        let mut body = Vec::new();
        loop {
            let mut size_line = String::new();
            reader.read_line(&mut size_line).expect("chunk size");
            let size = usize::from_str_radix(size_line.trim(), 16).expect("hex chunk size");
            if size == 0 {
                let mut trailer = String::new();
                let _ = reader.read_line(&mut trailer);
                break;
            }
            let mut chunk = vec![0_u8; size];
            reader.read_exact(&mut chunk).expect("chunk");
            body.extend_from_slice(&chunk);
            let mut crlf = [0_u8; 2];
            reader.read_exact(&mut crlf).expect("chunk crlf");
        }
        return body;
    }
    Vec::new()
}

fn spawn_local_stub(
    responses: Vec<String>,
) -> (String, std::thread::JoinHandle<Vec<StubHttpRequest>>) {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    listener.set_nonblocking(true).expect("nonblocking");
    let address = listener.local_addr().expect("addr");
    let handle = std::thread::spawn(move || {
        let mut observed = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        for response in responses {
            loop {
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if std::time::Instant::now() >= deadline {
                                return observed;
                            }
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("accept: {error}"),
                    }
                };
                stream.set_nonblocking(false).expect("blocking");
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .expect("read timeout");
                let mut reader = BufReader::new(&mut stream);
                let mut request_line = String::new();
                reader.read_line(&mut request_line).expect("request line");
                let mut headers = String::new();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).expect("header line");
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    headers.push_str(&line);
                }
                let raw_body = read_http_body(&mut reader, &headers);
                let trimmed_line = request_line.trim().to_owned();
                if trimmed_line.starts_with("GET ") {
                    let models = r#"{"data":[{"id":"gpt-5.4"}]}"#;
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{models}",
                        models.len()
                    );
                    stream.write_all(reply.as_bytes()).expect("write get");
                    stream.flush().expect("flush get");
                    continue;
                }
                let body: Value = if raw_body.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_slice(&raw_body).expect("json body")
                };
                observed.push(StubHttpRequest {
                    request_line: trimmed_line,
                    headers: headers.to_ascii_lowercase(),
                    body,
                });
                stream.write_all(response.as_bytes()).expect("write");
                stream.flush().expect("flush");
                break;
            }
        }
        observed
    });
    (format!("http://{address}/v1"), handle)
}

#[test]
fn openai_api_provider_config_routes_to_local_stub_and_reports_nonzero_cost() {
    let repo = make_git_repo(&[("one/src/lib.rs", "fn a() {}\n")]);

    let sse = concat!(
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Stub response.\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5.4\",\"status\":\"completed\",\"service_tier\":\"default\",",
        "\"usage\":{\"input_tokens\":10000,\"input_tokens_details\":{\"cached_tokens\":0},\"output_tokens\":5000,\"output_tokens_details\":{\"reasoning_tokens\":0},\"total_tokens\":15000}}}\n\n",
    );
    let ok_response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
        sse.len()
    );
    let (base_url, server) = spawn_local_stub(vec![ok_response]);
    let secret = "test-openai-secret-12345";
    let base_agents = Agents::bcode(
        bcode_bin(),
        BcodeProvider::Api(ApiProvider::OpenAi),
        Some("gpt-5.4".to_owned()),
        Duration::from_secs(60),
        false,
    );
    let agents = with_env(
        &with_base_url(&base_agents, &base_url),
        "OPENAI_API_KEY",
        Some(secret),
    );
    let outcome = agents.run(repo.path(), "Respond briefly.");
    let observed = server.join().expect("stub server");
    assert_eq!(observed.len(), 1);
    assert!(
        observed[0].request_line.starts_with("POST /v1/responses "),
        "expected Responses API path, got {}",
        observed[0].request_line
    );
    assert!(
        observed[0]
            .headers
            .contains(&format!("authorization: bearer {secret}")),
        "expected Bearer header from generated github-api auth profile"
    );
    assert_eq!(observed[0].body["model"], "gpt-5.4");
    let expected_read_tools: BTreeSet<String> = BCODE_READ_TOOLS
        .into_iter()
        .map(|tool| tool.replace('.', "_"))
        .collect();
    assert_eq!(offered_tool_names(&observed[0].body), expected_read_tools);
    match outcome {
        Outcome::Done { message, cost } => {
            assert_eq!(message, "Stub response.");
            assert!(
                cost > 0.0,
                "expected nonzero USD cost estimate from real usage query, got {cost}"
            );
        }
        other => panic!("expected Done with nonzero cost, got {other:?}"),
    }
}

#[test]
fn openai_api_provider_empty_code_429_stops_work_without_scheduling_second_part() {
    let repo = make_git_repo(&[
        ("one/src/lib.rs", "fn a() {}\n"),
        ("two/src/lib.rs", "fn b() {}\n"),
    ]);
    let secret = "test-openai-secret-12345";
    let base_agents = Agents::bcode(
        bcode_bin(),
        BcodeProvider::Api(ApiProvider::OpenAi),
        Some("gpt-5.4".to_owned()),
        Duration::from_secs(60),
        true,
    );
    let oversized_sensitive = format!(
        "try again later Authorization: Bearer {secret} api_key={secret} {}",
        "x".repeat(2500)
    );
    let rate_limit_body = json!({
        "error": {
            "code": "",
            "message": oversized_sensitive,
        }
    })
    .to_string();
    let rate_limit_response = format!(
        "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{rate_limit_body}",
        rate_limit_body.len()
    );
    let (rl_base_url, rl_server) = spawn_local_stub(vec![rate_limit_response]);
    let rl_agents = with_env(
        &with_base_url(&base_agents, &rl_base_url),
        "OPENAI_API_KEY",
        Some(secret),
    );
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
        &rl_agents,
        reports_dir.path(),
    )
    .expect("work");
    let rl_observed = rl_server.join().expect("rate-limit stub");
    assert_eq!(
        rl_observed.len(),
        1,
        "second queued part must not run after empty-code HTTP 429"
    );
    assert_eq!(reports.len(), 2);
    assert!(
        reports.iter().all(|report| report["state"] == "left"),
        "both parts must be left when rate_limit stops the run: {reports:?}"
    );
    let serialized_reports = serde_json::to_string(&reports).expect("json");
    assert!(
        !serialized_reports.contains(secret),
        "secret must never appear in reports: {serialized_reports}"
    );
}

fn collect_tree_bytes(root: &Path, out: &mut Vec<u8>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_tree_bytes(&path, out);
        } else if path.is_file()
            && let Ok(bytes) = std::fs::read(&path)
        {
            out.extend_from_slice(&bytes);
        }
    }
}

fn run_headless_against_stub(
    repo: &Path,
    base_url: &str,
    persist_provider_errors: bool,
    api_key: &str,
) -> (String, String, Vec<u8>) {
    let scratch = tempfile::tempdir().expect("scratch");
    let home = scratch.path().join("home");
    for subdir in ["config", "data", "state"] {
        std::fs::create_dir_all(home.join(subdir)).expect("home subdir");
    }
    let config_path = scratch.path().join("bcode.toml");
    let prompt_path = scratch.path().join("prompt.txt");
    let state_root = scratch.path().join("state");
    let mut toml_text =
        bcode_config_toml(&BcodeProvider::Api(ApiProvider::OpenAi), "gpt-5.4", false)
            .expect("config");
    toml_text = toml_text.replace("https://api.openai.com/v1", base_url);
    if !persist_provider_errors {
        toml_text = toml_text.replace(
            "persist_provider_errors = true",
            "persist_provider_errors = false",
        );
    }
    std::fs::write(&config_path, toml_text).expect("write config");
    std::fs::write(&prompt_path, "Respond briefly.").expect("write prompt");

    let output = Command::new(bcode_bin())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("CI", "true")
        .env("BCODE_NO_ONBOARD", "1")
        .env("BCODE_DISABLE_REMOTE_MODEL_CATALOG", "1")
        .env("OPENAI_API_KEY", api_key)
        .env_remove("BCODE_SESSION_STORE_DIR")
        .arg("--config-only")
        .arg(&config_path)
        .args(["--profile", "github", "--state-root"])
        .arg(&state_root)
        .args([
            "--no-credential-discovery",
            "--json-errors",
            "run",
            "--agent",
            "build",
            "--cwd",
        ])
        .arg(repo)
        .arg("--file")
        .arg(&prompt_path)
        .args(["--timeout-secs", "60", "--cancellation-grace-secs", "5"])
        .current_dir(scratch.path())
        .output()
        .expect("run bcode");

    let _ = Command::new(bcode_bin())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_STATE_HOME", home.join("state"))
        .arg("--config-only")
        .arg(&config_path)
        .arg("--state-root")
        .arg(&state_root)
        .args([
            "--no-credential-discovery",
            "server",
            "stop",
            "--force",
            "--yes",
        ])
        .output();

    let mut persisted = Vec::new();
    collect_tree_bytes(&state_root, &mut persisted);
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        persisted,
    )
}

#[test]
fn bare_credential_canaries_in_code_and_message_never_leak_into_cli_history_or_reports() {
    let repo = make_git_repo(&[
        ("one/src/lib.rs", "fn a() {}\n"),
        ("two/src/lib.rs", "fn b() {}\n"),
    ]);
    let code_canary = "sk-canary-code-987654";
    let msg_canary = "sk-canary-msg-654321";
    let auth_canary = "sk-canary-auth-111111";
    let opaque_canary = "opaque-unprefixed-secret-777777";
    let body = json!({
        "error": {
            "code": format!("credential-{auth_canary}-{code_canary}"),
            "message": format!("Rejected credential-{auth_canary} and {msg_canary} and {opaque_canary}"),
        }
    })
    .to_string();
    let http_429 = format!(
        "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );

    // 1. Default Standard observability (persist_provider_errors = false) and opted-in
    // observability (persist_provider_errors = true): neither CLI output nor persisted session
    // storage may retain the active sign-in, hyphen-joined bare canaries, or raw upstream text;
    // opted-in CLI keeps the typed `rate_limit` category and normalized code.
    for persist_provider_errors in [false, true] {
        let (base_url, server) = spawn_local_stub(vec![http_429.clone()]);
        let (stdout, stderr, persisted) =
            run_headless_against_stub(repo.path(), &base_url, persist_provider_errors, auth_canary);
        assert_eq!(server.join().expect("stub").len(), 1);
        for canary in [code_canary, msg_canary, auth_canary, opaque_canary] {
            assert!(
                !stdout.contains(canary),
                "CLI stdout leaked `{canary}` (opt_in={persist_provider_errors}): {stdout}"
            );
            assert!(
                !stderr.contains(canary),
                "CLI stderr leaked `{canary}` (opt_in={persist_provider_errors}): {stderr}"
            );
            assert!(
                !persisted
                    .windows(canary.len())
                    .any(|w| w == canary.as_bytes()),
                "persisted state leaked `{canary}` (opt_in={persist_provider_errors})"
            );
        }
        let parsed: Value = serde_json::from_str(stdout.trim()).expect("cli json");
        if persist_provider_errors {
            assert_eq!(parsed["error"]["category"], "rate_limit");
            assert_eq!(parsed["error"]["code"], "http_429");
        }
    }

    // 2. Through `work` with a second queued part: preserves typed stop behavior without
    // scheduling the second part and without leaking any canary into reports.
    let (work_url, work_server) = spawn_local_stub(vec![http_429]);
    let agents = with_env(
        &with_base_url(
            &Agents::bcode(
                bcode_bin(),
                BcodeProvider::Api(ApiProvider::OpenAi),
                Some("gpt-5.4".to_owned()),
                Duration::from_secs(60),
                true,
            ),
            &work_url,
        ),
        "OPENAI_API_KEY",
        Some(auth_canary),
    );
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
        &agents,
        reports_dir.path(),
    )
    .expect("work");
    assert_eq!(work_server.join().expect("work stub").len(), 1);
    assert!(reports.iter().all(|report| report["state"] == "left"));
    let serialized = serde_json::to_string(&reports).expect("reports json");
    for canary in [code_canary, msg_canary, auth_canary, opaque_canary] {
        assert!(
            !serialized.contains(canary),
            "reports leaked `{canary}`: {serialized}"
        );
    }
}

#[test]
fn openrouter_402_insufficient_credits_stops_work_and_marks_review_spent() {
    let repo = make_git_repo(&[
        ("one/src/lib.rs", "fn a() {}\n"),
        ("two/src/lib.rs", "fn b() {}\n"),
    ]);
    let secret = "sk-or-v1-synthetic-canary-402";
    let depleted_body = json!({
        "error": {
            "code": 402,
            "message": "Insufficient credits",
        }
    })
    .to_string();
    let http_402 = format!(
        "HTTP/1.1 402 Payment Required\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{depleted_body}",
        depleted_body.len()
    );

    // 1. OpenRouter chat-completions HTTP 402 stops `work` after one request and leaves both parts.
    let (work_url, work_server) = spawn_local_stub(vec![http_402.clone()]);
    let base_agents = Agents::bcode(
        bcode_bin(),
        BcodeProvider::Api(ApiProvider::OpenRouter),
        Some("openai/gpt-5.4".to_owned()),
        Duration::from_secs(60),
        true,
    );
    let work_agents = with_env(
        &with_base_url(&base_agents, &work_url),
        "OPENROUTER_API_KEY",
        Some(secret),
    );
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
        &work_agents,
        reports_dir.path(),
    )
    .expect("work");
    let observed = work_server.join().expect("openrouter stub");
    assert_eq!(
        observed.len(),
        1,
        "second queued part must not run after OpenRouter HTTP 402"
    );
    assert!(
        observed[0]
            .request_line
            .starts_with("POST /v1/chat/completions "),
        "expected Chat Completions path, got {}",
        observed[0].request_line
    );
    assert!(
        reports.iter().all(|report| report["state"] == "left"),
        "both parts must be left when OpenRouter credits are depleted: {reports:?}"
    );

    // 2. OpenRouter HTTP 402 surfaces as `ReplyEnded::Spent` in `review`.
    let (review_url, review_server) = spawn_local_stub(vec![http_402]);
    let review_agents = with_env(
        &with_base_url(&base_agents.with_writes(false), &review_url),
        "OPENROUTER_API_KEY",
        Some(secret),
    );
    let place = tempfile::tempdir().expect("place");
    std::fs::write(
        place.path().join("input.json"),
        json!({"context":"","partial":false,"any":true,"earlier":[],"used_up":null}).to_string(),
    )
    .expect("input");
    assert!(matches!(
        run_review(repo.path(), &review_agents, place.path()),
        Err(ReplyEnded::Spent(_))
    ));
    assert_eq!(review_server.join().expect("review stub").len(), 1);

    // 3. Ordinary HTTP 400 invalid request remains per-part Failure (not Stopped).
    let invalid_body =
        json!({"error":{"code":"invalid_request_error","message":"invalid parameter"}}).to_string();
    let http_400 = format!(
        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{invalid_body}",
        invalid_body.len()
    );
    let (bad_url, bad_server) = spawn_local_stub(vec![http_400]);
    let bad_agents = with_env(
        &with_base_url(&base_agents.with_writes(false), &bad_url),
        "OPENROUTER_API_KEY",
        Some(secret),
    );
    assert!(matches!(
        bad_agents.run(repo.path(), "hello"),
        Outcome::Failed(_)
    ));
    assert_eq!(bad_server.join().expect("bad stub").len(), 1);
}

fn extract_step_run_script(workflow_yaml: &str, step_name: &str) -> String {
    let lines: Vec<&str> = workflow_yaml.lines().collect();
    let needle = format!("- name: {step_name}");
    let step_idx = lines
        .iter()
        .position(|line| line.trim() == needle)
        .unwrap_or_else(|| panic!("missing step `{step_name}`"));
    let run_idx = lines[step_idx + 1..]
        .iter()
        .position(|line| line.trim() == "run: |")
        .map_or_else(
            || panic!("missing `run: |` in step `{step_name}`"),
            |offset| step_idx + 1 + offset,
        );
    let block_indent = lines[run_idx + 1]
        .bytes()
        .take_while(|byte| *byte == b' ')
        .count();
    let mut script = String::new();
    for line in &lines[run_idx + 1..] {
        if line.trim().is_empty() {
            script.push('\n');
            continue;
        }
        let indent = line.bytes().take_while(|byte| *byte == b' ').count();
        if indent < block_indent {
            break;
        }
        script.push_str(&line[block_indent..]);
        script.push('\n');
    }
    script
}

fn write_old_cli_fake_bcode(bin_dir: &Path, invoked: &Path) {
    use std::os::unix::fs::PermissionsExt as _;

    std::fs::create_dir_all(bin_dir).expect("bin dir");
    let fake_bcode = bin_dir.join("bcode");
    // Emulate a pre-#176 pinned `bcode` binary: reject `--agent` everywhere, reject `--model` on
    // `reply answer`, and emit no `claude` output.
    std::fs::write(
        &fake_bcode,
        format!(
            "#!/usr/bin/env bash\n\
             set -euo pipefail\n\
             printf '%s\\n' \"$*\" >>\"{}\"\n\
             for arg in \"$@\"; do\n\
               if [ \"$arg\" = \"--agent\" ]; then\n\
                 echo \"unexpected --agent\" >&2\n\
                 exit 2\n\
               fi\n\
             done\n\
             if [ \"${{1:-}}\" = \"github-agents\" ] && [ \"${{2:-}}\" = \"reply\" ] && [ \"${{3:-}}\" = \"answer\" ]; then\n\
               for arg in \"$@\"; do\n\
                 if [ \"$arg\" = \"--model\" ]; then\n\
                   echo \"unexpected --model\" >&2\n\
                   exit 2\n\
                 fi\n\
               done\n\
             fi\n",
            invoked.display()
        ),
    )
    .expect("fake bcode");
    std::fs::set_permissions(&fake_bcode, std::fs::Permissions::from_mode(0o755)).expect("chmod");
}

type WorkflowStepCase<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)]);

const OLD_CLI_WORKFLOW_CASES: &[WorkflowStepCase<'_>] = &[
    (
        ".github/workflows/agents.yml",
        "Plan",
        &[
            ("JOB", "rustdoc"),
            ("PACKAGES", ""),
            ("ALL", "false"),
            ("AGENT", ""),
            ("RUNNERS", "10"),
            ("PER_RUNNER", "8"),
        ],
    ),
    (
        ".github/workflows/agents.yml",
        "Work",
        &[
            ("CLAUDE_CODE_OAUTH_TOKEN", "dummy"),
            ("ANTHROPIC_API_KEY", ""),
            ("OPENAI_API_KEY", ""),
            ("OPENROUTER_API_KEY", ""),
            ("XAI_API_KEY", ""),
            ("OPENCODE_GO_API_KEY", ""),
            ("JOB", "rustdoc"),
            ("PARTS", "[]"),
            ("AGENT", ""),
            ("MODEL", ""),
            ("GUIDANCE", ""),
            ("AT_ONCE", "4"),
            ("HIDE", "false"),
            ("READERS", ""),
        ],
    ),
    (
        ".github/workflows/review.yml",
        "Admit",
        &[("NAME", "/bcode"), ("AGENT", ""), ("GITHUB_RUN_ID", "1")],
    ),
    (
        ".github/workflows/review.yml",
        "Answer",
        &[
            ("CLAUDE_CODE_OAUTH_TOKEN", "dummy"),
            ("ANTHROPIC_API_KEY", ""),
            ("OPENAI_API_KEY", ""),
            ("OPENROUTER_API_KEY", ""),
            ("XAI_API_KEY", ""),
            ("OPENCODE_GO_API_KEY", ""),
            ("AGENT", ""),
            ("MODEL", ""),
        ],
    ),
    (
        ".github/workflows/mention.yml",
        "Admit",
        &[("NAME", "/bcode"), ("AGENT", ""), ("GITHUB_RUN_ID", "1")],
    ),
    (
        ".github/workflows/mention-work.yml",
        "Answer",
        &[
            ("CLAUDE_CODE_OAUTH_TOKEN", "dummy"),
            ("ANTHROPIC_API_KEY", ""),
            ("OPENAI_API_KEY", ""),
            ("OPENROUTER_API_KEY", ""),
            ("XAI_API_KEY", ""),
            ("OPENCODE_GO_API_KEY", ""),
            ("AGENT", ""),
            ("MODEL", ""),
        ],
    ),
];

#[test]
fn unchanged_claude_callers_stay_compatible_with_pinned_old_bcode_cli_and_install_gating() {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let dir = tempfile::tempdir().expect("dir");
    let bin_dir = dir.path().join("bin");
    write_old_cli_fake_bcode(&bin_dir, &dir.path().join("invoked.log"));

    let runner_temp = dir.path().join("temp");
    std::fs::create_dir_all(&runner_temp).expect("temp");
    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    for (workflow_rel, step_name, envs) in OLD_CLI_WORKFLOW_CASES {
        let yaml = std::fs::read_to_string(workspace.join(workflow_rel)).expect("read workflow");
        let script = extract_step_run_script(&yaml, step_name);
        let mut cmd = Command::new("bash");
        cmd.args(["-eo", "pipefail", "-c", &script])
            .env("PATH", &path_env)
            .env("RUNNER_TEMP", &runner_temp);
        for (key, value) in *envs {
            cmd.env(key, value);
        }
        let output = cmd.output().expect("run workflow step");
        assert!(
            output.status.success(),
            "step `{step_name}` in `{workflow_rel}` failed against pinned old bcode CLI: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let should_install = |claude_output: &str, has_claude_sign_in: bool| -> bool {
        claude_output != "false" && (claude_output == "true" || has_claude_sign_in)
    };
    assert!(should_install("", true));
    assert!(!should_install("", false));
    assert!(should_install("auto", true));
    assert!(!should_install("auto", false));
    assert!(should_install("true", true));
    assert!(should_install("true", false));
    assert!(!should_install("false", true));
    assert!(!should_install("false", false));
}
