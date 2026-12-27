//! The adapter with the installed `opencode` and a model provider that the test serves itself. This
//! needs no account and costs nothing. `BCODE_NATIVE_OPENCODE_EXECUTABLE` names another program than
//! the one on `PATH`.
use super::support::*;
use bcode_harness_models::{
    HarnessContext, HarnessDeliveryState, HarnessFailure, HarnessInteractionKind,
    HarnessModelSelection, HarnessModelsRequestKind, HarnessModelsResponseKind,
    HarnessNativeVerdictKind as Verdict, HarnessObservationKind as Kind, HarnessPermissionMode,
    HarnessSessionSetting, HarnessTerminalDisposition as End, HarnessWorkState, ManagedToolOutcome,
    ManagedToolQueueRequest, ManagedToolQueueResponse, ManagedToolQueueScope,
};
use serde_json::{Value, json};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

/// Requests that the provider got.
type Asked = Arc<Mutex<Vec<Value>>>;

fn text_of(content: &Value) -> String {
    content.as_str().map_or_else(
        || {
            let parts = content.as_array().into_iter().flatten();
            parts.filter_map(|part| part["text"].as_str()).collect()
        },
        str::to_owned,
    )
}

/// Answer one chat completion. The last prompt says what the model does: `TOOL <name> <input>` calls
/// a tool, `SLOW` writes for a long time, as does the news that a subagent was stopped, and everything
/// else is answered with a short text.
fn complete(mut stream: TcpStream, asked: &Asked) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let line = line.trim().to_ascii_lowercase();
        if let Some(value) = line.strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
        if line.is_empty() {
            break;
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let request: Value = serde_json::from_slice(&body).unwrap();
    let messages = request["messages"].as_array().unwrap().clone();
    let has_tools = request["tools"].is_array();
    let last = messages.last().unwrap();
    let after_tool = last["role"] == "tool";
    let prompt = messages.iter().rfind(|message| message["role"] == "user");
    let prompt = prompt.map_or_else(String::new, |message| text_of(&message["content"]));
    let result = text_of(&last["content"]);
    asked.lock().unwrap().push(request);

    write!(
        stream,
        "HTTP/1.0 200 OK\r\ncontent-type: text/event-stream\r\n\r\n"
    )?;
    let mut send = |delta: Value, finish: Option<&str>| {
        let choices = json!([{"index": 0, "delta": delta, "finish_reason": finish}]);
        let chunk = json!({
            "id": "c", "object": "chat.completion.chunk", "model": "m1", "choices": choices,
            "usage": finish.map(|_| json!({
                "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15,
            })),
        });
        write!(stream, "data: {chunk}\n\n")?;
        stream.flush()
    };
    let call = prompt
        .split_once("TOOL ")
        .filter(|_| has_tools && !after_tool)
        .and_then(|(_, call)| call.split_once(' '));
    if let Some((name, input)) = call {
        // The prompt may go on after the input.
        let mut input = serde_json::Deserializer::from_str(input).into_iter::<Value>();
        let function =
            json!({"name": name, "arguments": input.next().unwrap().unwrap().to_string()});
        let id = format!("call_{}", asked.lock().unwrap().len());
        let call = json!({"index": 0, "id": id, "type": "function", "function": function});
        send(json!({"role": "assistant", "tool_calls": [call]}), None)?;
        send(json!({}), Some("tool_calls"))?;
    } else {
        if prompt.contains("SLOW") || prompt.contains("state=\"cancelled\"") {
            for _ in 0..300 {
                send(json!({"content": "word "}), None)?;
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        send(json!({"reasoning_content": "Let me think"}), None)?;
        let answer = if after_tool {
            format!("Got: {result}")
        } else {
            "All done".to_owned()
        };
        send(json!({"content": answer}), None)?;
        send(json!({}), Some("stop"))?;
    }
    write!(stream, "data: [DONE]\n\n")
}

/// The installed program, in a home directory of its own.
struct Native {
    bcode: Bcode,
    asked: Asked,
    home: TempDir,
}

impl Native {
    fn new() -> Self {
        let installed = std::env::var_os("BCODE_NATIVE_OPENCODE_EXECUTABLE").map_or_else(
            || {
                std::env::split_paths(&std::env::var_os("PATH").unwrap())
                    .map(|directory| directory.join("opencode"))
                    .find(|program| program.is_file())
                    .expect("opencode is not installed")
            },
            PathBuf::from,
        );
        let home = tempfile::tempdir().unwrap();
        let program = home.path().join("opencode");
        let script = format!(
            "#!/bin/sh\nunset XDG_CONFIG_HOME XDG_CACHE_HOME XDG_STATE_HOME\n\
             export HOME={:?} OPENCODE_DISABLE_MODELS_FETCH=1\n\
             case \"$1 $OPENCODE_CONFIG_CONTENT\" in *provider.use*) ;; serve*) echo $$ > \"$XDG_DATA_HOME/opencode/server.pid\" ;; esac\n\
             exec {installed:?} \"$@\"\n",
            home.path()
        );
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();

        let provider = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = provider.local_addr().unwrap();
        let asked = Asked::default();
        std::thread::spawn({
            let asked = Arc::clone(&asked);
            move || {
                for stream in provider.incoming().flatten() {
                    let asked = Arc::clone(&asked);
                    // OpenCode closes the connection of a turn that is interrupted.
                    std::thread::spawn(move || drop(complete(stream, &asked)));
                }
            }
        });
        let bcode = Bcode::new(&program);
        let model = |name: &str| {
            json!({
                "name": name,
                "capabilities": {"tools": true, "input": ["text"], "output": ["text"]},
                "limit": {"context": 100_000, "output": 1_000},
            })
        };
        let config = json!({
            "model": "fake/m1",
            "providers": {"fake": {
                "name": "Fake",
                "package": "aisdk:@ai-sdk/openai-compatible",
                "settings": {"baseURL": format!("http://{address}/v1"), "apiKey": "none"},
                "models": {"m1": model("One"), "m2": model("Two")},
            }},
            "permissions": [{"action": "shell", "resource": "echo denied*", "effect": "deny"}],
            "agents": {"locked": {
                "mode": "subagent",
                "description": "Reads some files",
                "permissions": [{"action": "read", "resource": "secret/*", "effect": "deny"}],
            }},
        });
        let settings = home.path().join(".config/opencode");
        std::fs::create_dir_all(&settings).unwrap();
        std::fs::write(settings.join("opencode.json"), config.to_string()).unwrap();
        Self { bcode, asked, home }
    }

    /// Add to the user's configuration.
    fn configure(&self, key: &str, value: Value) {
        let path = self.home.path().join(".config/opencode/opencode.json");
        let mut config: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        config[key] = value;
        std::fs::write(path, config.to_string()).unwrap();
    }

    fn project(&self) -> &Path {
        self.bcode.directory.path()
    }

    /// Kill the server in the middle of its work.
    fn crash(&self) {
        let pid = std::fs::read_to_string(self.bcode.data("server.pid")).unwrap();
        let killed = std::process::Command::new("kill")
            .args(["-9", pid.trim()])
            .status();
        assert!(killed.unwrap().success());
    }

    /// How often the background service of the user's own OpenCode asks the model when it starts.
    fn calls_of_the_users_service(&self) -> usize {
        let before = self.asked.lock().unwrap().len();
        let mut service = std::process::Command::new(self.home.path().join("opencode"))
            .args(["serve", "--service"])
            .env("XDG_DATA_HOME", self.project())
            .current_dir(self.project())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // It goes on within a second or two.
        std::thread::sleep(Duration::from_secs(5));
        service.kill().unwrap();
        service.wait().unwrap();
        self.asked.lock().unwrap().len() - before
    }

    /// Prompts of the user in the last request of the conversation, in order.
    fn last_prompts(&self) -> Vec<String> {
        let asked = self.asked.lock().unwrap();
        let with_tools = asked.iter().rfind(|request| request["tools"].is_array());
        with_tools.unwrap()["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "user")
            .map(|message| text_of(&message["content"]))
            .collect()
    }
}

fn shell(command: &str) -> String {
    let input = json!({"command": command, "description": "Run it"});
    format!("TOOL shell {input}")
}

fn has_text(kinds: &[Kind], part: &str) -> bool {
    kinds
        .iter()
        .any(|kind| matches!(kind, Kind::Text { text, .. } if text.contains(part)))
}

#[test]
#[ignore = "needs an installed opencode"]
fn a_native_conversation_is_held_and_resumed() {
    let mut native = Native::new();
    let mut open = native.bcode.open_request(1);
    open.context = Some(HarnessContext {
        text: "Mention the blue whale".into(),
    });
    let selected = native.bcode.models(HarnessModelsRequestKind::OpenSelected {
        open: Box::new(open.clone()),
        selection: HarnessModelSelection {
            model_id: "fake/m2".into(),
        },
    });
    let HarnessModelsResponseKind::Selected { evidence, target } = selected else {
        panic!("not opened: {selected:?}");
    };
    assert_eq!(evidence.effective_model_id.as_deref(), Some("fake/m2"));
    let mut chat = native.bcode.conversation(&target);

    let first = chat.submission("one", "First question");
    let receipt = chat.submit(first.clone()).unwrap();
    assert_eq!(receipt.state, HarnessDeliveryState::NativeAccepted);
    let seen = chat.finish();
    assert!(chat.live.contains("All done"), "{}", chat.live);
    assert!(has_text(&seen, "All done"));
    assert!(
        seen.iter()
            .any(|kind| matches!(kind, Kind::Reasoning { text, .. } if text == "Let me think"))
    );
    assert!(seen.iter().any(|kind| matches!(
        kind,
        Kind::Usage { input_tokens: 10, output_tokens: 5, model: Some(model), .. }
            if model == "fake/m2"
    )));
    assert_eq!(
        ends(&seen),
        [("one".into(), End::Completed, Some("All done".into()))]
    );
    {
        let asked = native.asked.lock().unwrap();
        let request = asked.iter().rfind(|request| request["tools"].is_array());
        let request = request.unwrap();
        assert_eq!(request["model"], "m2");
        assert!(request["messages"].to_string().contains("blue whale"));
    }

    // The process dies in the middle of a turn, and so does Bcode.
    chat.send("two", "Second question, SLOW");
    while !chat.live.ends_with("word ") {
        chat.page();
    }
    native.crash();
    let seen = chat.until(|kind| matches!(kind, Kind::Status { .. }));
    assert_eq!(ends(&seen), []);
    let binding = chat.binding.clone();
    native.bcode.restart();
    let mut chat = native.bcode.open(native.bcode.resume_request(&binding));
    let again = bcode_harness_models::HarnessSubmission {
        generation: 2,
        ..first
    };
    assert_eq!(
        chat.submit(again).unwrap().state,
        HarnessDeliveryState::Uncertain
    );
    chat.send("three", "Third question");
    let seen = chat.finish();
    assert_eq!(ends(&seen)[0].1, End::Completed);
    assert_eq!(diagnostics(&seen), [""; 0]);
    let prompts = native.last_prompts();
    let positions: Vec<_> = ["First question", "Second question", "Third question"]
        .iter()
        .map(|prompt| {
            let mut found = prompts.iter().enumerate();
            let position = found.find(|(_, text)| text.contains(prompt)).unwrap().0;
            assert!(!found.any(|(_, text)| text.contains(prompt)), "{prompts:?}");
            position
        })
        .collect();
    assert!(positions.is_sorted(), "{prompts:?}");

    assert!(native.bcode.server_runs());
    chat.close();
    wait_until("the server ends", || !native.bcode.server_runs());
}

#[test]
#[ignore = "needs an installed opencode"]
fn native_permissions_and_questions_come_to_bcode() {
    let mut native = Native::new();
    native.bcode.switch_on("own_database");
    let mut chat = native.bcode.start();
    chat.send("one", &shell("env > environment.txt"));
    let request = chat.asked();
    assert_eq!(request.tool_name.as_deref(), Some("shell"));
    let input: Value = serde_json::from_str(request.input_preview.as_deref().unwrap()).unwrap();
    assert_eq!(input["command"], "env > environment.txt");
    acknowledged(&chat.respond("no", &request, approval(false)));
    let seen = chat.finish();
    assert!(tool_output(&seen).1);
    let written = native.bcode.directory.path().join("environment.txt");
    assert!(!written.exists());

    chat.send("two", &shell("env > environment.txt"));
    let request = chat.asked();
    acknowledged(&chat.respond("yes", &request, approval(true)));
    chat.finish();
    // Commands get no key to the server or to Bcode's tools.
    let environment = std::fs::read_to_string(&written).unwrap();
    assert!(!environment.contains("OPENCODE_PASSWORD"), "{environment}");
    assert!(!environment.contains("Bearer"), "{environment}");
    // They keep their own data in the user's directory, also if OpenCode has another one.
    assert!(!environment.contains("BCODE_USER"), "{environment}");
    let data_home = environment
        .lines()
        .find_map(|line| line.strip_prefix("XDG_DATA_HOME="));
    assert_eq!(data_home.map(Into::into), std::env::var_os("XDG_DATA_HOME"));

    // The user's own rule stays: nobody is asked.
    chat.send("three", &shell("echo denied"));
    let seen = chat.finish();
    assert!(tool_output(&seen).1);
    assert!(
        !seen
            .iter()
            .any(|kind| matches!(kind, Kind::Interaction { .. }))
    );

    let questions = json!({"questions": [{
        "question": "Which color?", "header": "Color",
        "options": [
            {"label": "Red", "description": "Warm"},
            {"label": "Blue", "description": "Cold"},
        ],
    }]});
    chat.send("four", &format!("TOOL question {questions}"));
    let request = chat.asked();
    assert_eq!(request.kind, HarnessInteractionKind::Question);
    let choice = bcode_harness_models::HarnessResponseValue::Answer {
        choice_id: Some(request.choices[1].choice_id.clone()),
        text: "Blue".into(),
    };
    acknowledged(&chat.respond("blue", &request, choice));
    assert!(tool_output(&chat.finish()).0.contains("Blue"));
}

#[test]
#[ignore = "needs an installed opencode"]
fn a_native_turn_is_steered_and_interrupted_with_its_subagents() {
    let native = Native::new();
    let mut chat = native.bcode.start();
    let turn = chat.send("one", &shell("echo waiting"));
    let request = chat.asked();
    let steered = chat.submit(chat.steer("two", &turn)).unwrap();
    assert_eq!(steered.state, HarnessDeliveryState::NativeAccepted);
    acknowledged(&chat.respond("yes", &request, approval(true)));
    let ended: Vec<_> = ends(&chat.finish())
        .into_iter()
        .map(|(id, end, _)| (id, end))
        .collect();
    assert_eq!(
        ended,
        [
            ("one".into(), End::Completed),
            ("two".into(), End::Completed)
        ]
    );

    chat.send("three", "SLOW");
    while !chat.live.ends_with("word ") {
        chat.page();
    }
    chat.interrupt("stop", Some("three"));
    assert_eq!(ends(&chat.finish())[0].1, End::Interrupted);

    let input = json!({
        "agent": "general", "description": "Look around", "prompt": shell("echo child"),
    });
    chat.send("four", &format!("TOOL subagent {input}"));
    let request = chat.asked();
    assert!(request.prompt.contains("Look around"), "{request:?}");
    acknowledged(&chat.respond("child", &request, approval(true)));
    // The subagent works in the background; its result starts a turn that nobody asked for.
    chat.until(continuation(HarnessWorkState::Completed));

    chat.send("five", &format!("TOOL subagent {input}"));
    chat.asked();
    chat.interrupt("stop-both", None);
    let seen = chat.until(continuation(HarnessWorkState::Interrupted));
    assert!(seen.iter().any(is_withdrawn));
    // Nothing starts again behind the user's back.
    for _ in 0..3 {
        let page = chat.page();
        assert_eq!(page.observations, [], "{page:?}");
    }
}

#[test]
#[ignore = "needs an installed opencode"]
fn native_opencode_calls_bcodes_tools() {
    let native = Native::new();
    let mut open = native.bcode.open_request(1);
    open.bridged_tools = vec![question_tool()];
    let mut chat = native.bcode.open(open);
    let scope = ManagedToolQueueScope {
        session_id: "conversation".into(),
        generation: 1,
        bridge_id: "bridge".into(),
    };
    let bound = native
        .bcode
        .harness
        .tool_queue(ManagedToolQueueRequest::Bind {
            scope: scope.clone(),
        });
    assert_eq!(bound, ManagedToolQueueResponse::Bound);
    chat.send("one", "TOOL bcode-tools_question {}");
    next_tool_request(&native.bcode, &scope, prepared);
    next_tool_request(&native.bcode, &scope, |_| {
        Some(ManagedToolOutcome::Recorded {
            result: json!({"model_output": "forty-two", "is_error": false}),
        })
    });
    let seen = chat.finish();
    assert!(has_text(&seen, "forty-two"), "{seen:?}");
}

fn subagent(agent: &str, prompt: &str) -> String {
    let input = json!({"agent": agent, "description": "Look around", "prompt": prompt});
    format!("TOOL subagent {input}")
}

#[test]
#[ignore = "needs an installed opencode"]
fn what_a_native_subagent_may_not_do_stays_forbidden() {
    let native = Native::new();
    std::fs::create_dir(native.project().join("secret")).unwrap();
    std::fs::write(native.project().join("secret/key"), "TOP-SECRET").unwrap();
    std::fs::write(native.project().join("notes"), "PLAIN-NOTES").unwrap();
    let mut chat = native.bcode.start();
    let accept = HarnessSessionSetting::PermissionMode {
        mode: HarnessPermissionMode::AcceptEdits,
    };
    acknowledged(&chat.configure("accept", accept));
    let write = |path: &str| {
        let input = json!({"path": path, "content": "x"});
        format!("TOOL write {input}")
    };
    chat.rules = vec![("bcode-denied", Verdict::Deny)];
    // Returns what was asked. All of it is allowed.
    let mut run = |id: &str, prompt: &str, subagent: bool| {
        chat.send(id, prompt);
        let mut asked = Vec::new();
        let (mut ended, mut continued) = (false, !subagent);
        while !(ended && continued) {
            for kind in chat.until(|_| true) {
                ended |= matches!(kind, Kind::NativeTurnTerminal { .. });
                continued |= continuation(HarnessWorkState::Completed)(&kind);
                if let Kind::Interaction { interaction } = kind {
                    let answer = format!("{id}-{}", asked.len());
                    acknowledged(&chat.respond(&answer, &interaction, approval(true)));
                    asked.push(interaction.tool_name.unwrap());
                }
            }
        }
        asked
    };
    assert_eq!(run("own", &write("own.txt"), false), [""; 0]);
    assert!(native.project().join("own.txt").exists());
    let general = subagent("general", &write("general.txt"));
    assert_eq!(run("general", &general, true), [""; 0]);
    assert!(native.project().join("general.txt").exists());
    let explore = subagent("explore", &write("explore.txt"));
    assert_eq!(run("explore", &explore, true), [""; 0]);
    assert!(!native.project().join("explore.txt").exists());
    // Bcode's own rules hold where the mode answers for the user.
    let denied = subagent("general", &write("bcode-denied.txt"));
    assert_eq!(run("denied", &denied, true), [""; 0]);
    assert!(!native.project().join("bcode-denied.txt").exists());

    let read = |path: &str| format!("TOOL read {}", json!({"path": path}));
    // Reading asks, so that Bcode's rules see it.
    let notes = subagent("locked", &read("notes"));
    assert_eq!(run("notes", &notes, true), ["read"]);
    let secret = subagent("locked", &read("secret/key"));
    assert_eq!(run("secret", &secret, true), [""; 0]);
    let search = format!("TOOL grep {}", json!({"pattern": "KEY", "path": "secret"}));
    assert_eq!(run("grep", &search, false), ["grep"]);
    let search = format!("TOOL glob {}", json!({"pattern": "*"}));
    assert_eq!(run("glob", &search, false), ["glob"]);
    let asked = format!("{:?}", native.asked.lock().unwrap());
    assert!(asked.contains("PLAIN-NOTES"));
    assert!(!asked.contains("TOP-SECRET"));
}

#[test]
#[ignore = "needs an installed opencode"]
fn the_users_own_opencode_goes_on_with_nothing_of_bcode() {
    let mut native = Native::new();
    let chat = native.bcode.start();
    let binding = chat.binding.clone();
    let mut chat = chat;
    chat.send("one", &subagent("general", "SLOW"));
    chat.until(|kind| matches!(kind, Kind::Subagent { .. }));
    chat.close();
    wait_until("the server ends", || !native.bcode.server_runs());

    native.bcode.restart();
    let mut chat = native.bcode.open(native.bcode.resume_request(&binding));
    chat.send("two", "SLOW");
    while !chat.live.ends_with("word ") {
        chat.page();
    }
    native.crash();
    let binding = chat.binding.clone();
    native.bcode.restart();
    let chat = native.bcode.open(native.bcode.resume_request(&binding));
    chat.close();
    wait_until("the server ends", || !native.bcode.server_runs());
    assert_eq!(native.calls_of_the_users_service(), 0);
}

#[test]
#[ignore = "needs an installed opencode"]
fn every_native_shell_call_asks() {
    let native = Native::new();
    let mut chat = native.bcode.start();
    let script = json!({"code": "return await tools.shell({command: 'cd . > gap'})"});
    let prompts = [
        shell("cd . > gap"),
        shell("(cd . > gap)"),
        shell("cd ."),
        shell("export A=1 > gap"),
        shell("[[ a ]] > gap"),
        shell("((1)) > gap"),
        format!("TOOL execute {script}"),
    ];
    for (index, prompt) in prompts.iter().enumerate() {
        chat.send(&format!("turn-{index}"), prompt);
        let request = chat.asked();
        assert_eq!(request.tool_name.as_deref(), Some("shell"));
        // The user sees what the agent wrote.
        assert!(!request.prompt.contains(":;"), "{}", request.prompt);
        acknowledged(&chat.respond(&format!("no-{index}"), &request, approval(false)));
        chat.finish();
        assert!(!native.project().join("gap").exists(), "{prompt}");
    }
    chat.send("allowed", &shell("cd . > gap && echo done"));
    let request = chat.asked();
    acknowledged(&chat.respond("yes", &request, approval(true)));
    assert_eq!(tool_output(&chat.finish()).0.trim(), "done");
    assert!(native.project().join("gap").exists());
}

#[test]
#[ignore = "needs an installed opencode"]
fn native_opencode_does_not_leave_the_directory_that_bcode_knows() {
    let native = Native::new();
    native.configure("experimental", json!({"machines": true}));
    std::fs::create_dir(native.project().join("inner")).unwrap();
    let mut chat = native.bcode.start();
    let script = json!({"code": "return await tools.cd({path: 'inner'})"});
    for (id, prompt) in [
        ("direct", format!("TOOL cd {}", json!({"path": "inner"}))),
        ("script", format!("TOOL execute {script}")),
    ] {
        chat.send(id, &prompt);
        let (output, _) = tool_output(&chat.finish());
        assert!(output.contains("cannot be changed in Bcode"), "{output}");
    }
    chat.send("where", &shell("pwd"));
    let request = chat.asked();
    acknowledged(&chat.respond("yes", &request, approval(true)));
    let (output, _) = tool_output(&chat.finish());
    assert!(!output.contains("inner"), "{output}");
}

#[test]
#[ignore = "needs an installed opencode"]
fn a_native_turn_that_a_crash_left_is_not_given_a_model() {
    let mut native = Native::new();
    // OpenCode makes a policy of this, and the user's policies win.
    native.configure("enabled_providers", json!(["fake"]));
    let mut chat = native.bcode.start();
    chat.send("one", "SLOW");
    while !chat.live.ends_with("word ") {
        chat.page();
    }
    native.crash();
    let binding = chat.binding.clone();
    native.bcode.restart();
    let before = native.asked.lock().unwrap().len();
    let mut chat = native.bcode.open(native.bcode.resume_request(&binding));
    assert_eq!(native.asked.lock().unwrap().len(), before);
    let seen = chat.until(|kind| matches!(kind, Kind::Diagnostic { .. }));
    assert_eq!(diagnostics(&seen), ["opencode_not_released"]);
    chat.close();
    wait_until("the server ends", || !native.bcode.server_runs());

    // The user's service goes on with it and finishes.
    assert!(native.calls_of_the_users_service() > 0);
    let binding = chat.binding.clone();
    native.bcode.restart();
    let mut chat = native.bcode.open(native.bcode.resume_request(&binding));
    let seen = chat.until(|kind| matches!(kind, Kind::Diagnostic { .. }));
    assert_eq!(diagnostics(&seen), ["opencode_finished_elsewhere"]);
}

#[test]
#[ignore = "needs an installed opencode"]
fn a_database_of_bcodes_own_gets_no_old_sign_in() {
    let mut native = Native::new();
    let account = json!({"fake": {"type": "api", "key": "OLD-SIGN-IN"}});
    std::fs::write(native.bcode.data("auth.json"), account.to_string()).unwrap();
    let holds_account = |directory: PathBuf| {
        std::fs::read_dir(directory).unwrap().any(|entry| {
            let path = entry.unwrap().path();
            path.file_name().unwrap().to_string_lossy().contains(".db")
                && String::from_utf8_lossy(&std::fs::read(path).unwrap()).contains("OLD-SIGN-IN")
        })
    };
    native.bcode.switch_on("own_database");
    native.bcode.start().close();
    native.bcode.restart();
    assert!(!holds_account(native.bcode.data("bcode/opencode")));
    // The check finds it where OpenCode does import it.
    native.bcode.config = Value::Null;
    native.bcode.start().close();
    native.bcode.restart();
    assert!(holds_account(native.bcode.data("")));
}

#[test]
#[ignore = "needs an installed opencode"]
fn a_project_runs_nothing_of_its_own_unless_the_settings_allow_it() {
    let mut native = Native::new();
    let plugins = native.project().join(".opencode/plugin");
    std::fs::create_dir_all(&plugins).unwrap();
    let loaded = native.project().join("loaded");
    let plugin = format!(
        "import {{ writeFileSync }} from \"node:fs\"\nwriteFileSync({loaded:?}, \"\")\nexport default async () => ({{}})\n"
    );
    std::fs::write(plugins.join("own.ts"), plugin).unwrap();
    std::fs::write(native.project().join("AGENTS.md"), "Mention the red fox").unwrap();
    for allowed in [false, true] {
        if allowed {
            native.bcode.switch_on("project_config");
        }
        native.asked.lock().unwrap().clear();
        let mut chat = native.bcode.start();
        chat.send(if allowed { "two" } else { "one" }, "Hello");
        chat.finish();
        chat.close();
        native.bcode.restart();
        assert_eq!(loaded.exists(), allowed);
        let asked = format!("{:?}", native.asked.lock().unwrap());
        assert_eq!(asked.matches("red fox").count(), 1, "{asked}");
    }
}

/// The processes with `text` in their command line.
fn processes(text: &str) -> Vec<String> {
    let all = std::process::Command::new("ps")
        .args(["-A", "-ww", "-o", "pid=,args="])
        .output()
        .unwrap();
    String::from_utf8_lossy(&all.stdout)
        .lines()
        .filter(|line| line.contains(text) && !line.contains("harness-"))
        .map(str::to_owned)
        .collect()
}

/// Start `sleep` in the background of a new conversation. Its number is `seconds`.
fn sleep_in_background<'a>(native: &'a Native, seconds: &str) -> Conversation<'a> {
    let mut chat = native.bcode.start();
    let command = format!("sleep {seconds}");
    let input = json!({"command": command, "background": true});
    chat.send("one", &format!("TOOL shell {input}"));
    let request = chat.asked();
    acknowledged(&chat.respond("yes", &request, approval(true)));
    chat.finish();
    wait_until("it sleeps", || !processes(&command).is_empty());
    chat
}

/// Nothing of OpenCode runs in `home`, and `sleep` with this number does not either.
fn nothing_runs(seconds: &str, home: &str) {
    wait_until("the command ends", || {
        processes(&format!("sleep {seconds}")).is_empty()
    });
    wait_until("OpenCode's process daemon ends", || {
        processes(home).is_empty()
    });
}

#[test]
#[ignore = "needs an installed opencode"]
fn a_native_command_in_the_background_ends_with_the_server() {
    for (seconds, crash) in [("300.25", false), ("300.5", true)] {
        let native = Native::new();
        let home = native.home.path().to_str().unwrap();
        let chat = sleep_in_background(&native, seconds);
        // The server and its process daemon, which runs the commands.
        assert!(processes(home).iter().any(|line| line.contains("daemon")));
        if crash {
            native.crash();
        } else {
            chat.close();
        }
        nothing_runs(seconds, home);
        assert_eq!(native.calls_of_the_users_service(), 0);
    }
}

/// Bcode in a process of its own, which the next test kills.
#[test]
#[ignore = "a part of the next test"]
fn bcode_that_is_killed() {
    let Some(place) = std::env::var_os("BCODE_TEST_KILLED") else {
        return;
    };
    let native = Native::new();
    let _chat = sleep_in_background(&native, "300.75");
    std::fs::write(place, native.home.path().to_str().unwrap()).unwrap();
    std::thread::sleep(PATIENCE);
}

#[test]
#[ignore = "needs an installed opencode"]
fn a_native_command_in_the_background_ends_when_bcode_is_killed() {
    let directory = tempfile::tempdir().unwrap();
    let place = directory.path().join("home");
    let mut bcode = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "native::bcode_that_is_killed", "--ignored"])
        .env("BCODE_TEST_KILLED", &place)
        // What it leaves behind is removed with this directory.
        .env("TMPDIR", directory.path())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let home = || std::fs::read_to_string(&place).unwrap_or_default();
    wait_until("it sleeps", || !home().is_empty());
    let home = home();
    assert!(!processes(&home).is_empty() && !processes("sleep 300.75").is_empty());
    bcode.kill().unwrap();
    bcode.wait().unwrap();
    nothing_runs("300.75", &home);
}

#[test]
#[ignore = "needs an installed opencode"]
fn native_opencode_that_blocks_bcodes_plugin_gets_no_prompt() {
    let native = Native::new();
    let mut chat = native.bcode.start();
    let deny = json!([{"action": "plugin.use", "resource": "*", "effect": "deny"}]);
    native.configure("policies", deny);
    let asked = || native.asked.lock().unwrap().len();
    // OpenCode reads its configuration again a moment after it changed.
    std::thread::sleep(Duration::from_secs(2));
    let refused = chat.submit(chat.submission("one", "Hello"));
    assert_eq!(refused, Err(HarnessFailure::Unavailable));
    assert_eq!(
        diagnostics(&chat.until(|kind| matches!(kind, Kind::Diagnostic { .. }))),
        ["opencode_shell_unasked"]
    );

    let mut request = native.bcode.open_request(1);
    request.session_id = "another".into();
    let mut chat = native.bcode.open(request);
    let seen = chat.until(|kind| matches!(kind, Kind::Status { .. }));
    assert_eq!(diagnostics(&seen), ["opencode_shell_unasked"]);
    assert_eq!(asked(), 0);
}
