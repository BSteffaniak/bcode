//! Behavior of the stream decoders with the chunk boundaries and forms compatible servers send.

use super::tests::test_responses_stream_processor;
use super::*;
use std::fmt::Write as _;

/// Decode a Chat Completions body that arrives in `chunks`.
pub fn decode_chat_chunks(
    turn: &TurnState,
    chunks: &[&[u8]],
) -> Result<StreamOutcome, ProviderError> {
    let name_map = BTreeMap::new();
    let mut stream = ChatStream::new(turn, &name_map);
    let mut lines = StreamLineDecoder::default();
    for chunk in chunks {
        lines.push(chunk);
        let outcome = stream.process_lines(&mut lines)?;
        if outcome.is_provider_terminal() {
            return Ok(outcome);
        }
    }
    Ok(StreamOutcome::Cancelled)
}

pub fn event_stream(payloads: &[serde_json::Value]) -> String {
    payloads.iter().fold(String::new(), |mut body, payload| {
        write!(body, "data: {payload}\n\n").expect("writing to a string succeeds");
        body
    })
}

/// Decode one Chat Completions payload per item, followed by `[DONE]`.
pub fn decode_chat(
    payloads: &[serde_json::Value],
) -> (Result<StreamOutcome, ProviderError>, Vec<ProviderTurnEvent>) {
    let body = event_stream(payloads) + "data: [DONE]\n\n";
    let turn = TurnState::default();
    let outcome = decode_chat_chunks(&turn, &[body.as_bytes()]);
    (outcome, turn.drain())
}

fn decode_responses_chunks(
    turn: &TurnState,
    chunks: &[&[u8]],
) -> Result<StreamOutcome, ProviderError> {
    let name_map = BTreeMap::new();
    let processor = test_responses_stream_processor(turn, &name_map);
    let mut lines = StreamLineDecoder::default();
    let mut tool_calls = BTreeMap::new();
    let mut reasoning_items = BTreeMap::new();
    let mut saw_tool_call = false;
    for chunk in chunks {
        lines.push(chunk);
        let outcome = process_responses_stream_lines(
            &mut lines,
            &processor,
            &mut tool_calls,
            &mut reasoning_items,
            &mut saw_tool_call,
        )?;
        if outcome.is_provider_terminal() {
            return Ok(outcome);
        }
    }
    Ok(StreamOutcome::Cancelled)
}

fn decode_responses(
    payloads: &[serde_json::Value],
) -> (Result<StreamOutcome, ProviderError>, Vec<ProviderTurnEvent>) {
    let body = event_stream(payloads);
    let turn = TurnState::default();
    let outcome = decode_responses_chunks(&turn, &[body.as_bytes()]);
    (outcome, turn.drain())
}

fn text(events: &[ProviderTurnEvent]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            ProviderTurnEvent::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn finished_calls(events: &[ProviderTurnEvent]) -> Vec<(&str, &str, &serde_json::Value)> {
    events
        .iter()
        .filter_map(|event| match event {
            ProviderTurnEvent::ToolCallFinished { call } => {
                Some((call.id.as_str(), call.name.as_str(), &call.arguments))
            }
            _ => None,
        })
        .collect()
}

fn started_calls(events: &[ProviderTurnEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            ProviderTurnEvent::ToolCallStarted { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect()
}

fn delta(delta: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({"choices": [{"delta": delta}]})
}

fn finish(reason: &str) -> serde_json::Value {
    serde_json::json!({"choices": [{"delta": {}, "finish_reason": reason}]})
}

fn write_call(arguments: &str) -> serde_json::Value {
    delta(&serde_json::json!({"tool_calls": [{
        "index": 0, "id": "call_1", "function": {"name": "write", "arguments": arguments}
    }]}))
}

#[test]
fn chat_text_and_tool_arguments_survive_a_split_at_every_byte() {
    let body = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"😀 漢字\"}}]}\r\n\r\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c\",",
        "\"function\":{\"name\":\"write\",\"arguments\":\"{\\\"text\\\":\\\"漢😀\\\"}\"}}]}}]}\r\n\r\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\r\n\r\n",
        "data: [DONE]\r\n\r\n",
    )
    .as_bytes();
    for split in 0..=body.len() {
        let turn = TurnState::default();
        let outcome = decode_chat_chunks(&turn, &[&body[..split], &body[split..]]);
        let events = turn.drain();
        assert_eq!(
            outcome.expect("stream decodes"),
            StreamOutcome::ToolCall,
            "split at {split}"
        );
        assert_eq!(text(&events), "😀 漢字", "split at {split}");
        assert_eq!(
            finished_calls(&events),
            [("c", "write", &serde_json::json!({"text": "漢😀"}))],
            "split at {split}"
        );
    }
}

#[test]
fn responses_text_and_tool_arguments_survive_a_split_at_every_byte() {
    let body = concat!(
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"😀 漢字\"}\r\n\r\n",
        "data:{\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{",
        "\"type\":\"function_call\",\"call_id\":\"c\",\"name\":\"write\",",
        "\"arguments\":\"{\\\"text\\\":\\\"漢😀\\\"}\"}}\r\n\r\n",
        "data: {\"type\":\"response.completed\"}\r\n\r\n",
    )
    .as_bytes();
    for split in 0..=body.len() {
        let turn = TurnState::default();
        let outcome = decode_responses_chunks(&turn, &[&body[..split], &body[split..]]);
        let events = turn.drain();
        assert_eq!(
            outcome.expect("stream decodes"),
            StreamOutcome::ToolCall,
            "split at {split}"
        );
        assert_eq!(text(&events), "😀 漢字", "split at {split}");
        assert_eq!(
            finished_calls(&events),
            [("c", "write", &serde_json::json!({"text": "漢😀"}))],
            "split at {split}"
        );
    }
}

#[test]
fn collected_tool_calls_finish_once_on_any_terminal_reason_or_done() {
    for reasons in [
        &["tool_calls"][..],
        &["stop"],
        &["function_call"],
        &["eos"],
        &["", "stop"],
        &["tool_calls", "tool_calls", "stop"],
        &[],
    ] {
        let mut payloads = vec![write_call(r#"{"a":1}"#)];
        payloads.extend(reasons.iter().map(|reason| finish(reason)));
        let (outcome, events) = decode_chat(&payloads);
        assert_eq!(
            outcome.expect("stream decodes"),
            StreamOutcome::ToolCall,
            "{reasons:?}"
        );
        assert_eq!(
            finished_calls(&events),
            [("call_1", "write", &serde_json::json!({"a": 1}))],
            "{reasons:?}"
        );
    }
}

#[test]
fn responses_done_marker_finishes_collected_tool_calls() {
    let turn = TurnState::default();
    let body = concat!(
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",",
        "\"call_id\":\"c\",\"name\":\"write\",\"arguments\":\"{}\"}}\n\ndata: [DONE]\n\n",
    );
    let outcome = decode_responses_chunks(&turn, &[body.as_bytes()]).expect("stream decodes");
    assert_eq!(outcome, StreamOutcome::ToolCall);
    assert_eq!(
        finished_calls(&turn.drain()),
        [("c", "write", &serde_json::json!({}))]
    );
}

#[test]
fn output_limit_is_reported_and_never_finishes_a_tool_call() {
    // The arguments of the second form are valid JSON, which does not make the call complete.
    for arguments in [r#"{"path":"unterm"#, "{}"] {
        let (outcome, events) = decode_chat(&[write_call(arguments), finish("length")]);
        assert_eq!(outcome.expect("stream decodes"), StreamOutcome::MaxTokens);
        assert_eq!(started_calls(&events), ["call_1"]);
        assert_eq!(finished_calls(&events).len(), 0);
    }
    let (outcome, events) = decode_chat(&[
        delta(&serde_json::json!({"content": "cut"})),
        finish("length"),
    ]);
    assert_eq!(outcome.expect("stream decodes"), StreamOutcome::MaxTokens);
    assert_eq!(text(&events), "cut");
}

#[test]
fn filtered_answers_are_reported_and_run_no_tool_call() {
    let responses_filtered = serde_json::json!({
        "type": "response.incomplete",
        "response": {"incomplete_details": {"reason": "content_filter"}}
    });
    for (outcome, events) in [
        decode_chat(&[write_call("{}"), finish("content_filter")]),
        decode_responses(&[
            serde_json::json!({"type": "response.output_item.done", "item": {
                "type": "function_call", "call_id": "c", "name": "write", "arguments": "{}"
            }}),
            responses_filtered,
        ]),
    ] {
        assert_eq!(outcome.expect("stream decodes"), StreamOutcome::Refusal);
        assert_eq!(finished_calls(&events).len(), 0);
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderTurnEvent::Warning { message } if message.contains("content filter")
        )));
    }
}

#[test]
fn refused_answers_keep_their_text_and_are_reported() {
    let item = serde_json::json!({"type": "response.output_item.done", "item": {
        "type": "message", "content": [{"type": "refusal", "refusal": "I cannot help."}]
    }});
    let completed = serde_json::json!({"type": "response.completed"});
    for (outcome, events) in [
        decode_chat(&[
            delta(&serde_json::json!({"content": null, "refusal": "I cannot "})),
            delta(&serde_json::json!({"refusal": "help."})),
            finish("stop"),
        ]),
        decode_responses(&[item.clone(), completed.clone()]),
        decode_responses(&[
            serde_json::json!({"type": "response.refusal.delta", "delta": "I cannot help."}),
            item,
            completed,
        ]),
    ] {
        assert_eq!(outcome.expect("stream decodes"), StreamOutcome::Refusal);
        assert_eq!(text(&events), "I cannot help.");
    }
}

#[test]
fn chat_chunks_with_missing_or_null_fields_decode() {
    let (outcome, events) = decode_chat(&[
        serde_json::json!({"id": "x", "usage": null}),
        serde_json::json!({"choices": null}),
        serde_json::json!({"choices": [{"finish_reason": null}]}),
        serde_json::json!({"choices": [{"delta": null}], "error": null}),
        delta(&serde_json::json!({"content": "ok", "tool_calls": null})),
        finish("stop"),
    ]);
    assert_eq!(outcome.expect("stream decodes"), StreamOutcome::Finished);
    assert_eq!(text(&events), "ok");

    let turn = TurnState::default();
    let body = "data:{\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata:[DONE]\n\n";
    let outcome = decode_chat_chunks(&turn, &[body.as_bytes()]).expect("stream decodes");
    assert_eq!(outcome, StreamOutcome::Finished);
    assert_eq!(text(&turn.drain()), "ok");
}

#[test]
fn tool_call_deltas_without_an_index_are_assigned_to_their_call() {
    let calls = |calls: serde_json::Value| delta(&serde_json::json!({ "tool_calls": calls }));
    // The arguments of each call arrive in pieces, with the id only on the first one.
    let (outcome, events) = decode_chat(&[
        calls(
            serde_json::json!([{"id": "a", "function": {"name": "read", "arguments": "{\"n\""}}]),
        ),
        calls(serde_json::json!([{"function": {"arguments": ":1}"}}])),
        calls(
            serde_json::json!([{"id": "b", "function": {"name": "read", "arguments": "{\"n\":"}}]),
        ),
        calls(serde_json::json!([{"id": "b", "function": {"arguments": "2}"}}])),
        finish("tool_calls"),
    ]);
    assert_eq!(outcome.expect("stream decodes"), StreamOutcome::ToolCall);
    let (one, two) = (serde_json::json!({"n": 1}), serde_json::json!({"n": 2}));
    assert_eq!(
        finished_calls(&events),
        [("a", "read", &one), ("b", "read", &two)]
    );

    // Whole calls, without an id either, still run and are told apart.
    let (outcome, events) = decode_chat(&[
        calls(serde_json::json!([
            {"function": {"name": "read", "arguments": "{\"n\":1}"}},
            {"id": "", "function": {"name": "read", "arguments": "{\"n\":2}"}},
        ])),
        finish("stop"),
    ]);
    assert_eq!(outcome.expect("stream decodes"), StreamOutcome::ToolCall);
    let finished = finished_calls(&events);
    assert_eq!(
        finished.iter().map(|call| call.2).collect::<Vec<_>>(),
        [&one, &two]
    );
    assert!(!finished[0].0.is_empty() && finished[0].0 != finished[1].0);
    assert_eq!(started_calls(&events), [finished[0].0, finished[1].0]);
}

/// Calls of a response whose chunks have these `tool_calls` arrays, as name and arguments.
fn calls_of(arrays: &[serde_json::Value]) -> Vec<(String, serde_json::Value)> {
    let mut payloads = arrays
        .iter()
        .map(|calls| delta(&serde_json::json!({ "tool_calls": calls })))
        .collect::<Vec<_>>();
    payloads.push(finish("tool_calls"));
    let (outcome, events) = decode_chat(&payloads);
    assert_eq!(outcome.expect("stream decodes"), StreamOutcome::ToolCall);
    let finished = finished_calls(&events);
    assert_eq!(
        started_calls(&events),
        finished.iter().map(|call| call.0).collect::<Vec<_>>()
    );
    finished
        .iter()
        .map(|call| (call.1.to_owned(), call.2.clone()))
        .collect()
}

fn call(name: &str, arguments: serde_json::Value) -> (String, serde_json::Value) {
    (name.to_owned(), arguments)
}

#[test]
fn distinct_calls_that_share_an_index_stay_apart() {
    let shared = |id: &str, name: &str, arguments: &str| {
        serde_json::json!({
            "index": 0, "id": id, "function": {"name": name, "arguments": arguments}
        })
    };
    let read = || call("read", serde_json::json!({"p": 1}));
    for (first_arguments, first) in [
        ("", serde_json::json!({})),
        (r#"{"d":2}"#, serde_json::json!({"d": 2})),
    ] {
        let one = shared("a", "list", first_arguments);
        let two = shared("b", "read", r#"{"p":1}"#);
        let expected = [call("list", first), read()];
        assert_eq!(
            calls_of(&[serde_json::json!([&one]), serde_json::json!([&two])]),
            expected
        );
        assert_eq!(calls_of(&[serde_json::json!([one, two])]), expected);
    }

    // The same tool twice, whose second arguments arrive in pieces without an id.
    assert_eq!(
        calls_of(&[
            serde_json::json!([shared("a", "read", "")]),
            serde_json::json!([shared("b", "read", r#"{"p""#)]),
            serde_json::json!([{"index": 0, "function": {"arguments": ":1}"}}]),
        ]),
        [call("read", serde_json::json!({})), read()]
    );

    // A later delta still reaches the first call by its id.
    assert_eq!(
        calls_of(&[
            serde_json::json!([shared("a", "list", ""), shared("b", "read", r#"{"p":1}"#)]),
            serde_json::json!([{"index": 0, "id": "a", "function": {"arguments": r#"{"d":2}"#}}]),
        ]),
        [call("list", serde_json::json!({"d": 2})), read()]
    );
}

#[test]
fn a_changed_id_alone_does_not_start_a_call() {
    for index in [serde_json::json!(0), serde_json::Value::Null] {
        let part = |id: &str, function: serde_json::Value| serde_json::json!([{"index": index, "id": id, "function": function}]);
        assert_eq!(
            calls_of(&[
                part("a", serde_json::json!({"name": "read", "arguments": ""})),
                part("b", serde_json::json!({"arguments": r#"{"p""#})),
                part("c", serde_json::json!({"name": "read", "arguments": ":1}"})),
                part("d", serde_json::json!({"name": "", "arguments": ""})),
            ]),
            [call("read", serde_json::json!({"p": 1}))]
        );
    }
}

#[test]
fn calls_without_an_index_or_id_stay_apart_when_they_have_no_arguments() {
    let function = |name: &str, arguments: &str| serde_json::json!({"function": {"name": name, "arguments": arguments}});
    let empty = || serde_json::json!({});
    let read = || call("read", serde_json::json!({"p": 1}));
    // In one array, also with the same name.
    assert_eq!(
        calls_of(&[serde_json::json!([
            function("list", ""),
            function("list", ""),
            function("read", r#"{"p":1}"#),
        ])]),
        [call("list", empty()), call("list", empty()), read()]
    );
    // In separate chunks, where the name tells them apart.
    assert_eq!(
        calls_of(&[
            serde_json::json!([function("list", "")]),
            serde_json::json!([{"function": {"name": "status"}}]),
            serde_json::json!([function("read", r#"{"p":1}"#)]),
        ]),
        [call("list", empty()), call("status", empty()), read()]
    );
    // A repeated name continues its call.
    assert_eq!(
        calls_of(&[
            serde_json::json!([function("read", "")]),
            serde_json::json!([function("read", r#"{"p""#)]),
            serde_json::json!([function("read", ":1}")]),
            serde_json::json!([function("read", "")]),
        ]),
        [read()]
    );
}

#[test]
fn empty_ids_and_names_do_not_replace_the_real_values() {
    let (outcome, events) = decode_chat(&[
        write_call("{\"a\""),
        delta(&serde_json::json!({"tool_calls": [{
            "index": 0, "id": "", "function": {"name": "", "arguments": ":1}"}
        }]})),
        finish("tool_calls"),
    ]);
    assert_eq!(outcome.expect("stream decodes"), StreamOutcome::ToolCall);
    assert_eq!(started_calls(&events), ["call_1"]);
    assert_eq!(
        finished_calls(&events),
        [("call_1", "write", &serde_json::json!({"a": 1}))]
    );
}

#[test]
fn stream_errors_with_any_code_form_are_reported() {
    for (payload, code, category, retryable) in [
        (
            serde_json::json!({"error": {"message": "failed", "code": 502}, "choices": []}),
            "502",
            ProviderErrorCategory::ProviderInternal,
            true,
        ),
        (
            serde_json::json!({"error": {"message": "failed", "code": 400}}),
            "400",
            ProviderErrorCategory::InvalidRequest,
            false,
        ),
        (
            serde_json::json!({"error": {"message": "failed", "code": null, "type": "bad"}}),
            "bad",
            ProviderErrorCategory::InvalidRequest,
            false,
        ),
        (
            serde_json::json!({"error": "failed"}),
            "api_error",
            ProviderErrorCategory::InvalidRequest,
            false,
        ),
        (
            serde_json::json!({"object": "error", "message": "failed", "code": 429}),
            "429",
            ProviderErrorCategory::RateLimit,
            true,
        ),
    ] {
        let error = decode_chat(&[payload]).0.expect_err("payload is an error");
        assert_eq!(error.code, code);
        assert_eq!(error.message, "failed");
        assert_eq!(error.category, category);
        assert_eq!(error.retryable, retryable);
    }
}

#[test]
fn errors_that_repeat_for_the_same_input_are_not_retryable() {
    for (payloads, code) in [
        (
            vec![serde_json::json!({"choices": "text"})],
            "stream_decode_failed",
        ),
        (
            vec![
                delta(&serde_json::json!({"tool_calls": [{
                    "index": 0, "id": "a", "function": {"arguments": "{}"}
                }]})),
                finish("tool_calls"),
            ],
            "missing_tool_call_name",
        ),
        (vec![finish("error")], "provider_generation_failed"),
    ] {
        let error = decode_chat(&payloads).0.expect_err("stream fails");
        assert_eq!(error.code, code);
        assert!(!error.retryable, "{code}");
    }
    for body in [&b"data: {not json\n"[..], b"data: \"\xff\"\n"] {
        let turn = TurnState::default();
        for error in [
            decode_chat_chunks(&turn, &[body]).expect_err("chat stream fails"),
            decode_responses_chunks(&turn, &[body]).expect_err("responses stream fails"),
        ] {
            assert_eq!(error.code, "stream_decode_failed");
            assert!(!error.retryable);
        }
    }
}
