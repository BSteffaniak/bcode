use bcode_workflow::models::{AgentResponse, Schema, TaskState, ToolPolicy};
use serde_json::json;

use super::*;

fn step(response: AgentResponse) -> AgentStep {
    AgentStep {
        prompt: "Summarize.".into(),
        profile: None,
        model: None,
        tools: Some(ToolPolicy {
            allow: vec!["read".into()],
            deny: Vec::new(),
        }),
        context: AgentContext::Fresh,
        response,
    }
}

fn session() -> AgentSession {
    AgentSession {
        session: "s-1".into(),
        turn: Some("t-1".into()),
        resumes: 0,
        shared: false,
    }
}

#[test]
fn the_prompt_carries_the_input_as_json() {
    let step = step(AgentResponse::Text);
    assert_eq!(prompt(&step, &Value::Null), "Summarize.");
    let text = prompt(&step, &json!({ "file": "a.rs" }));
    assert!(
        text.starts_with("Summarize.\n\nInput:\n```json\n"),
        "{text}"
    );
    assert!(text.contains("\"file\": \"a.rs\""), "{text}");
}

#[test]
fn text_output_names_the_session_and_turn() {
    let value = output(
        &step(AgentResponse::Text),
        &Value::Null,
        &session(),
        "t-1",
        Some("done".into()),
    )
    .unwrap();
    assert_eq!(
        value,
        json!({ "text": "done", "session_id": "s-1", "turn_id": "t-1" })
    );
    assert_eq!(recorded_session(&value).as_deref(), Some("s-1"));
}

#[test]
fn schema_output_is_the_parsed_answer_or_a_terminal_failure() {
    let step = step(AgentResponse::Schema {
        schema: Schema(json!({ "type": "object" })),
        max_corrections: None,
    });
    assert_eq!(
        structured_output(&step, None),
        Some((json!({ "type": "object" }), 2))
    );
    let value = output(
        &step,
        &Value::Null,
        &session(),
        "t-1",
        Some(r#"{"ok":true}"#.into()),
    );
    assert_eq!(value.unwrap(), json!({ "ok": true }));
    let error = output(
        &step,
        &Value::Null,
        &session(),
        "t-1",
        Some("not json".into()),
    )
    .unwrap_err();
    assert_eq!(error.code, "agent_output_invalid");
    assert_eq!(error.class, bcode_workflow::models::FailureClass::Terminal);
    assert_eq!(
        error.detail.as_ref().and_then(recorded_session).as_deref(),
        Some("s-1")
    );
}

#[test]
fn contribute_fills_one_field_and_keeps_the_rest() {
    let step = step(AgentResponse::Contribute {
        field: "summary".into(),
    });
    let schema = json!({ "properties": { "summary": { "type": "string" } } });
    let (requested, _) = structured_output(&step, Some(&schema)).unwrap();
    assert_eq!(
        requested,
        json!({
            "type": "object",
            "properties": { "summary": { "type": "string" } },
            "required": ["summary"],
        })
    );
    let value = output(
        &step,
        &json!({ "file": "a.rs", "summary": null }),
        &session(),
        "t-1",
        Some(r#"{"summary":"short"}"#.into()),
    )
    .unwrap();
    assert_eq!(value, json!({ "file": "a.rs", "summary": "short" }));
}

#[test]
fn memos_are_read_per_attempt() {
    let mut record: bcode_workflow::models::TaskRecord = serde_json::from_value(json!({
        "run_id": "run-1",
        "id": 2,
        "kind": AGENT_KIND,
        "version": 1,
        "input": {},
        "state": serde_json::to_value(TaskState::pending(Value::Null)).unwrap(),
        "created_at": 0,
        "revision": 1,
    }))
    .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(memoed_session(&record), None);
    record
        .memos
        .insert("session@0".into(), json!({ "id": "s-0" }));
    record.memos.insert("turn@0".into(), json!("t-0"));
    assert_eq!(
        memoed_session(&record),
        Some(AgentSession {
            session: "s-0".into(),
            turn: Some("t-0".into()),
            resumes: 0,
            shared: false,
        })
    );
    record.memos.insert("turn@0#1".into(), json!("t-0b"));
    assert_eq!(
        memoed_session(&record),
        Some(AgentSession {
            session: "s-0".into(),
            turn: Some("t-0b".into()),
            resumes: 1,
            shared: false,
        })
    );
    record.attempt = 1;
    assert_eq!(memoed_session(&record), None);
}
