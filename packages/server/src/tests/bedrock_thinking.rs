//! The host projection and the Bedrock plugin together: signed thinking over whole tool turns.

use super::*;
use serde_json::{Value, json};

const MODEL: &str = "us.anthropic.claude-sonnet-4-5-20250929-v1:0";

/// Answer one Anthropic Messages request per stream and return the received bodies.
pub(super) fn simulated_service(
    answers: Vec<Vec<Value>>,
) -> (std::net::SocketAddr, std::thread::JoinHandle<Vec<Value>>) {
    use std::io::{BufRead as _, Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("service binds");
    let address = listener.local_addr().expect("service address");
    let service = std::thread::spawn(move || {
        answers
            .into_iter()
            .map(|events| {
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
                let mut answer = String::new();
                for event in events {
                    answer.extend(["data: ", &event.to_string(), "\n\n"]);
                }
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{answer}",
                    answer.len(),
                )
                .expect("answer writes");
                serde_json::from_slice(&body).expect("body is JSON")
            })
            .collect()
    });
    (address, service)
}

/// The stream events of one response made of these content blocks.
fn response(blocks: &[Value], stop_reason: &str) -> Vec<Value> {
    let mut events = vec![json!({"type": "message_start", "message": {"usage": {
        "input_tokens": 10, "output_tokens": 1,
    }}})];
    for (index, block) in blocks.iter().enumerate() {
        let (start, deltas) = match block["type"].as_str().expect("block type") {
            "thinking" => (
                json!({"type": "thinking", "thinking": "", "signature": ""}),
                vec![
                    json!({"type": "thinking_delta", "thinking": block["thinking"]}),
                    json!({"type": "signature_delta", "signature": block["signature"]}),
                ],
            ),
            "text" => (
                json!({"type": "text", "text": ""}),
                vec![json!({"type": "text_delta", "text": block["text"]})],
            ),
            "tool_use" => (
                json!({"type": "tool_use", "id": block["id"], "name": block["name"], "input": {}}),
                vec![json!({
                    "type": "input_json_delta", "partial_json": block["input"].to_string(),
                })],
            ),
            _ => (block.clone(), Vec::new()),
        };
        events.push(json!({"type": "content_block_start", "index": index, "content_block": start}));
        events.extend(
            deltas.into_iter().map(
                |delta| json!({"type": "content_block_delta", "index": index, "delta": delta}),
            ),
        );
        events.push(json!({"type": "content_block_stop", "index": index}));
    }
    events.push(json!({
        "type": "message_delta", "delta": {"stop_reason": stop_reason},
        "usage": {"output_tokens": 5},
    }));
    events.push(json!({"type": "message_stop"}));
    events
}

pub(super) fn bedrock_state(sessions: SessionManager) -> ServerState {
    let plugins = load_test_plugins(
        &bcode_plugin::PluginSelection {
            mode: bcode_plugin::PluginSelectionMode::Explicit,
            enabled: BTreeSet::from(["bcode.bedrock".to_string(), "bcode.filesystem".to_string()]),
            disabled: BTreeSet::new(),
        },
        &[
            shared_test_plugin(
                include_str!("../../../../plugins/bedrock-provider-plugin/bcode-plugin.toml"),
                bcode_bedrock_provider_plugin::plugin_definition,
            ),
            shared_test_plugin(
                include_str!("../../../../plugins/filesystem-plugin/bcode-plugin.toml"),
                bcode_filesystem_plugin::plugin_definition,
            ),
        ],
    )
    .expect("load Bedrock and filesystem plugins");
    let mut state = test_server_state(sessions);
    state.plugins = plugins;
    state.startup_config.invariants.enabled = false;
    state.startup_config.skills.enabled = false;
    state
}

async fn run_user_turn(
    state: &Arc<ServerState>,
    session_id: SessionId,
    address: std::net::SocketAddr,
    effort: &str,
) -> ModelTurnCompletion {
    let provider_context = bcode_model::ProviderRequestContext {
        settings: BTreeMap::from([
            ("transport".to_string(), "mantle_anthropic".to_string()),
            ("mantle_base_url".to_string(), format!("http://{address}")),
            ("region".to_string(), "us-east-1".to_string()),
        ]),
        env: BTreeMap::from([(
            "AWS_BEARER_TOKEN_BEDROCK".to_string(),
            "test-token".to_string(),
        )]),
        ..bcode_model::ProviderRequestContext::default()
    };
    let selection = SessionModelSelection {
        provider_plugin_id: Some("bcode.bedrock".to_string()),
        model_id: Some(MODEL.to_string()),
        reasoning_effort: Some(effort.to_string()),
        provider_context,
        ..SessionModelSelection::default()
    };
    run_turn_with(state, session_id, selection).await
}

/// Run one user turn of the session with `selection`, through the session's own queue.
pub(super) async fn run_turn_with(
    state: &Arc<ServerState>,
    session_id: SessionId,
    selection: SessionModelSelection,
) -> ModelTurnCompletion {
    state
        .session_model_selections
        .lock()
        .await
        .insert(session_id, selection);
    let trigger = state
        .sessions
        .append_event(
            session_id,
            SessionEventKind::UserMessage {
                client_id: ClientId::new(),
                text: "read both".to_string(),
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
            },
        )
        .await
        .expect("append user message");
    let (completion, turn) = oneshot::channel();
    let ownership = state
        .sessions
        .acquire_session_ownership(
            session_id,
            bcode_session::SessionOwnershipKind::QueuedCommand,
        )
        .await
        .expect("queued ownership");
    // The session's own queue registers the current turn, as in a real session.
    enqueue_followup_command(
        state,
        session_id,
        FollowupCommand::ExecuteTurn {
            client_id: ClientId::new(),
            runtime_context: None,
            user_event: Box::new(trigger),
            queued_steering: None,
            cancel_state: None,
            completion: Some(completion),
            recovering: false,
            ownership,
        },
    )
    .await
    .expect("enqueue turn");
    tokio::time::timeout(Duration::from_secs(60), turn)
        .await
        .expect("turn finishes")
        .expect("turn completion")
}

#[tokio::test(flavor = "multi_thread")]
async fn signed_thinking_returns_over_two_tool_rounds_and_stays_out_of_the_transcript() {
    let read = |id: &str, path: &str| {
        json!({
            "type": "tool_use", "id": id, "name": "filesystem_read", "input": {"path": path},
        })
    };
    let first = [
        json!({"type": "thinking", "thinking": "think first", "signature": "sig-first"}),
        json!({"type": "redacted_thinking", "data": "private-data"}),
        json!({"type": "text", "text": "I read both."}),
        read("call-a", "a.txt"),
        json!({"type": "thinking", "thinking": "think between", "signature": "sig-between"}),
        json!({"type": "text", "text": " And this."}),
        read("call-b", "b.txt"),
    ];
    let second = [
        json!({"type": "thinking", "thinking": "think second", "signature": "sig-second"}),
        read("call-c", "a.txt"),
    ];
    let (address, service) = simulated_service(vec![
        response(&first, "tool_use"),
        response(&second, "tool_use"),
        response(&[json!({"type": "text", "text": "done"})], "end_turn"),
    ]);

    let directory = tempfile::tempdir().expect("working directory");
    std::fs::write(directory.path().join("a.txt"), "content a").expect("write a");
    std::fs::write(directory.path().join("b.txt"), "content b").expect("write b");
    let store = tempfile::tempdir().expect("session store");
    let sessions = SessionManager::persistent(store.path()).expect("persistent sessions");
    let session_id = sessions
        .create_session(None, directory.path().to_path_buf())
        .await
        .expect("create session")
        .id;
    let state = Arc::new(bedrock_state(sessions));

    let completion = run_user_turn(&state, session_id, address, "high").await;
    assert_eq!(completion.outcome, ModelTurnOutcome::Completed);

    let bodies = service.join().expect("service ends");
    let assistant = |body: &Value| {
        body["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .filter(|message| message["role"] == "assistant")
            .map(|message| {
                let mut content = message["content"].clone();
                for block in content.as_array_mut().expect("content") {
                    // The host chooses the cache points; they are not part of the replay.
                    block
                        .as_object_mut()
                        .expect("block")
                        .remove("cache_control");
                }
                content
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(assistant(&bodies[0]), Vec::<Value>::new());
    assert_eq!(assistant(&bodies[1]), [json!(first)]);
    assert_eq!(assistant(&bodies[2]), [json!(first), json!(second)]);
    for body in &bodies {
        assert_eq!(body["thinking"]["type"], "enabled");
    }
    assert!(bodies[1].to_string().contains("content b"));

    let history = state
        .sessions
        .session_history(session_id)
        .await
        .expect("history");
    let transcript = serde_json::to_string(&history).expect("history serializes");
    assert!(transcript.contains("think first"));
    for private in ["sig-first", "sig-between", "sig-second", "private-data"] {
        assert!(
            !transcript.contains(private),
            "{private} is in the transcript"
        );
    }

    let holds_thinking = || async {
        let store = state.provider_state.lock().await;
        serde_json::to_string(&store.records)
            .expect("records serialize")
            .contains("sig-second")
    };
    assert!(holds_thinking().await);
    session_operations::delete(&state, session_id)
        .await
        .expect("delete session");
    assert!(!holds_thinking().await);
    drop(state);
}

#[tokio::test(flavor = "multi_thread")]
async fn signed_thinking_returns_after_the_effort_changed() {
    let called = [
        json!({"type": "thinking", "thinking": "think first", "signature": "sig-first"}),
        json!({
            "type": "tool_use", "id": "call-a", "name": "filesystem_read",
            "input": {"path": "a.txt"},
        }),
    ];
    let done = || response(&[json!({"type": "text", "text": "done"})], "end_turn");
    let (address, service) = simulated_service(vec![response(&called, "tool_use"), done(), done()]);

    let directory = tempfile::tempdir().expect("working directory");
    std::fs::write(directory.path().join("a.txt"), "content a").expect("write a");
    let store = tempfile::tempdir().expect("session store");
    let sessions = SessionManager::persistent(store.path()).expect("persistent sessions");
    let session_id = sessions
        .create_session(None, directory.path().to_path_buf())
        .await
        .expect("create session")
        .id;
    let state = Arc::new(bedrock_state(sessions));
    for effort in ["high", "low"] {
        let completion = run_user_turn(&state, session_id, address, effort).await;
        assert_eq!(completion.outcome, ModelTurnOutcome::Completed);
    }
    drop(state);

    let bodies = service.join().expect("service ends");
    assert_ne!(bodies[1]["thinking"], bodies[2]["thinking"]);
    assert!(bodies[2].to_string().contains("sig-first"));
}
