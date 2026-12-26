//! The host and the OpenAI-compatible plugin together: reasoning of a Chat Completions server.

use super::*;
use serde_json::{Value, json};
use std::io::BufRead as _;

const MODEL: &str = "deepseek-v4-pro";
const NO_PROGRESS_TIMEOUT: Duration = Duration::from_secs(2);

/// Answer one request per stream, waiting `pause` before every chunk, and return the bodies.
fn slow_service(
    answers: Vec<(Duration, Vec<Value>)>,
) -> (std::net::SocketAddr, std::thread::JoinHandle<Vec<Value>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("service binds");
    let address = listener.local_addr().expect("service address");
    let service = std::thread::spawn(move || {
        answers
            .into_iter()
            .map(|(pause, chunks)| {
                let (mut stream, _) = listener.accept().expect("request arrives");
                let mut reader = std::io::BufReader::new(&stream);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).expect("header reads");
                    let line = line.trim().to_ascii_lowercase();
                    if line.is_empty() {
                        break;
                    }
                    if let Some(value) = line.strip_prefix("content-length:") {
                        length = value.trim().parse().expect("content length");
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).expect("body reads");
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                     connection: close\r\n\r\n",
                )
                .expect("headers write");
                for chunk in chunks {
                    std::thread::sleep(pause);
                    write!(stream, "data: {chunk}\n\n").expect("chunk writes");
                }
                write!(stream, "data: [DONE]\n\n").expect("end writes");
                serde_json::from_slice(&body).expect("body is JSON")
            })
            .collect()
    });
    (address, service)
}

fn delta(delta: &Value) -> Value {
    json!({"choices": [{"index": 0, "delta": delta, "finish_reason": null}]})
}

fn end(reason: &str) -> Value {
    json!({
        "choices": [{"index": 0, "delta": {"content": ""}, "finish_reason": reason}],
        "usage": {
            "prompt_tokens": 10, "completion_tokens": 30, "total_tokens": 40,
            "completion_tokens_details": {"reasoning_tokens": 20},
        },
    })
}

fn chat_state(sessions: SessionManager) -> ServerState {
    let plugins = load_test_plugins(
        &bcode_plugin::PluginSelection {
            mode: bcode_plugin::PluginSelectionMode::Explicit,
            enabled: BTreeSet::from([
                "bcode.openai-compatible".to_string(),
                "bcode.filesystem".to_string(),
            ]),
            disabled: BTreeSet::new(),
        },
        &[
            shared_test_plugin(
                include_str!(
                    "../../../../plugins/openai-compatible-provider-plugin/bcode-plugin.toml"
                ),
                bcode_openai_compatible_provider_plugin::plugin_definition,
            ),
            shared_test_plugin(
                include_str!("../../../../plugins/filesystem-plugin/bcode-plugin.toml"),
                bcode_filesystem_plugin::plugin_definition,
            ),
        ],
    )
    .expect("load OpenAI-compatible and filesystem plugins");
    let mut state = test_server_state(sessions);
    state.plugins = plugins;
    state.startup_config.invariants.enabled = false;
    state.startup_config.skills.enabled = false;
    state.model_streaming.no_progress_warning_secs = 1;
    state.model_streaming.no_progress_timeout_secs = NO_PROGRESS_TIMEOUT.as_secs();
    state
}

/// A session whose working directory holds `a.txt`. The directories live as long as the result.
async fn chat_session() -> (Arc<ServerState>, SessionId, [tempfile::TempDir; 2]) {
    let directory = tempfile::tempdir().expect("working directory");
    std::fs::write(directory.path().join("a.txt"), "content a").expect("write a");
    let store = tempfile::tempdir().expect("session store");
    let sessions = SessionManager::persistent(store.path()).expect("persistent sessions");
    let session_id = sessions
        .create_session(None, directory.path().to_path_buf())
        .await
        .expect("create session")
        .id;
    (
        Arc::new(chat_state(sessions)),
        session_id,
        [directory, store],
    )
}

fn chat_selection(address: std::net::SocketAddr) -> SessionModelSelection {
    SessionModelSelection {
        provider_plugin_id: Some("bcode.openai-compatible".to_string()),
        model_id: Some(MODEL.to_string()),
        provider_context: bcode_model::ProviderRequestContext {
            settings: BTreeMap::from([
                ("base_url".to_string(), format!("http://{address}/v1")),
                ("dialect".to_string(), "chat_completions".to_string()),
                ("live_discovery".to_string(), "false".to_string()),
                (
                    "reasoning_replay".to_string(),
                    "reasoning_content".to_string(),
                ),
            ]),
            env: BTreeMap::from([("OPENAI_API_KEY".to_string(), "test-key".to_string())]),
            ..bcode_model::ProviderRequestContext::default()
        },
        ..SessionModelSelection::default()
    }
}

/// A response that ends with text.
fn answer(reasoning: &str, text: &str) -> Vec<Value> {
    vec![
        delta(&json!({"reasoning_content": reasoning})),
        delta(&json!({"content": text})),
        end("stop"),
    ]
}

/// A response that reads `a.txt`.
fn reads(reasoning: &str, call_id: &str) -> Vec<Value> {
    vec![
        delta(&json!({"reasoning_content": reasoning})),
        delta(&json!({"tool_calls": [{
            "index": 0, "id": call_id, "type": "function",
            "function": {"name": "filesystem_read", "arguments": "{\"path\":\"a.txt\"}"},
        }]})),
        end("tool_calls"),
    ]
}

/// The assistant messages of a request.
fn assistant(body: &Value) -> Vec<Value> {
    body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter(|message| message["role"] == "assistant")
        .cloned()
        .collect()
}

/// The reasoning on the assistant messages of a request.
fn replayed(body: &Value) -> Vec<Value> {
    assistant(body)
        .into_iter()
        .map(|message| message["reasoning_content"].clone())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn slow_reasoning_is_progress_and_returns_with_its_messages() {
    let pause = Duration::from_millis(500);
    let thoughts = ["a", "b", "c", "d", "e", "f"];
    assert!(pause * u32::try_from(thoughts.len()).expect("few") > NO_PROGRESS_TIMEOUT);
    let mut first = thoughts
        .iter()
        .map(|text| delta(&json!({"content": null, "reasoning_content": text})))
        .collect::<Vec<_>>();
    first.extend([
        delta(&json!({"content": "I read it.", "reasoning_content": null})),
        delta(&json!({"tool_calls": [{
            "index": 0, "id": "call-a", "type": "function",
            "function": {"name": "filesystem_read", "arguments": "{\"path\":\"a.txt\"}"},
        }]})),
        end("tool_calls"),
    ]);
    let (address, service) = slow_service(vec![
        (pause, first),
        (Duration::ZERO, answer("think last", "done")),
        (Duration::ZERO, answer("think anew", "done again")),
    ]);

    let (state, session_id, _directories) = chat_session().await;
    let selection = chat_selection(address);
    for _ in 0..2 {
        let completion =
            bedrock_thinking::run_turn_with(&state, session_id, selection.clone()).await;
        assert_eq!(
            completion.outcome,
            ModelTurnOutcome::Completed,
            "{completion:?}"
        );
    }

    let bodies = service.join().expect("service ends");
    let called = &assistant(&bodies[1])[0];
    assert_eq!(called["content"], "I read it.");
    assert_eq!(called["reasoning_content"], "abcdef");
    assert_eq!(called["tool_calls"][0]["id"], "call-a");
    assert_eq!(assistant(&bodies[1]).len(), 1);
    assert_eq!(
        assistant(&bodies[2]),
        [
            called.clone(),
            json!({
                "role": "assistant", "content": "done", "reasoning_content": "think last",
            }),
        ]
    );

    let history = state
        .sessions
        .session_history(session_id)
        .await
        .expect("history");
    drop(state);
    let transcript = serde_json::to_string(&history).expect("history serializes");
    assert!(transcript.contains("abcdef"));
    assert!(transcript.contains("\"reasoning_tokens\":20"));
}

#[tokio::test(flavor = "multi_thread")]
async fn reasoning_returns_after_the_effort_changed() {
    let (address, service) = slow_service(vec![
        (Duration::ZERO, reads("think first", "call-a")),
        (Duration::ZERO, answer("think last", "done")),
        (Duration::ZERO, reads("think anew", "call-b")),
        (Duration::ZERO, answer("think end", "done again")),
    ]);
    let (state, session_id, _directories) = chat_session().await;
    for effort in [ReasoningEffort::Low, ReasoningEffort::High] {
        let selection = SessionModelSelection {
            thinking_level: Some(effort),
            ..chat_selection(address)
        };
        let completion = bedrock_thinking::run_turn_with(&state, session_id, selection).await;
        assert_eq!(
            completion.outcome,
            ModelTurnOutcome::Completed,
            "{completion:?}"
        );
    }
    drop(state);

    let bodies = service.join().expect("service ends");
    assert_eq!(bodies[1]["reasoning_effort"], "low");
    assert_eq!(bodies[2]["reasoning_effort"], "high");
    assert_eq!(replayed(&bodies[2]), ["think first", "think last"]);
    assert_eq!(
        replayed(&bodies[3]),
        ["think first", "think last", "think anew"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_round_after_compaction_returns_its_reasoning() {
    let (address, service) = slow_service(vec![
        (Duration::ZERO, answer("think old", "done")),
        (Duration::ZERO, reads("think fresh", "call-a")),
        (Duration::ZERO, answer("think end", "done")),
    ]);
    let (state, session_id, _directories) = chat_session().await;
    let first = bedrock_thinking::run_turn_with(&state, session_id, chat_selection(address)).await;
    assert_eq!(first.outcome, ModelTurnOutcome::Completed, "{first:?}");
    let compacted_through = state
        .sessions
        .session_history(session_id)
        .await
        .expect("history")
        .last()
        .expect("events")
        .sequence;
    state
        .sessions
        .append_context_compacted(session_id, "summary".to_owned(), compacted_through)
        .await
        .expect("compact");
    state.invalidate_session_continuations(session_id).await;
    let second = bedrock_thinking::run_turn_with(&state, session_id, chat_selection(address)).await;
    assert_eq!(second.outcome, ModelTurnOutcome::Completed, "{second:?}");
    drop(state);

    let bodies = service.join().expect("service ends");
    assert!(!bodies[1].to_string().contains("think old"));
    let messages = assistant(&bodies[2]);
    let called = messages.last().expect("message with the call");
    assert_eq!(called["tool_calls"][0]["id"], "call-a");
    assert_eq!(called["reasoning_content"], "think fresh");
}
