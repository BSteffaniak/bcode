//! Streams in the shapes that the public documentation of the servers describes.

use super::super::StreamOutcome;
use super::super::stream_tests::decode_chat;
use super::*;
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
