//! Cancelling a turn that is starting: its message is activated, and the turn is not registered
//! as the session's current one yet.

use super::delegation_queue_tests::{Fixture, HeldFakeTurns, request, wait_for};
use super::*;
use bcode_session_models::delegation::NativeAdmissionResponse;
use bcode_session_models::native_delegation_bpdl::native_delegation as contract;
use bcode_session_models::{SubmissionRecord, SubmissionStatus};

/// Who cancels the starting turn.
#[derive(Clone, Copy)]
enum Canceller {
    /// The parent interrupts its child.
    Interrupt,
    /// The parent's delegating turn is cancelled.
    DelegatingTurn,
    /// A client cancels whatever the session runs.
    Client,
}

async fn cancel(fixture: &Fixture, parent: SessionId, child: SessionId, canceller: Canceller) {
    match canceller {
        Canceller::Interrupt => {
            let _: serde_json::Value = fixture
                .call(
                    parent,
                    contract::OP_INTERRUPT.as_str(),
                    serde_json::json!({"session_id": child}),
                )
                .await;
        }
        Canceller::DelegatingTurn => {
            native_delegation::cancel_turn_dependents(&fixture.state, parent, "delegating").await;
        }
        Canceller::Client => assert!(
            Box::pin(session_operations::cancel_turn(
                &fixture.state,
                child,
                true,
                ClientId::new(),
                None,
            ))
            .await
            .unwrap()
        ),
    }
}

async fn send(fixture: &Fixture, parent: SessionId, child: SessionId, prompt: &str) {
    let _: NativeAdmissionResponse = fixture
        .call(
            parent,
            contract::OP_CONTINUE_CHILD.as_str(),
            serde_json::json!({
                "session_id": child,
                "prompt": prompt,
                "idempotency_key": prompt,
            }),
        )
        .await;
}

async fn message(state: &ServerState, child: SessionId, prompt: &str) -> SubmissionRecord {
    let history = state.sessions.session_history(child).await.unwrap();
    let id = history
        .into_iter()
        .find_map(|event| match event.kind {
            SessionEventKind::SubmissionAccepted { submission } if submission.text == prompt => {
                Some(submission.id)
            }
            _ => None,
        })
        .expect("accepted message");
    state.sessions.submission(child, id).await.unwrap().unwrap()
}

/// How the turn of `prompt` ended, if it did.
async fn outcome(state: &ServerState, child: SessionId, prompt: &str) -> Option<ModelTurnOutcome> {
    let turn = message(state, child, prompt)
        .await
        .submission
        .target
        .turn_id()
        .0
        .clone();
    let history = state.sessions.session_history(child).await.unwrap();
    history.into_iter().find_map(|event| match event.kind {
        SessionEventKind::ModelTurnFinished {
            turn_id, outcome, ..
        } if turn_id == turn => Some(outcome),
        _ => None,
    })
}

/// Cancel a child's starting turn while one message waits, send another message after the
/// cancellation, and let the turn go on.
async fn cancel_a_starting_turn(canceller: Canceller) {
    let fixture = Fixture::new().await;
    let state = Arc::clone(&fixture.state);
    let parent = fixture.coordinator().await;
    // The turn would run until released, so only a cancellation ends it.
    let _held = HeldFakeTurns::hold(&state, parent).await;
    let first = request("echo-all first");
    let child = first.child_id;
    let (reached, resume) = test_pause::arm(test_pause::Point::TurnStart, child);
    let _: NativeAdmissionResponse = fixture
        .call(
            parent,
            contract::OP_DELEGATE.as_str(),
            serde_json::to_value(first).unwrap(),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(30), reached)
        .await
        .expect("the turn starts")
        .unwrap();
    state
        .delegated_turn_dependents
        .lock()
        .unwrap()
        .entry((parent, "delegating".into()))
        .or_default()
        .insert(child);
    send(&fixture, parent, child, "waiting").await;

    let later = async {
        wait_for("the waiting message is cancelled", || async {
            matches!(
                message(&state, child, "waiting").await.status,
                SubmissionStatus::Cancelled { .. }
            )
        })
        .await;
        send(&fixture, parent, child, "later").await;
        resume.send(()).unwrap();
    };
    Box::pin(tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(cancel(&fixture, parent, child, canceller), later)
    }))
    .await
    .expect("the cancellation is answered");

    wait_for("the starting turn ends", || async {
        outcome(&state, child, "echo-all first").await.is_some()
    })
    .await;
    assert_eq!(
        outcome(&state, child, "echo-all first").await,
        Some(ModelTurnOutcome::Cancelled)
    );
    wait_for("the later message's turn ends", || async {
        outcome(&state, child, "later").await.is_some()
    })
    .await;
    assert_eq!(
        outcome(&state, child, "later").await,
        Some(ModelTurnOutcome::Completed)
    );
    assert_eq!(outcome(&state, child, "waiting").await, None);
    state.request_shutdown();
    drop(state);
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupt_cancels_a_child_whose_turn_is_starting() {
    Box::pin(cancel_a_starting_turn(Canceller::Interrupt)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_delegating_turn_cancels_a_child_whose_turn_is_starting() {
    Box::pin(cancel_a_starting_turn(Canceller::DelegatingTurn)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_untargeted_cancel_cancels_a_turn_that_is_starting() {
    Box::pin(cancel_a_starting_turn(Canceller::Client)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupt_that_stops_nothing_fails() {
    let fixture = Fixture::new().await;
    let parent = fixture.coordinator().await;
    let child = fixture.delegate(parent, "done", "finished").await;
    fixture.wait_all(parent, &[child]).await;
    // The turn is settled a moment before the session is idle.
    wait_for("the child is idle", || async {
        let handle = fixture
            .state
            .session_runtimes
            .lock()
            .await
            .get(&child)
            .cloned();
        match handle {
            Some(handle) => !handle.phase.lock().await.has_active_work(),
            None => true,
        }
    })
    .await;
    assert_eq!(
        fixture
            .failure(
                parent,
                contract::OP_INTERRUPT.as_str(),
                serde_json::json!({"session_id": child}),
            )
            .await,
        "native_delegation_not_running"
    );
    fixture.state.request_shutdown();
}
