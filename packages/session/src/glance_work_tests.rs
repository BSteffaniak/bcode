use super::*;
use crate::SessionManager;
use bcode_session_models::SessionId;

async fn glance(sessions: &SessionManager, id: SessionId) -> SessionGlanceWork {
    sessions.session_glance_projection(id).await.unwrap().work
}

/// The same session in memory and in its database, since both ways answer a glance.
async fn for_each_store(check: impl AsyncFn(SessionManager, SessionId)) {
    let root = tempfile::tempdir().unwrap();
    for sessions in [
        SessionManager::default(),
        SessionManager::persistent(root.path()).unwrap(),
    ] {
        let id = sessions
            .create_session(None, root.path().to_path_buf())
            .await
            .unwrap()
            .id;
        check(sessions, id).await;
    }
}

#[test]
fn a_working_harness_does_not_show_an_older_message() {
    use bcode_harness_models::{HarnessCompleteness, HarnessPlacement, HarnessSubmission};
    let session_id = SessionId::new();
    let event = |sequence, kind| SessionEvent {
        schema_version: 1,
        sequence,
        timestamp_ms: sequence,
        session_id,
        provenance: None,
        kind,
    };
    let turn = |sequence| {
        event(
            sequence,
            SessionEventKind::ExternalSubmissionAccepted {
                version: 1,
                submission: Box::new(HarnessSubmission {
                    submission_id: format!("input-{sequence}"),
                    attempt_id: format!("attempt-{sequence}"),
                    session_id: session_id.to_string(),
                    generation: 1,
                    text: "go".into(),
                    placement: HarnessPlacement::NextTurn,
                }),
            },
        )
    };
    let observed = |sequence, kind| {
        event(
            sequence,
            SessionEventKind::ExternalObservationRecorded {
                version: 1,
                observation: Box::new(HarnessObservation {
                    observation_id: sequence.to_string(),
                    session_id: session_id.to_string(),
                    generation: 1,
                    native_correlations: Vec::new(),
                    completeness: HarnessCompleteness::Complete,
                    kind,
                }),
            },
        )
    };
    let mut events = vec![
        turn(1),
        observed(
            2,
            HarnessObservationKind::Result {
                text: "previous turn".into(),
            },
        ),
        turn(3),
    ];
    let fresh = from_events(&events);
    assert_eq!(fresh.outcome, Some(SessionGlanceOutcome::Unfinished));
    assert_eq!(fresh.last_text, None);
    events.push(observed(
        4,
        HarnessObservationKind::Tool {
            native_tool_id: "t".into(),
            name: "shell".into(),
            status: "running".into(),
            input_json: Some("private".into()),
        },
    ));
    assert_eq!(
        from_events(&events).last_text.as_deref(),
        Some("Tool: shell")
    );
    events.push(observed(
        5,
        HarnessObservationKind::Result {
            text: String::new(),
        },
    ));
    let done = from_events(&events);
    assert_eq!(done.outcome, Some(SessionGlanceOutcome::Completed));
    assert_eq!(done.last_text, None);
}

#[tokio::test]
async fn a_glance_tells_how_the_last_turn_ended() {
    for_each_store(async |sessions, id| {
        assert_eq!(glance(&sessions, id).await.outcome, None);
        for (outcome, message, expected) in [
            (
                ModelTurnOutcome::Completed,
                None,
                SessionGlanceOutcome::Completed,
            ),
            (
                ModelTurnOutcome::Error,
                Some("no credit"),
                SessionGlanceOutcome::Failed {
                    reason: Some("no credit".into()),
                },
            ),
            (
                ModelTurnOutcome::Cancelled,
                None,
                SessionGlanceOutcome::Interrupted,
            ),
        ] {
            sessions
                .append_model_turn_started(id, "turn".into())
                .await
                .unwrap();
            sessions
                .append_assistant_message(id, "I looked".into())
                .await
                .unwrap();
            let work = glance(&sessions, id).await;
            assert_eq!(work.outcome, Some(SessionGlanceOutcome::Unfinished));
            assert_eq!(work.last_text.as_deref(), Some("I looked"));
            sessions
                .append_model_turn_finished(id, "turn".into(), outcome, message.map(Into::into))
                .await
                .unwrap();
            assert_eq!(glance(&sessions, id).await.outcome, Some(expected));
        }
    })
    .await;
}

#[tokio::test]
async fn text_without_a_turn_tells_of_no_outcome() {
    for_each_store(async |sessions, id| {
        sessions
            .append_assistant_message(id, "imported".into())
            .await
            .unwrap();
        let work = glance(&sessions, id).await;
        assert_eq!(work.outcome, None);
        assert_eq!(work.last_text.as_deref(), Some("imported"));
        assert_eq!(work.harness, None);
    })
    .await;
}

#[tokio::test]
async fn a_new_title_is_no_activity() {
    for_each_store(async |sessions, id| {
        sessions
            .append_assistant_message(id, "hello".into())
            .await
            .unwrap();
        let before = glance(&sessions, id).await.last_activity_ms;
        assert!(before.is_some());
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        sessions
            .rename_session(id, Some("another".into()))
            .await
            .unwrap();
        assert_eq!(glance(&sessions, id).await.last_activity_ms, before);
    })
    .await;
}
