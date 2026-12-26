//! Whole turns with tools: feed a stream, let the test play the host, and look at the next request.

use super::*;
use crate::{
    AnthropicMessagesAccumulator, StreamAccumulator, build_anthropic_messages_request_value,
    build_converse_request, declare_thinking_replay,
};
use aws_sdk_bedrockruntime::types as aws;
use aws_smithy_types::Blob;
use bcode_model::{ConversationReuseMode, ToolResult};
use bcode_model_provider_runtime::TurnState;
use serde_json::{Value, json};

const MODEL: &str = "us.anthropic.claude-sonnet-4-5-v1:0";
const REDACTED: &[u8] = b"\x00private\xff";

fn request(control: ReasoningControl) -> ModelTurnRequest {
    let mut request: ModelTurnRequest = serde_json::from_value(json!({
        "session_id": "00000000-0000-0000-0000-000000000000",
        "turn_id": "turn",
        "model_id": MODEL,
        "messages": [],
        "tools": [],
    }))
    .expect("minimal request decodes");
    request.parameters.max_output_tokens = Some(64_000);
    request.parameters.reasoning_control = Some(control);
    request.parameters.reasoning_budget_tokens = Some(2_048);
    request.conversation_reuse.mode = ConversationReuseMode::Auto;
    request.messages.push(user("start"));
    request
}

fn message(role: MessageRole, content: Vec<ContentBlock>) -> ModelMessage {
    ModelMessage { role, content }
}

fn text(text: &str) -> ContentBlock {
    ContentBlock::Text { text: text.into() }
}

fn user(content: &str) -> ModelMessage {
    message(MessageRole::User, vec![text(content)])
}

/// Take over the events of one round as the host does: text in its own assistant messages, then
/// the calls together, then their results. Returns whether the provider state changed.
fn host_round(request: &mut ModelTurnRequest, texts: &[&str], turn: &TurnState) -> bool {
    let mut calls = Vec::new();
    let mut stored = false;
    for event in turn.drain() {
        match event {
            ProviderTurnEvent::ToolCallFinished { call } => calls.push(call),
            ProviderTurnEvent::ProviderMetadata { metadata } => {
                assert_eq!(metadata.key, "provider_state");
                request.conversation_reuse.provider_state =
                    Some(serde_json::from_str(&metadata.value).expect("state is JSON"));
                stored = true;
            }
            event => {
                let event = format!("{event:?}{}", json!(event));
                assert!(!event.contains("sig-"), "signature leaked: {event}");
                assert!(!event.contains("private"), "redacted data leaked: {event}");
            }
        }
    }
    for part in texts {
        request
            .messages
            .push(message(MessageRole::Assistant, vec![text(part)]));
    }
    let results = calls
        .iter()
        .map(|call| ContentBlock::ToolResult {
            result: ToolResult {
                call_id: call.id.clone(),
                output: format!("result of {}", call.id),
                is_error: false,
                content: Vec::new(),
            },
        })
        .collect();
    let calls = calls
        .into_iter()
        .map(|call| ContentBlock::ToolCall { call })
        .collect();
    request
        .messages
        .push(message(MessageRole::Assistant, calls));
    request.messages.push(message(MessageRole::Tool, results));
    stored
}

fn messages_body(request: &ModelTurnRequest) -> Value {
    messages_body_for(request, MODEL)
}

fn messages_body_for(request: &ModelTurnRequest, model_id: &str) -> Value {
    Value::Object(
        build_anthropic_messages_request_value(request, model_id, Some("us-east-1"))
            .expect("request builds"),
    )
}

/// Stream the given blocks over the Messages surface, cutting thinking and signatures in two.
fn stream_messages(request: &ModelTurnRequest, blocks: &[Value], stop_reason: &str) -> TurnState {
    let turn = TurnState::default();
    let mut stream = AnthropicMessagesAccumulator::new(BTreeMap::new(), None);
    stream.thinking = ThinkingRecorder::new(request, ThinkingSurface::Messages, MODEL);
    let mut send = |event: Value| {
        stream.process(&event, &turn).expect("event is valid");
    };
    for (index, block) in blocks.iter().enumerate() {
        let (start, deltas) = match block["type"].as_str().expect("block type") {
            "thinking" => {
                let thinking = block["thinking"].as_str().expect("thinking");
                let signature = block["signature"].as_str().expect("signature");
                let (first, second) = signature.split_at(signature.len() / 2);
                (
                    json!({"type": "thinking", "thinking": "", "signature": ""}),
                    vec![
                        json!({"type": "thinking_delta", "thinking": thinking}),
                        json!({"type": "signature_delta", "signature": first}),
                        json!({"type": "signature_delta", "signature": second}),
                    ],
                )
            }
            "text" => (
                json!({"type": "text", "text": ""}),
                vec![json!({"type": "text_delta", "text": block["text"]})],
            ),
            "tool_use" => (
                json!({"type": "tool_use", "id": block["id"], "name": block["name"], "input": {}}),
                vec![
                    json!({"type": "input_json_delta", "partial_json": block["input"].to_string()}),
                ],
            ),
            _ => (block.clone(), Vec::new()),
        };
        send(json!({"type": "content_block_start", "index": index, "content_block": start}));
        for delta in deltas {
            send(json!({"type": "content_block_delta", "index": index, "delta": delta}));
        }
        send(json!({"type": "content_block_stop", "index": index}));
    }
    send(json!({"type": "message_delta", "delta": {"stop_reason": stop_reason}}));
    send(json!({"type": "message_stop"}));
    drop(stream);
    turn
}

fn thinking(name: &str) -> Value {
    json!({"type": "thinking", "thinking": format!("think {name}"), "signature": format!("sig-{name}")})
}

fn tool_use(id: &str) -> Value {
    json!({"type": "tool_use", "id": id, "name": "read", "input": {"path": id}})
}

fn results(ids: &[&str]) -> Value {
    let results = ids
        .iter()
        .map(|id| {
            json!({
                "type": "tool_result", "tool_use_id": id, "is_error": false,
                "content": [{"type": "text", "text": format!("result of {id}")}],
            })
        })
        .collect::<Vec<_>>();
    json!({"role": "user", "content": results})
}

fn start_message() -> Value {
    json!({"role": "user", "content": [{"type": "text", "text": "start"}]})
}

/// One finished round with a single call, on the Messages surface.
fn one_round(control: ReasoningControl) -> ModelTurnRequest {
    let mut request = request(control);
    let turn = stream_messages(&request, &[thinking("a"), tool_use("call-a")], "tool_use");
    assert!(host_round(&mut request, &[], &turn));
    request
}

#[test]
fn messages_requests_return_every_block_unchanged_and_in_order() {
    for control in [ReasoningControl::Budget, ReasoningControl::Adaptive] {
        let mut request = request(control);
        let first = [
            thinking("a"),
            json!({"type": "redacted_thinking", "data": "private-data"}),
            json!({"type": "text", "text": "I read both."}),
            tool_use("call-a"),
            thinking("b"),
            json!({"type": "text", "text": " Then this."}),
            tool_use("call-b"),
        ];
        let turn = stream_messages(&request, &first, "tool_use");
        assert!(host_round(
            &mut request,
            &["I read both.", " Then this."],
            &turn
        ));
        let mut expected = vec![
            start_message(),
            json!({"role": "assistant", "content": first}),
            results(&["call-a", "call-b"]),
        ];
        let body = messages_body(&request);
        assert_eq!(body["messages"], json!(expected));
        assert!(body.get("thinking").is_some());

        // Omitted thinking has a signature but no text.
        let second = [
            json!({"type": "thinking", "thinking": "", "signature": "sig-omitted"}),
            tool_use("call-c"),
        ];
        let turn = stream_messages(&request, &second, "tool_use");
        assert!(host_round(&mut request, &[], &turn));
        expected.push(json!({"role": "assistant", "content": second}));
        expected.push(results(&["call-c"]));
        assert_eq!(messages_body(&request)["messages"], json!(expected));

        // The next user turn keeps the prefix, so the prompt cache still matches.
        request
            .messages
            .push(message(MessageRole::Assistant, vec![text("done")]));
        request.messages.push(user("next"));
        expected.push(json!({"role": "assistant", "content": [{"type": "text", "text": "done"}]}));
        expected.push(json!({"role": "user", "content": [{"type": "text", "text": "next"}]}));
        let body = messages_body(&request);
        assert_eq!(body["messages"], json!(expected));
        assert!(body.get("thinking").is_some());
    }
}

/// Stream the given blocks over the Converse surface.
fn stream_converse(request: &ModelTurnRequest, blocks: &[aws::ContentBlock]) -> TurnState {
    let turn = TurnState::default();
    let mut stream = StreamAccumulator::new(BTreeMap::new());
    stream.thinking = ThinkingRecorder::new(request, ThinkingSurface::Converse, MODEL);
    let mut events = Vec::new();
    for (index, block) in blocks.iter().enumerate() {
        let index = i32::try_from(index).expect("small index");
        let deltas = match block {
            aws::ContentBlock::Text(text) => vec![aws::ContentBlockDelta::Text(text.clone())],
            aws::ContentBlock::ReasoningContent(aws::ReasoningContentBlock::ReasoningText(
                block,
            )) => {
                let signature = block.signature().expect("signed");
                let (first, second) = signature.split_at(signature.len() / 2);
                vec![
                    aws::ContentBlockDelta::ReasoningContent(
                        aws::ReasoningContentBlockDelta::Text(block.text().to_owned()),
                    ),
                    aws::ContentBlockDelta::ReasoningContent(
                        aws::ReasoningContentBlockDelta::Signature(first.to_owned()),
                    ),
                    aws::ContentBlockDelta::ReasoningContent(
                        aws::ReasoningContentBlockDelta::Signature(second.to_owned()),
                    ),
                ]
            }
            aws::ContentBlock::ReasoningContent(aws::ReasoningContentBlock::RedactedContent(
                bytes,
            )) => {
                // Neither part is a multiple of three bytes, so encoding them apart would differ.
                let bytes = bytes.as_ref();
                [&bytes[..1], &bytes[1..]]
                    .map(|part| {
                        aws::ContentBlockDelta::ReasoningContent(
                            aws::ReasoningContentBlockDelta::RedactedContent(Blob::new(part)),
                        )
                    })
                    .into()
            }
            aws::ContentBlock::ToolUse(call) => {
                events.push(aws::ConverseStreamOutput::ContentBlockStart(
                    aws::ContentBlockStartEvent::builder()
                        .content_block_index(index)
                        .start(aws::ContentBlockStart::ToolUse(
                            aws::ToolUseBlockStart::builder()
                                .tool_use_id(call.tool_use_id())
                                .name(call.name())
                                .build()
                                .expect("tool start"),
                        ))
                        .build()
                        .expect("block start"),
                ));
                Vec::new()
            }
            _ => panic!("unexpected block"),
        };
        events.extend(deltas.into_iter().map(|delta| {
            aws::ConverseStreamOutput::ContentBlockDelta(
                aws::ContentBlockDeltaEvent::builder()
                    .content_block_index(index)
                    .delta(delta)
                    .build()
                    .expect("block delta"),
            )
        }));
    }
    events.push(aws::ConverseStreamOutput::MessageStop(
        aws::MessageStopEvent::builder()
            .stop_reason(aws::StopReason::ToolUse)
            .build()
            .expect("message stop"),
    ));
    for event in events {
        stream.process_event(event, &turn).expect("event is valid");
    }
    turn
}

fn converse_thinking(name: &str) -> aws::ContentBlock {
    aws::ContentBlock::ReasoningContent(aws::ReasoningContentBlock::ReasoningText(
        aws::ReasoningTextBlock::builder()
            .text(format!("think {name}"))
            .signature(format!("sig-{name}"))
            .build()
            .expect("thinking"),
    ))
}

fn converse_redacted() -> aws::ContentBlock {
    aws::ContentBlock::ReasoningContent(aws::ReasoningContentBlock::RedactedContent(Blob::new(
        REDACTED,
    )))
}

fn converse_tool(id: &str) -> aws::ContentBlock {
    aws::ContentBlock::ToolUse(
        aws::ToolUseBlock::builder()
            .tool_use_id(id)
            .name("read")
            .input(crate::json_value_to_document(&json!({})))
            .build()
            .expect("tool use"),
    )
}

fn converse_message(role: aws::ConversationRole, content: Vec<aws::ContentBlock>) -> aws::Message {
    aws::Message::builder()
        .role(role)
        .set_content(Some(content))
        .build()
        .expect("message")
}

fn converse_results(ids: &[&str]) -> aws::Message {
    let content = ids
        .iter()
        .map(|id| {
            aws::ContentBlock::ToolResult(
                aws::ToolResultBlock::builder()
                    .tool_use_id(*id)
                    .content(aws::ToolResultContentBlock::Text(format!("result of {id}")))
                    .build()
                    .expect("result"),
            )
        })
        .collect();
    converse_message(aws::ConversationRole::User, content)
}

fn converse_messages(request: &ModelTurnRequest) -> Vec<aws::Message> {
    build_converse_request(request, MODEL.to_owned(), Some("us-east-1"))
        .expect("request builds")
        .messages
}

#[test]
fn converse_requests_return_every_block_unchanged_and_in_order() {
    let mut request = request(ReasoningControl::Budget);
    let first = vec![
        converse_thinking("a"),
        converse_redacted(),
        aws::ContentBlock::Text("I read both.".to_owned()),
        converse_tool("call-a"),
        converse_thinking("b"),
        aws::ContentBlock::Text(" Then this.".to_owned()),
        converse_tool("call-b"),
    ];
    let turn = stream_converse(&request, &first);
    assert!(host_round(
        &mut request,
        &["I read both.", " Then this."],
        &turn
    ));
    let mut expected = vec![
        converse_message(
            aws::ConversationRole::User,
            vec![aws::ContentBlock::Text("start".to_owned())],
        ),
        converse_message(aws::ConversationRole::Assistant, first),
        converse_results(&["call-a", "call-b"]),
    ];
    assert_eq!(converse_messages(&request), expected);

    let second = vec![converse_redacted(), converse_tool("call-c")];
    let turn = stream_converse(&request, &second);
    assert!(host_round(&mut request, &[], &turn));
    expected.push(converse_message(aws::ConversationRole::Assistant, second));
    expected.push(converse_results(&["call-c"]));
    assert_eq!(converse_messages(&request), expected);
}

#[test]
fn a_round_without_new_thinking_keeps_the_earlier_thinking() {
    let mut request = one_round(ReasoningControl::Budget);
    let turn = stream_messages(&request, &[tool_use("call-b")], "tool_use");
    assert!(!host_round(&mut request, &[], &turn));
    let body = messages_body(&request);
    assert_eq!(
        body["messages"],
        json!([
            start_message(),
            {"role": "assistant", "content": [thinking("a"), tool_use("call-a")]},
            results(&["call-a"]),
            {"role": "assistant", "content": [tool_use("call-b")]},
            results(&["call-b"]),
        ])
    );
    assert!(body.get("thinking").is_some());
}

#[test]
fn another_model_or_surface_gets_no_signed_thinking_and_a_valid_request() {
    let request = one_round(ReasoningControl::Budget);
    let body = messages_body_for(&request, "us.anthropic.claude-opus-4-5-v1:0");
    assert!(!body.to_string().contains("sig-"));
    // A budget is refused after a tool call that lost its thinking.
    assert!(body.get("thinking").is_none());

    let converse = build_converse_request(&request, MODEL.to_owned(), None).expect("builds");
    assert_eq!(converse.messages[1].content().len(), 1);
    assert!(converse.additional_model_request_fields.is_none());

    // Adaptive thinking may go on without the earlier blocks.
    let request = one_round(ReasoningControl::Adaptive);
    let body = messages_body_for(&request, "us.anthropic.claude-opus-5");
    assert!(!body.to_string().contains("sig-"));
    assert_eq!(body["thinking"]["type"], "adaptive");
}

#[test]
fn a_request_without_thinking_carries_none_back() {
    let mut request = one_round(ReasoningControl::Budget);
    disable_thinking(&mut request.parameters);
    let body = messages_body(&request);
    assert!(!body.to_string().contains("sig-"));
    assert_eq!(body["messages"][1]["content"], json!([tool_use("call-a")]));
}

#[test]
fn compacted_history_drops_its_thinking() {
    let mut request = one_round(ReasoningControl::Budget);
    request.messages = vec![user("summary")];
    let body = messages_body(&request);
    assert!(!body.to_string().contains("sig-"));
    assert!(body.get("thinking").is_some());

    let turn = stream_messages(&request, &[thinking("b"), tool_use("call-b")], "tool_use");
    assert!(host_round(&mut request, &[], &turn));
    let state = json!(request.conversation_reuse.provider_state).to_string();
    assert!(state.contains("sig-b") && !state.contains("sig-a"));
}

#[test]
fn a_transcript_that_no_longer_matches_drops_the_whole_round() {
    let mut parallel = request(ReasoningControl::Budget);
    let blocks = [
        thinking("a"),
        json!({"type": "text", "text": "Both."}),
        tool_use("call-a"),
        tool_use("call-b"),
    ];
    let turn = stream_messages(&parallel, &blocks, "tool_use");
    assert!(host_round(&mut parallel, &["Both."], &turn));

    let mut changed_text = parallel.clone();
    changed_text.messages[1].content = vec![text("Both!")];
    let mut lost_call = parallel.clone();
    lost_call.messages[2].content.pop();
    lost_call.messages[3].content.pop();
    for request in [changed_text, lost_call] {
        let body = messages_body(&request);
        assert!(!body.to_string().contains("sig-"));
        assert!(body.get("thinking").is_none());
    }
}

#[test]
fn a_cut_or_unsigned_response_stores_nothing() {
    let request = request(ReasoningControl::Budget);
    let unsigned = json!({"type": "thinking", "thinking": "plain", "signature": ""});
    for (blocks, stop_reason) in [
        (vec![thinking("a"), tool_use("call-a")], "max_tokens"),
        (vec![unsigned, tool_use("call-a")], "tool_use"),
        (
            vec![thinking("a"), json!({"type": "text", "text": "done"})],
            "end_turn",
        ),
    ] {
        let turn = stream_messages(&request, &blocks, stop_reason);
        assert!(
            !turn
                .drain()
                .iter()
                .any(|event| matches!(event, ProviderTurnEvent::ProviderMetadata { .. }))
        );
    }
}

#[test]
fn sessions_without_usable_state_stay_valid() {
    let mut open_loop = one_round(ReasoningControl::Budget);
    for state in [
        None,
        Some(json!({})),
        Some(json!({"version": 2, "surface": "messages", "model_id": MODEL, "rounds": []})),
    ] {
        open_loop.conversation_reuse.provider_state = state;
        let body = messages_body(&open_loop);
        assert_eq!(body["messages"][1]["content"], json!([tool_use("call-a")]));
        assert!(body.get("thinking").is_none());
        // The user's text after the results belongs to the same user turn.
        let mut steered = open_loop.clone();
        steered.messages.push(user("steer"));
        assert!(messages_body(&steered).get("thinking").is_none());
        // A finished turn does not hold back the next one.
        let mut next = open_loop.clone();
        next.messages
            .push(message(MessageRole::Assistant, vec![text("done")]));
        next.messages.push(user("next"));
        assert!(messages_body(&next).get("thinking").is_some());
    }
}

#[test]
fn whitespace_text_is_left_out_and_the_cache_point_stays_at_the_end() {
    let mut request = request(ReasoningControl::Budget);
    let blocks = [
        thinking("a"),
        json!({"type": "text", "text": "\n\n"}),
        tool_use("call-a"),
    ];
    let turn = stream_messages(&request, &blocks, "tool_use");
    assert!(host_round(&mut request, &["\n\n"], &turn));
    request.messages[1].content.push(ContentBlock::CachePoint {
        hint: bcode_model::PromptCachePoint::default(),
    });
    let mut call = tool_use("call-a");
    call["cache_control"] = json!({"type": "ephemeral"});
    assert_eq!(
        messages_body(&request)["messages"][1],
        json!({"role": "assistant", "content": [thinking("a"), call]})
    );
}

#[test]
fn retention_is_bounded_and_keeps_the_start_of_the_open_loop() {
    let mut request = one_round(ReasoningControl::Budget);
    for index in 0..MAX_RETAINED_ROUNDS {
        let blocks = [thinking("n"), tool_use(&format!("call-{index}"))];
        let turn = stream_messages(&request, &blocks, "tool_use");
        assert!(host_round(&mut request, &[], &turn));
    }
    let rounds = load_rounds(&request, ThinkingSurface::Messages, MODEL);
    assert!(rounds.len() <= MAX_RETAINED_ROUNDS / 2 + 1);
    assert_eq!(rounds[0].call_ids().next(), Some("call-a"));
    let body = messages_body(&request);
    assert!(body.get("thinking").is_some());
    assert_eq!(body["messages"][1]["content"][0], thinking("a"));
}

#[test]
fn nothing_is_stored_when_the_host_keeps_no_state_or_the_model_is_not_claude() {
    let mut off = request(ReasoningControl::Budget);
    off.conversation_reuse.mode = ConversationReuseMode::Off;
    let turn = stream_messages(&off, &[thinking("a"), tool_use("call-a")], "tool_use");
    assert!(!host_round(&mut off, &[], &turn));
    assert!(!may_be_claude("openai.gpt-oss-120b-1:0"));
    assert!(!may_be_claude("us.deepseek.r1-v1:0"));
    assert!(may_be_claude(
        "arn:aws:bedrock:us-east-1:1:application-inference-profile/x"
    ));
}

#[test]
fn claude_models_declare_provider_state_so_the_host_keeps_it() {
    let mut models = crate::model_infos_from_ids(&["openai.gpt-oss-120b-1:0".to_owned()], None);
    declare_thinking_replay(&mut models, Some(MODEL));
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].cache.capabilities, []);
    assert_eq!(models[1].model_id, MODEL);
    assert_eq!(
        models[1].cache.capabilities,
        [bcode_model::ModelCacheCapability::ProviderState]
    );
}

/// A local service that answers each request with the next status and body, and keeps what it got.
fn simulated_service(
    answers: Vec<(u16, &'static str, String)>,
) -> (std::net::SocketAddr, std::thread::JoinHandle<Vec<Value>>) {
    use std::io::{BufRead as _, Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("service binds");
    let address = listener.local_addr().expect("service address");
    let server = std::thread::spawn(move || {
        let mut bodies = Vec::new();
        for (status, content_type, answer) in answers {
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
            bodies.push(serde_json::from_slice(&body).expect("body is JSON"));
            write!(
                stream,
                "HTTP/1.1 {status} Test\r\nx-amzn-errortype: ValidationException\r\n\
                 content-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                answer.len(),
            )
            .expect("answer writes");
        }
        // A further request must not come.
        listener.set_nonblocking(true).expect("nonblocking");
        assert!(listener.accept().is_err(), "unexpected further request");
        bodies
    });
    (address, server)
}

fn refused(message: &str) -> (u16, &'static str, String) {
    let body = json!({"message": message, "error": {"message": message}});
    (400, "application/json", body.to_string())
}

fn connect(request: &mut ModelTurnRequest, address: std::net::SocketAddr, transport: &str) {
    let settings = &mut request.provider_context.settings;
    settings.insert("transport".into(), transport.into());
    settings.insert("region".into(), "us-east-1".into());
    let key = if transport == "bedrock_runtime" {
        "endpoint_url"
    } else {
        "mantle_base_url"
    };
    settings.insert(key.into(), format!("http://{address}"));
    request
        .provider_context
        .env
        .insert("AWS_BEARER_TOKEN_BEDROCK".into(), "test-token".into());
}

async fn run_turn(
    request: &ModelTurnRequest,
) -> (
    Result<bcode_model_provider_runtime::StreamOutcome, ProviderError>,
    Vec<ProviderTurnEvent>,
) {
    let turn = TurnState::default();
    let outcome = crate::stream_bedrock_turn_inner(request, &turn, std::sync::Arc::default()).await;
    (outcome, turn.drain())
}

fn stored_state(events: &[ProviderTurnEvent]) -> Option<Value> {
    events.iter().rev().find_map(|event| match event {
        ProviderTurnEvent::ProviderMetadata { metadata } if metadata.key == "provider_state" => {
            Some(serde_json::from_str(&metadata.value).expect("state is JSON"))
        }
        _ => None,
    })
}

fn sse(events: &[Value]) -> (u16, &'static str, String) {
    let mut body = String::new();
    for event in events {
        body.extend(["data: ", &event.to_string(), "\n\n"]);
    }
    (200, "text/event-stream", body)
}

#[tokio::test]
async fn a_refused_replay_is_sent_once_more_without_thinking_and_never_again() {
    for control in [ReasoningControl::Budget, ReasoningControl::Adaptive] {
        let done = sse(&[
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}),
            json!({"type": "message_stop"}),
        ]);
        let (address, service) =
            simulated_service(vec![refused("Invalid signature"), done.clone(), done]);
        let mut request = one_round(control);
        connect(&mut request, address, "mantle_anthropic");

        let (outcome, events) = run_turn(&request).await;
        outcome.expect("the second request succeeds");
        request.conversation_reuse.provider_state = stored_state(&events);
        assert_eq!(request.conversation_reuse.provider_state, Some(json!({})));
        let (outcome, _) = run_turn(&request).await;
        outcome.expect("the next request succeeds");

        let bodies = service.join().expect("service ends");
        assert_eq!(
            bodies[0]["messages"][1]["content"],
            json!([thinking("a"), tool_use("call-a")])
        );
        assert!(bodies[0].get("thinking").is_some());
        for body in &bodies[1..] {
            assert_eq!(body["messages"][1]["content"], json!([tool_use("call-a")]));
            // A budget needs the lost thinking, adaptive thinking does not.
            assert_eq!(
                body.get("thinking").is_some(),
                control == ReasoningControl::Adaptive
            );
        }
    }
}

#[tokio::test]
async fn runtime_surfaces_give_up_after_one_request_without_thinking() {
    for surface in [ThinkingSurface::Converse, ThinkingSurface::Messages] {
        let (address, service) =
            simulated_service(vec![refused("Invalid signature"), refused("Still invalid")]);
        let mut request = one_round(ReasoningControl::Budget);
        if surface == ThinkingSurface::Converse {
            request = self::request(ReasoningControl::Budget);
            let turn =
                stream_converse(&request, &[converse_thinking("a"), converse_tool("call-a")]);
            assert!(host_round(&mut request, &[], &turn));
        }
        connect(&mut request, address, "bedrock_runtime");
        if surface == ThinkingSurface::Messages {
            // The catalog surface selects InvokeModel only on the explicit runtime transport.
            request.provider_context.api_surface = Some(bcode_model::ModelApiSurface::Messages);
        }

        let (outcome, events) = run_turn(&request).await;
        let error = outcome.expect_err("both requests are refused");
        assert_eq!(error.category, ProviderErrorCategory::InvalidRequest);
        assert_eq!(stored_state(&events), Some(json!({})));
        let bodies = service.join().expect("service ends");
        assert_eq!(bodies.len(), 2);
        assert!(bodies[0].to_string().contains("sig-a"));
        assert!(!bodies[1].to_string().contains("sig-a"));
        assert!(!bodies[1].to_string().contains("budget_tokens"));
    }
}

#[tokio::test]
async fn a_refusal_without_replayed_thinking_is_not_sent_again() {
    let (address, service) = simulated_service(vec![refused("Bad request")]);
    let mut request = request(ReasoningControl::Budget);
    connect(&mut request, address, "mantle_anthropic");
    let (outcome, events) = run_turn(&request).await;
    outcome.expect_err("the request is refused");
    assert_eq!(stored_state(&events), None);
    assert_eq!(service.join().expect("service ends").len(), 1);
}

#[tokio::test]
async fn a_replay_refused_inside_the_stream_is_discarded_but_not_sent_again() {
    let (address, service) = simulated_service(vec![sse(&[json!({
        "type": "error",
        "error": {"type": "invalid_request_error", "message": "Invalid signature"},
    })])]);
    let mut request = one_round(ReasoningControl::Budget);
    connect(&mut request, address, "mantle_anthropic");
    let (outcome, events) = run_turn(&request).await;
    outcome.expect_err("the stream fails");
    assert_eq!(stored_state(&events), Some(json!({})));
    assert_eq!(service.join().expect("service ends").len(), 1);
}
