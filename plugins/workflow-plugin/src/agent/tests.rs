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
        interaction_destination: None,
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
        None,
        Some("done".into()),
        Some("done"),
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
    let schema = json!({
        "type": "object",
        "properties": { "ok": { "type": "boolean" } },
        "required": ["ok"],
    });
    let read = |answer: &str| {
        output(
            &step,
            &Value::Null,
            &session(),
            Some(&schema),
            Some(format!("Let me look at the files first.\n\n{answer}")),
            Some(answer),
        )
    };
    for answer in [
        r#"{"ok":true}"#,
        "```json\n{\"ok\":true}\n```",
        "Here is the result:\n{\"ok\":true}",
    ] {
        assert_eq!(read(answer).unwrap(), json!({ "ok": true }), "{answer}");
    }
    assert_eq!(
        read(r#"{"ok":"yes"}"#).unwrap_err().code,
        "agent_output_invalid",
        "a value that does not match the schema is no answer"
    );
    let error = read("not json").unwrap_err();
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
        Some(&requested),
        Some(r#"{"summary":"short"}"#.into()),
        Some(r#"{"summary":"short"}"#),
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
            interaction_destination: None,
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
            interaction_destination: None,
        })
    );
    record.attempt = 1;
    assert_eq!(memoed_session(&record), None);
    // An attempt that never learned what became of its session hands it on.
    record.memos.insert("unanswered@0".into(), json!(true));
    assert_eq!(
        memoed_session(&record).map(|session| session.session),
        Some("s-0".into())
    );
    record.attempt = 2;
    assert_eq!(memoed_session(&record), None, "attempt 1 ended on its own");
}

#[test]
fn the_blocked_annotation_is_read_only_from_live_agent_checkpoints() {
    use bcode_workflow::models::TaskRecord;
    use bcode_workflow_ui_models::PersonWait;

    let record = |kind: &str, state: serde_json::Value| -> TaskRecord {
        serde_json::from_value(serde_json::json!({
            "run_id": "run-1",
            "id": 2,
            "kind": kind,
            "version": 1,
            "input": null,
            "state": state,
            "created_at": 0,
            "revision": 1,
        }))
        .expect("a record")
    };
    let sleeping = |checkpoint: serde_json::Value| serde_json::json!({ "status": "sleeping", "checkpoint": checkpoint });
    let agent = bcode_workflow::steps::AGENT_KIND;
    assert_eq!(
        super::waiting_on(&record(
            agent,
            sleeping(serde_json::json!({ "waiting_on": "permission" }))
        )),
        Some(PersonWait::Permission)
    );
    assert_eq!(
        super::waiting_on(&record(agent, sleeping(serde_json::json!({ "polls": 2 })))),
        None,
        "checkpoints written before the annotation existed"
    );
    assert_eq!(
        super::waiting_on(&record(
            agent,
            sleeping(serde_json::json!({ "waiting_on": "a_future_kind" }))
        )),
        None,
        "an unknown value is not guessed"
    );
    assert_eq!(
        super::waiting_on(&record(
            "wait",
            sleeping(serde_json::json!({ "waiting_on": "input" }))
        )),
        None,
        "only agent steps report it"
    );
    assert_eq!(
        super::sessions::activity_of(&[
            bcode_session_models::SessionActivityState::Running,
            bcode_session_models::SessionActivityState::InputWait,
        ]),
        super::sessions::Activity::WaitingOnPerson(PersonWait::Input)
    );
}

#[test]
fn a_refused_spawn_is_passing_or_final_by_its_code() {
    use bcode_session_models::{SessionSpawnFailure, SessionSpawnResult, SessionSpawnStage};

    let refused = |code: &str| {
        sessions::spawned_turn(SessionSpawnResult {
            session: None,
            admission: None,
            failure: Some(SessionSpawnFailure {
                stage: SessionSpawnStage::Admission,
                code: code.into(),
                message: "refused".into(),
            }),
        })
        .unwrap_err()
    };
    for (code, passing) in [
        ("session_spawn_account_busy", true),
        ("session_transport_unavailable", true),
        ("session_application_stopped", true),
        ("session_database_locked", true),
        (bcode_client::DAEMON_STOPPED_CODE, true),
        ("session_spawn_selection_unavailable", false),
        ("working_directory_unavailable", false),
    ] {
        let error = refused(code);
        assert_eq!((error.code.as_str(), error.transient), (code, passing));
    }
}

#[test]
fn an_admitted_turn_is_found_by_its_producer_and_key() {
    use bcode_session_models::{
        CURRENT_SESSION_EVENT_SCHEMA_VERSION, ClientId, PromptSubmission, SessionEvent,
        SessionEventKind, SessionId, SubmissionId, SubmissionPlacement, SubmissionTarget,
        TurnAdmissionMetadata, TurnId, TurnOrigin,
    };

    let session = SessionId::new();
    let admission = |producer: &str, key: &str| TurnAdmissionMetadata {
        origin: Some(TurnOrigin {
            producer: producer.into(),
            correlation_id: None,
            display_label: None,
        }),
        idempotency_key: Some(key.into()),
        ..TurnAdmissionMetadata::default()
    };
    let event = |sequence: u64, kind: SessionEventKind| SessionEvent {
        schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
        sequence,
        timestamp_ms: sequence,
        session_id: session,
        provenance: None,
        kind,
    };
    let queued = |sequence: u64, admission: TurnAdmissionMetadata, steering: bool| {
        let turn_id = TurnId::from_accepted_event(session, sequence);
        event(
            sequence,
            SessionEventKind::SubmissionAccepted {
                submission: PromptSubmission {
                    id: SubmissionId(format!("s-{sequence}")),
                    client_id: ClientId::new(),
                    text: "review".into(),
                    admission,
                    requested_placement: SubmissionPlacement::FollowUp,
                    target: if steering {
                        SubmissionTarget::Steering { turn_id }
                    } else {
                        SubmissionTarget::OwnTurn { turn_id }
                    },
                    execution_descriptor: None,
                    redirected_from: None,
                    steering_refusal: None,
                    work: None,
                },
            },
        )
    };
    let events = [
        queued(1, admission("someone.else", "queued"), false),
        queued(2, admission(sessions::AGENT_PRODUCER, "queued"), true),
        queued(3, admission(sessions::AGENT_PRODUCER, "queued"), false),
        event(
            4,
            SessionEventKind::UserMessage {
                client_id: ClientId::new(),
                text: "review".into(),
                admission: admission(sessions::AGENT_PRODUCER, "direct"),
            },
        ),
    ];
    assert_eq!(
        sessions::admitted_with(&events, "queued"),
        Some(format!("{session}-3"))
    );
    assert_eq!(
        sessions::admitted_with(&events, "direct"),
        Some(format!("{session}-4"))
    );
    assert_eq!(sessions::admitted_with(&events, "queue"), None);
}
