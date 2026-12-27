//! Cancelling whatever a session runs at the moments when that is hard to tell: a turn that is
//! starting, only just registered, or ending, and one that a daemon restart left behind.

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

/// Cancel a child's turn at `moment` while one message waits, send another message after the
/// cancellation, and let the turn go on.
async fn cancel_a_turn_at(moment: test_pause::Point, canceller: Canceller) {
    // The model of an ending turn is done, so its cancellation finds nothing to stop but the queue.
    let ending = moment == test_pause::Point::TurnEnd;
    let (prompt, expected) = if ending {
        ("first", ModelTurnOutcome::Completed)
    } else {
        ("echo-all first", ModelTurnOutcome::Cancelled)
    };
    let fixture = Fixture::new().await;
    let state = Arc::clone(&fixture.state);
    let parent = fixture.coordinator().await;
    // The turn would run until released, so only a cancellation ends it.
    let _held = HeldFakeTurns::hold(&state, parent).await;
    let first = request(prompt);
    let child = first.child_id;
    let (reached, resume) = test_pause::arm(moment, child);
    let _: NativeAdmissionResponse = fixture
        .call(
            parent,
            contract::OP_DELEGATE.as_str(),
            serde_json::to_value(first).unwrap(),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(30), reached)
        .await
        .expect("the turn gets there")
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

    wait_for("the first turn ends", || async {
        outcome(&state, child, prompt).await.is_some()
    })
    .await;
    assert_eq!(outcome(&state, child, prompt).await, Some(expected));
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
    Box::pin(cancel_a_turn_at(
        test_pause::Point::TurnStart,
        Canceller::Interrupt,
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_delegating_turn_cancels_a_child_whose_turn_is_starting() {
    Box::pin(cancel_a_turn_at(
        test_pause::Point::TurnStart,
        Canceller::DelegatingTurn,
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_untargeted_cancel_cancels_a_turn_that_is_starting() {
    Box::pin(cancel_a_turn_at(
        test_pause::Point::TurnStart,
        Canceller::Client,
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupt_clears_the_queue_of_a_child_whose_turn_is_ending() {
    Box::pin(cancel_a_turn_at(
        test_pause::Point::TurnEnd,
        Canceller::Interrupt,
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_untargeted_cancel_clears_the_queue_while_a_turn_is_ending() {
    Box::pin(cancel_a_turn_at(
        test_pause::Point::TurnEnd,
        Canceller::Client,
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_sent_after_the_interrupt_of_a_registered_turn_runs() {
    Box::pin(cancel_a_turn_at(
        test_pause::Point::TurnRegistered,
        Canceller::Interrupt,
    ))
    .await;
}

/// A message that is cancelled after it was selected to run leaves the session idle.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_selected_message_that_is_cancelled_leaves_the_session_idle() {
    let fixture = Fixture::new().await;
    let state = Arc::clone(&fixture.state);
    let parent = fixture.coordinator().await;
    let child = fixture.delegate(parent, "done", "finished").await;
    fixture.wait_all(parent, &[child]).await;
    let (reached, resume) = test_pause::arm(test_pause::Point::MessageSelected, child);
    send(&fixture, parent, child, "selected").await;
    tokio::time::timeout(Duration::from_secs(30), reached)
        .await
        .expect("the message is selected")
        .unwrap();
    let handle = live_runtime(&state, child).await.unwrap();
    let resumed = async {
        wait_for("the message is cancelled", || async {
            matches!(
                message(&state, child, "selected").await.status,
                SubmissionStatus::Cancelled { .. }
            )
        })
        .await;
        resume.send(()).unwrap();
    };
    Box::pin(async {
        tokio::join!(
            cancel(&fixture, parent, child, Canceller::Interrupt),
            resumed
        )
    })
    .await;
    // The actor answers once it reads its channel again, so it is past the message here.
    wait_for("the session is idle", || async {
        !handle.phase.lock().await.has_active_work()
    })
    .await;
    assert_eq!(outcome(&state, child, "selected").await, None);
    state.request_shutdown();
    drop(state);
    drop(fixture);
}

/// A runtime that cannot be reached is not reported as one that runs nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupt_that_cannot_reach_the_child_says_so() {
    let fixture = Fixture::new().await;
    let state = Arc::clone(&fixture.state);
    let parent = fixture.coordinator().await;
    let child = fixture.delegate(parent, "done", "finished").await;
    fixture.wait_all(parent, &[child]).await;
    wait_for("the runtime ends", || async {
        live_runtime(&state, child).await.is_none()
    })
    .await;
    let (followup_commands, _) = mpsc::channel(1);
    let (steering_commands, _) = mpsc::channel(1);
    let (cancel_commands, _) = mpsc::channel(1);
    state.session_runtimes.lock().await.insert(
        child,
        SessionRuntimeHandle {
            followup_commands,
            steering_commands,
            cancel_commands,
            queued_followups: Arc::new(ActivityCounter::new(0)),
            queued_steering: Arc::new(ActivityCounter::new(0)),
            phase: Arc::new(ActivityMutex::new(SessionRuntimePhase::ProviderActive)),
            current_turn: Arc::new(Mutex::new(Some(RuntimeCurrentTurn {
                interaction_route: None,
                kind: RuntimeOperationKind::ModelTurn,
                client_id: ClientId::new(),
                turn_id: "unreachable".into(),
                cancel_state: Arc::new(TurnCancelState::default()),
                model: None,
                agent_profile: None,
                execution: None,
                selection: None,
                admitted_account: None,
            }))),
        },
    );
    assert_eq!(
        fixture
            .failure(
                parent,
                contract::OP_INTERRUPT.as_str(),
                serde_json::json!({"session_id": child}),
            )
            .await,
        "native_delegation_interrupt_failed"
    );
    state.request_shutdown();
    drop(state);
    drop(fixture);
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
