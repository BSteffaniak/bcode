//! Streams in the shapes that the public documentation of the servers describes.

use super::super::stream_tests::{decode_chat, event_stream};
use super::super::tests::{test_request, test_settings};
use super::super::{
    AuthSettings, ChatStream, StreamLineDecoder, StreamOutcome, apply_provider_static_metadata,
    build_chat_completion_request, model_infos_from_ids, settings_for_context,
    validate_openai_request,
};
use super::*;
use bcode_model::{
    ConversationReuseMode, MessageRole, ModelCacheCapability, ModelMessage, ProviderRequestContext,
    ToolCall, ToolResult,
};
use serde_json::{Value, json};

/// A `DeepSeek` chunk: both fields are always there, one of them `null`.
fn deepseek(reasoning: Option<&str>, content: Option<&str>) -> Value {
    json!({
        "id": "1f633d8b", "object": "chat.completion.chunk", "created": 1_718_345_013,
        "model": "deepseek-v4-pro", "system_fingerprint": "fp_a49d71b8a1",
        "choices": [{"index": 0, "finish_reason": null, "logprobs": null, "delta": {
            "role": "assistant", "content": content, "reasoning_content": reasoning,
        }}],
    })
}

/// A vLLM chunk, with the current field name.
fn vllm(delta: &Value) -> Value {
    json!({
        "id": "chatcmpl-123", "object": "chat.completion.chunk", "created": 1_694_268_190,
        "model": "deepseek-ai/DeepSeek-R1-Distill-Qwen-1.5B",
        "system_fingerprint": "fp_44709d6fcb",
        "choices": [{"index": 0, "delta": delta, "logprobs": null, "finish_reason": null}],
    })
}

/// An `OpenRouter` chunk, with the structured form beside the text.
fn openrouter(reasoning: &str) -> Value {
    json!({
        "id": "gen-1", "object": "chat.completion.chunk", "provider": "Fixture",
        "choices": [{"index": 0, "finish_reason": null, "delta": {
            "role": "assistant", "content": "", "reasoning": reasoning,
            "reasoning_details": [{
                "type": "reasoning.text", "text": reasoning, "signature": null,
                "id": "reasoning-text-1", "index": 0,
            }],
        }}],
    })
}

fn end(reason: &str) -> Value {
    json!({"choices": [{"index": 0, "delta": {}, "finish_reason": reason}]})
}

fn tool_call(id: &str) -> Value {
    json!({"index": 0, "id": id, "type": "function",
        "function": {"name": "lookup", "arguments": "{}"}})
}

/// A short form of the semantic events, in order.
fn outline(events: &[ProviderTurnEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            ProviderTurnEvent::ReasoningActivity { event } => Some(match event {
                ReasoningActivityEvent::Started { order, .. } => format!("start {order}"),
                ReasoningActivityEvent::PartDelta { text, .. } => format!("think {text}"),
                ReasoningActivityEvent::PartCompleted { text, .. } => format!("thought {text}"),
                ReasoningActivityEvent::Finished { activity_order, .. } => {
                    format!("end {activity_order}")
                }
                ReasoningActivityEvent::OpaqueObserved { .. } => "opaque".to_owned(),
            }),
            ProviderTurnEvent::TextDelta { text } => Some(format!("text {text}")),
            ProviderTurnEvent::ToolCallStarted { call_id, .. } => Some(format!("tool {call_id}")),
            _ => None,
        })
        .collect()
}

#[test]
fn only_reasoning_is_reported_live_and_completed() {
    let streams = [
        vec![deepseek(Some("Hm"), None), deepseek(Some(", so"), None)],
        vec![
            vllm(&json!({"role": "assistant", "content": ""})),
            vllm(&json!({"reasoning": "Hm"})),
            vllm(&json!({"reasoning": ", so"})),
        ],
        vec![openrouter("Hm"), openrouter(", so")],
    ];
    for mut chunks in streams {
        chunks.push(end("length"));
        let (outcome, events) = decode_chat(&chunks);
        assert_eq!(outcome.expect("stream decodes"), StreamOutcome::MaxTokens);
        assert_eq!(
            outline(&events),
            [
                "start 0",
                "think Hm",
                "think , so",
                "thought Hm, so",
                "end 0"
            ]
        );
    }
}

#[test]
fn reasoning_ends_where_text_or_tools_begin() {
    let (outcome, events) = decode_chat(&[
        deepseek(Some("9.11 or 9.8"), None),
        deepseek(None, Some("9.8")),
        end("stop"),
    ]);
    assert_eq!(outcome.expect("stream decodes"), StreamOutcome::Finished);
    assert_eq!(
        outline(&events),
        [
            "start 0",
            "think 9.11 or 9.8",
            "thought 9.11 or 9.8",
            "end 0",
            "text 9.8"
        ]
    );

    let (outcome, events) = decode_chat(&[
        vllm(&json!({"reasoning": "look"})),
        vllm(&json!({"tool_calls": [tool_call("call-1")]})),
        vllm(&json!({"reasoning": "more"})),
        end("tool_calls"),
    ]);
    assert_eq!(outcome.expect("stream decodes"), StreamOutcome::ToolCall);
    assert_eq!(
        outline(&events),
        [
            "start 0",
            "think look",
            "thought look",
            "end 0",
            "tool call-1",
            "start 1",
            "think more",
            "thought more",
            "end 1"
        ]
    );
}

#[test]
fn text_in_several_fields_is_reported_once() {
    let both = |text: &str| vllm(&json!({"reasoning": text, "reasoning_content": text}));
    let details = json!([{"type": "reasoning.summary", "summary": "c", "index": 0}]);
    let (outcome, events) = decode_chat(&[
        both("a"),
        openrouter("b"),
        vllm(&json!({"reasoning": null, "reasoning_details": details})),
        vllm(&json!({"reasoning": {"unknown": 1}, "reasoning_content": 7, "content": "x"})),
        end("stop"),
    ]);
    assert_eq!(outcome.expect("stream decodes"), StreamOutcome::Finished);
    assert_eq!(
        outline(&events),
        [
            "start 0",
            "think a",
            "think b",
            "think c",
            "thought abc",
            "end 0",
            "text x"
        ]
    );
}

fn replay_settings(replay: ReasoningReplay) -> Settings {
    let mut settings = test_settings(
        AuthSettings::ApiKey("fixture".into()),
        OpenAiCompatibleDialect::ChatCompletions,
    );
    settings.base_url = "https://api.deepseek.com".to_owned();
    settings.reasoning_replay = replay;
    settings
}

fn reuse_request(messages: Vec<ModelMessage>, state: Option<Value>) -> ModelTurnRequest {
    let mut request = test_request(messages);
    request.conversation_reuse.mode = ConversationReuseMode::Auto;
    request.conversation_reuse.provider_state = state;
    request
}

fn message(role: MessageRole, content: ContentBlock) -> ModelMessage {
    ModelMessage {
        role,
        content: vec![content],
    }
}

fn text(role: MessageRole, text: &str) -> ModelMessage {
    message(role, ContentBlock::Text { text: text.into() })
}

/// The transcript of one tool round: text and call in separate messages, then the result.
fn round(said: &str, id: &str) -> Vec<ModelMessage> {
    vec![
        text(MessageRole::Assistant, said),
        message(
            MessageRole::Assistant,
            ContentBlock::ToolCall {
                call: ToolCall {
                    id: id.into(),
                    name: "lookup".into(),
                    arguments: json!({}),
                },
            },
        ),
        message(
            MessageRole::Tool,
            ContentBlock::ToolResult {
                result: ToolResult {
                    call_id: id.into(),
                    output: "result".into(),
                    is_error: false,
                    content: Vec::new(),
                },
            },
        ),
    ]
}

/// The provider state after a response to `request`.
fn respond(settings: &Settings, request: &ModelTurnRequest, chunks: &[Value]) -> Option<Value> {
    let turn = TurnState::default();
    let names = BTreeMap::new();
    let mut stream =
        ChatStream::new(&turn, &names).recording(ReplayRecorder::new(settings, request, "model"));
    let mut lines = StreamLineDecoder::default();
    lines.push((event_stream(chunks) + "data: [DONE]\n\n").as_bytes());
    stream.process_lines(&mut lines).expect("stream decodes");
    turn.drain().into_iter().find_map(|event| match event {
        ProviderTurnEvent::ProviderMetadata { metadata } => {
            assert_eq!(metadata.key, "provider_state");
            Some(serde_json::from_str(&metadata.value).expect("state is JSON"))
        }
        _ => None,
    })
}

fn assistant_messages(settings: &Settings, request: &ModelTurnRequest) -> Vec<Value> {
    let body = build_chat_completion_request(settings, request, "model").expect("request builds");
    serde_json::to_value(&body.messages)
        .expect("messages serialize")
        .as_array()
        .expect("messages")
        .iter()
        .filter(|message| message["role"] == "assistant")
        .cloned()
        .collect()
}

/// Two responses, a tool round and an answer, and the request that follows them.
fn conversation(settings: &Settings) -> ModelTurnRequest {
    let mut messages = vec![text(MessageRole::User, "question")];
    let state = respond(
        settings,
        &reuse_request(messages.clone(), None),
        &[
            deepseek(Some("first "), None),
            deepseek(Some("thought"), None),
            deepseek(None, Some("I look.")),
            vllm(&json!({"tool_calls": [tool_call("call-1")]})),
            end("tool_calls"),
        ],
    );
    messages.extend(round("I look.", "call-1"));
    let state = respond(
        settings,
        &reuse_request(messages.clone(), state),
        &[
            deepseek(Some("second"), None),
            deepseek(None, Some("Answer.")),
            end("stop"),
        ],
    );
    messages.push(text(MessageRole::Assistant, "Answer."));
    messages.push(text(MessageRole::User, "next"));
    reuse_request(messages, state)
}

#[test]
fn reasoning_returns_in_the_chosen_field_with_its_message() {
    let settings = replay_settings(ReasoningReplay::Field(
        CatalogReasoningField::ReasoningContent,
    ));
    let mut request = conversation(&settings);
    let messages = assistant_messages(&settings, &request);
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["content"], "I look.");
    assert_eq!(messages[0]["reasoning_content"], "first thought");
    assert_eq!(messages[0]["tool_calls"][0]["id"], "call-1");
    assert_eq!(messages[1]["content"], "Answer.");
    assert_eq!(messages[1]["reasoning_content"], "second");
    assert!(
        messages
            .iter()
            .all(|message| message.get("reasoning").is_none())
    );

    let settings = replay_settings(ReasoningReplay::Field(CatalogReasoningField::Reasoning));
    let messages = assistant_messages(&settings, &request);
    assert_eq!(messages[0]["reasoning"], "first thought");
    assert!(messages[0].get("reasoning_content").is_none());

    // Without recorded reasoning only the field that servers insist on is filled.
    request.conversation_reuse.provider_state = None;
    let messages = assistant_messages(&settings, &request);
    assert!(
        messages
            .iter()
            .all(|message| message.get("reasoning").is_none())
    );
    let settings = replay_settings(ReasoningReplay::Field(
        CatalogReasoningField::ReasoningContent,
    ));
    let messages = assistant_messages(&settings, &request);
    assert_eq!(messages.len(), 3);
    assert!(
        messages
            .iter()
            .all(|message| message["reasoning_content"] == " ")
    );
}

#[test]
fn a_changed_transcript_keeps_the_reasoning_that_still_matches() {
    let settings = replay_settings(ReasoningReplay::Field(CatalogReasoningField::Reasoning));
    let mut request = conversation(&settings);
    // Compaction replaced the tool round.
    request.messages.drain(1..4);
    let messages = assistant_messages(&settings, &request);
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["reasoning"], "second");

    let mut request = conversation(&settings);
    request.messages[1] = text(MessageRole::Assistant, "Other words.");
    let messages = assistant_messages(&settings, &request);
    assert_eq!(messages.len(), 3);
    assert!(messages[0].get("reasoning").is_none());
    assert_eq!(messages[1]["reasoning"], "first thought");
    assert_eq!(messages[2]["reasoning"], "second");
}

/// Continue `request` with a response, its transcript messages and the next user message.
fn advance(
    settings: &Settings,
    mut request: ModelTurnRequest,
    chunks: &[Value],
    transcript: Vec<ModelMessage>,
) -> ModelTurnRequest {
    if let Some(state) = respond(settings, &request, chunks) {
        request.conversation_reuse.provider_state = Some(state);
    }
    request.messages.extend(transcript);
    request
}

#[test]
fn a_tool_round_after_compaction_is_accepted_and_keeps_its_reasoning() {
    let settings = replay_settings(ReasoningReplay::Field(
        CatalogReasoningField::ReasoningContent,
    ));
    // The host discards the state with the compacted history; a recent tool round stays.
    let mut messages = vec![text(MessageRole::User, "summary")];
    messages.extend(round("Kept.", "call-1"));
    let request = advance(
        &settings,
        reuse_request(messages, None),
        &[
            deepseek(Some("fresh"), None),
            deepseek(None, Some("I look.")),
            vllm(&json!({"tool_calls": [tool_call("call-2")]})),
            end("tool_calls"),
        ],
        round("I look.", "call-2"),
    );
    let messages = assistant_messages(&settings, &request);
    let of_call = |id: &str| {
        messages
            .iter()
            .find(|message| message["tool_calls"][0]["id"] == id)
            .expect("message with the call")
    };
    assert_eq!(of_call("call-1")["reasoning_content"], " ");
    assert_eq!(of_call("call-2")["reasoning_content"], "fresh");
}

#[test]
fn repeated_text_gets_only_its_own_reasoning() {
    let settings = replay_settings(ReasoningReplay::Field(CatalogReasoningField::Reasoning));
    let done = || {
        vec![
            text(MessageRole::Assistant, "Done."),
            text(MessageRole::User, "next"),
        ]
    };
    let mut request = reuse_request(vec![text(MessageRole::User, "question")], None);
    let plain = [deepseek(None, Some("Done.")), end("stop")];
    let thinking = [
        deepseek(Some("thought"), None),
        deepseek(None, Some("Done.")),
        end("stop"),
    ];
    request = advance(&settings, request, &plain, done());
    request = advance(&settings, request, &thinking, done());
    let messages = assistant_messages(&settings, &request);
    assert!(messages[0].get("reasoning").is_none());
    assert_eq!(messages[1]["reasoning"], "thought");

    // A message that was never recorded does not reach past a tool round for its text.
    let mut request = reuse_request(vec![text(MessageRole::User, "question")], None);
    request.messages.extend(done());
    let call = [
        deepseek(Some("look"), None),
        deepseek(None, Some("I look.")),
        vllm(&json!({"tool_calls": [tool_call("call-1")]})),
        end("tool_calls"),
    ];
    request = advance(&settings, request, &call, round("I look.", "call-1"));
    request = advance(&settings, request, &thinking, done());
    let messages = assistant_messages(&settings, &request);
    assert!(messages[0].get("reasoning").is_none());
    assert_eq!(messages[1]["reasoning"], "look");
    assert_eq!(messages[2]["reasoning"], "thought");
}

#[test]
fn a_cut_off_answer_keeps_its_reasoning() {
    let settings = replay_settings(ReasoningReplay::Field(CatalogReasoningField::Reasoning));
    let request = reuse_request(vec![text(MessageRole::User, "question")], None);
    let cut = |delta: Value| [deepseek(Some("thought"), None), delta, end("length")];
    let answer = advance(
        &settings,
        request.clone(),
        &cut(deepseek(None, Some("Half an"))),
        vec![text(MessageRole::Assistant, "Half an")],
    );
    let messages = assistant_messages(&settings, &answer);
    assert_eq!(messages[0]["reasoning"], "thought");
    // A call that was cut off is not in the transcript.
    let call = cut(vllm(&json!({"tool_calls": [tool_call("call-1")]})));
    assert_eq!(respond(&settings, &request, &call), None);
}

#[test]
fn reasoning_never_reaches_another_endpoint_or_model() {
    let replay = ReasoningReplay::Field(CatalogReasoningField::Reasoning);
    let settings = replay_settings(replay.clone());
    let request = conversation(&settings);
    let state = request.conversation_reuse.provider_state.clone();
    assert!(!state.expect("state").to_string().contains("deepseek"));

    let mut other = replay_settings(replay);
    other.base_url = "https://openrouter.ai/api/v1".to_owned();
    let elsewhere = assistant_messages(&other, &request);
    let other_model = build_chat_completion_request(&settings, &request, "other").expect("builds");
    let other_model = serde_json::to_string(&other_model.messages).expect("serializes");
    assert!(!json!(elsewhere).to_string().contains("thought"));
    assert!(!other_model.contains("thought"));
}

#[test]
fn nothing_is_kept_or_sent_by_default() {
    let mut settings = settings_for_context(&ProviderRequestContext {
        settings: BTreeMap::from([("base_url".into(), "https://unknown.example/v1".into())]),
        ..ProviderRequestContext::default()
    });
    settings.reasoning_replay = resolve(&settings, catalog_for(&settings).as_ref(), "model");
    assert_eq!(settings.reasoning_replay, ReasoningReplay::Off);
    let request = conversation(&settings);
    assert_eq!(request.conversation_reuse.provider_state, None);
    let body = json!(assistant_messages(&settings, &request)).to_string();
    assert!(!body.contains("reasoning"));
    let models =
        apply_provider_static_metadata(&settings, model_infos_from_ids(&["m".into()], None));
    assert!(
        !models[0]
            .cache
            .capabilities
            .contains(&ModelCacheCapability::ProviderState)
    );
}

#[test]
fn a_changed_account_keeps_no_state() {
    let settings = replay_settings(ReasoningReplay::Field(CatalogReasoningField::Reasoning));
    let mut request = reuse_request(vec![text(MessageRole::User, "question")], None);
    request
        .metadata
        .insert("suppress_provider_reuse_state".into(), "test".into());
    let chunks = [
        deepseek(Some("thought"), None),
        deepseek(None, Some("Done.")),
        end("stop"),
    ];
    assert_eq!(respond(&settings, &request, &chunks), None);
}

#[test]
fn settings_and_catalog_choose_the_field() {
    let settings = |values: &[(&str, &str)]| {
        settings_for_context(&ProviderRequestContext {
            settings: values
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
            ..ProviderRequestContext::default()
        })
    };
    let catalog = ModelCatalog::new(
        bcode_model_catalog::load_embedded_catalog().expect("embedded catalog loads"),
    );
    let go = ("base_url", super::super::opencode_go::BASE_URL);
    let choice =
        |settings: &Settings, model: &str| resolve(settings, Some(&catalog), model).field();

    let from_catalog = settings(&[go]);
    assert_eq!(
        choice(&from_catalog, "kimi-k3.1-pro"),
        Some(CatalogReasoningField::ReasoningContent)
    );
    assert_eq!(choice(&from_catalog, "gemini-4-argon"), None);
    assert_eq!(
        choice(
            &settings(&[go, ("reasoning_replay", "off")]),
            "kimi-k3.1-pro"
        ),
        None
    );

    let configured = settings(&[("reasoning_replay", "reasoning")]);
    assert_eq!(
        choice(&configured, "any"),
        Some(CatalogReasoningField::Reasoning)
    );
    let models =
        apply_provider_static_metadata(&configured, model_infos_from_ids(&["any".into()], None));
    assert!(
        models[0]
            .cache
            .capabilities
            .contains(&ModelCacheCapability::ProviderState)
    );
    let request = reuse_request(Vec::new(), None);
    validate_openai_request(&configured, &request).expect("reuse is supported");

    let invalid = settings(&[("reasoning_replay", "yes")]);
    assert_eq!(choice(&invalid, "any"), None);
    let error = validate_openai_request(&invalid, &request).expect_err("value is refused");
    assert_eq!(error.code, "invalid_reasoning_replay");

    let responses = settings(&[("dialect", "responses"), ("reasoning_replay", "reasoning")]);
    assert_eq!(choice(&responses, "any"), None);
}

#[test]
fn retained_reasoning_is_bounded_and_keeps_the_latest() {
    let response = |size: usize| RecordedResponse {
        text: String::new(),
        call_ids: Vec::new(),
        reasoning: "x".repeat(size),
    };
    let many = (0..MAX_RETAINED_RESPONSES).map(|_| response(1)).collect();
    assert_eq!(
        retained(many, response(2)).len(),
        MAX_RETAINED_RESPONSES / 2
    );
    let kept = retained(vec![response(10)], response(MAX_RETAINED_BYTES + 1));
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].reasoning.len(), MAX_RETAINED_BYTES + 1);
}
