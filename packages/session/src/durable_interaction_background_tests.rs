//! Session-owned interactions: they outlive their call and turn and settle with their own outcome.
use super::*;

const TITLE: &str = "Which database?";

fn background() -> DurableInteractionTransition {
    let DurableInteractionTransition::Checkpoint { payload } = operation().transition else {
        unreachable!()
    };
    DurableInteractionTransition::Background {
        payload,
        title: TITLE.into(),
    }
}

/// The settlement of `initial`, whose latest revision is `revision`.
fn settle(initial: &DurableInteractionOperation, revision: u64) -> DurableInteractionOperation {
    let mut operation = initial.clone();
    operation.operation_id = "settle".into();
    operation.expected_revision = Some(revision);
    operation.transition = DurableInteractionTransition::Settle {
        outcome: DurableInteractionPayload {
            contract_id: "answer".into(),
            contract_version: 1,
            json: "{\"answer\":1}".into(),
        },
        exchange_resolution: bcode_session_models::ToolExchangeResolutionEvent {
            invocation_id: "call".into(),
            exchange_id: "exchange".into(),
            resolution: bcode_session_models::ToolExchangeResolution::Responded {
                payload: serde_json::json!({"answer": 1}),
            },
        },
        report: "Postgres".into(),
    };
    operation
}

/// The canonical events committing `operation` from `sequence` on.
fn batch(
    session: SessionId,
    sequence: u64,
    operation: &DurableInteractionOperation,
) -> Vec<(SessionEvent, Option<u64>)> {
    let committed = event(session, sequence, operation.clone());
    let mut events = vec![(committed.clone(), None)];
    if let DurableInteractionTransition::Settle {
        exchange_resolution,
        ..
    } = &operation.transition
    {
        events.push((
            SessionEvent {
                sequence: sequence + 1,
                kind: SessionEventKind::ToolExchangeResolved {
                    event: exchange_resolution.clone(),
                },
                ..committed
            },
            None,
        ));
    }
    events
}

/// End the call with its own result and finish the turn, as `sequence` and `sequence + 1`.
async fn finish_call_and_turn(db: &crate::db::SessionDb, session: SessionId, sequence: u64) {
    let mut result = event(session, sequence, operation());
    result.kind = SessionEventKind::ToolInvocationResultRecorded {
        record: ToolInvocationResultRecord {
            invocation_id: "call".into(),
            model_output: "pending".into(),
            is_error: false,
            content: vec![],
            presentation: None,
            result: None,
        },
    };
    db.append_event(&result).await.unwrap();
    let mut finished = event(session, sequence + 1, operation());
    finished.kind = SessionEventKind::ModelTurnFinished {
        turn_id: "turn".into(),
        outcome: bcode_session_models::ModelTurnOutcome::Completed,
        message: None,
    };
    db.append_event(&finished).await.unwrap();
}

#[tokio::test]
async fn a_background_interaction_outlives_its_call_and_turn_and_settles_once() {
    let root = tempfile::tempdir().unwrap();
    let session = SessionId::new();
    let (db, initial) = prepare_fixture(root.path(), session, background()).await;
    finish_call_and_turn(&db, session, 4).await;

    // A partial answer is still accepted after the turn ended.
    let mut edit = initial.clone();
    edit.operation_id = "edit".into();
    edit.expected_revision = Some(1);
    edit.transition = operation().transition;
    let guard = guard_tests::guard(usize::MAX);
    db.append_durable_interaction_batch(&batch(session, 6, &edit), guard.as_ref())
        .await
        .unwrap();

    // A resolution without the settlement never ends it.
    let settlement = settle(&initial, 2);
    let resolution = batch(session, 6, &settlement).remove(1).0;
    assert!(db.append_event(&resolution).await.is_err());

    let events = batch(session, 7, &settlement);
    assert!(
        db.append_durable_interaction_batch(&events[..1], guard.as_ref())
            .await
            .is_err()
    );
    db.append_durable_interaction_batch(&events, guard.as_ref())
        .await
        .unwrap();
    db.close().await.unwrap();

    let db = crate::db::SessionDb::open_turso_in_root(session, root.path())
        .await
        .unwrap();
    let record = db.durable_interaction(&initial.key).await.unwrap().unwrap();
    assert_eq!(
        record.background,
        Some(BackgroundInteractionState {
            title: TITLE.into(),
            report: Some("Postgres".into()),
        })
    );
    assert_eq!(record.tool_result_event_sequence, None);
    let stored = db
        .durable_interaction_operation(&initial.key, "settle")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.operation, settlement);
    let page = db
        .durable_interaction_page(&DurableInteractionQuery {
            limit: 10,
            after_event_sequence: None,
            expected_generation: None,
        })
        .await
        .unwrap();
    assert!(page.entries[0].background && page.entries[0].terminal);

    let mut again = settle(&initial, 3);
    again.operation_id = "second-outcome".into();
    assert!(
        db.append_durable_interaction_batch(&batch(session, 9, &again), guard.as_ref())
            .await
            .is_err()
    );
    db.close().await.unwrap();
}

#[tokio::test]
async fn a_background_interaction_starts_only_in_a_running_call() {
    let root = tempfile::tempdir().unwrap();
    let session = SessionId::new();
    let (db, initial) = prepare_fixture(root.path(), session, background()).await;
    // The key is taken already, so use the validation of a first transition directly.
    validate_current_lifecycle(db.database(), &initial, false)
        .await
        .unwrap();
    finish_call_and_turn(&db, session, 4).await;
    assert!(
        validate_current_lifecycle(db.database(), &initial, false)
            .await
            .is_err()
    );
    db.close().await.unwrap();
}

#[test]
fn ownership_decides_which_transition_ends_an_interaction() {
    let own = advance(None, &operation(), 1).unwrap();
    assert!(advance(Some(own.clone()), &settle(&operation(), 1), 2).is_err());
    let mut convert = operation();
    convert.operation_id = "convert".into();
    convert.expected_revision = Some(1);
    convert.transition = background();
    assert!(advance(Some(own), &convert, 2).is_err());

    let mut initial = operation();
    initial.transition = background();
    let owned_by_session = advance(None, &initial, 1).unwrap();
    assert!(
        advance(
            Some(owned_by_session.clone()),
            &complete(&owned_by_session),
            2
        )
        .is_err()
    );
    let settled = advance(Some(owned_by_session), &settle(&initial, 1), 2).unwrap();
    assert!(settled.outcome.is_some());
    assert_eq!(settled.receipt.tool_result_event_sequence, None);
}
