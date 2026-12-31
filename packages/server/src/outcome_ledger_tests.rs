//! The outcome ledger through the host delegation operation, with the queue fixture.

use super::*;
use crate::delegation_queue_tests::{Fixture, limits, task};
use bcode_plugin_sdk::settled_turn::HostRequest;
use bcode_session_models::native_delegation_bpdl::native_delegation as native_delegation_contract;
use bcode_session_models::outcome_ledger::{
    MAX_LEDGER_EVIDENCE, MAX_LEDGER_ITEMS, NativeLedgerResponse, OutcomeState,
};

async fn ledger(
    fixture: &Fixture,
    session: SessionId,
    changes: serde_json::Value,
) -> NativeLedgerResponse {
    fixture
        .call(
            session,
            native_delegation_contract::OP_LEDGER.as_str(),
            serde_json::json!({ "changes": changes }),
        )
        .await
}

async fn refused(fixture: &Fixture, session: SessionId, changes: serde_json::Value) -> String {
    fixture
        .failure(
            session,
            native_delegation_contract::OP_LEDGER.as_str(),
            serde_json::json!({ "changes": changes }),
        )
        .await
}

fn state_of(response: &NativeLedgerResponse, id: &str) -> OutcomeState {
    response
        .items
        .iter()
        .find(|item| item.id == id)
        .unwrap_or_else(|| panic!("no item {id}"))
        .state
}

/// Conflicting adds, blocked without a reason, and requests with a failing change are refused,
/// and a refused request applies none of its changes.
async fn assert_conflicts_and_invalid_changes_apply_nothing(fixture: &Fixture, session: SessionId) {
    assert_eq!(
        refused(
            fixture,
            session,
            serde_json::json!([{"action":"add","id":"login","text":"Something else"}]),
        )
        .await,
        "native_delegation_conflict"
    );
    // Blocked needs a reason; a failing change applies nothing from its request.
    assert_eq!(
        refused(
            fixture,
            session,
            serde_json::json!([{"action":"update","id":"docs","state":"blocked"}]),
        )
        .await,
        "native_delegation_invalid_request"
    );
    assert_eq!(
        refused(
            fixture,
            session,
            serde_json::json!([
                {"action":"update","id":"login","state":"in_progress"},
                {"action":"update","id":"missing","state":"delivered"},
            ]),
        )
        .await,
        "native_delegation_invalid_request"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ledger_items_are_recorded_updated_bounded_and_durable() {
    let fixture = Fixture::new().await;
    let session = fixture
        .state
        .sessions
        .create_session(Some("coordinator".into()), std::env::current_dir().unwrap())
        .await
        .unwrap()
        .id;
    // Reading a session without a ledger writes nothing.
    let empty = ledger(&fixture, session, serde_json::json!([])).await;
    assert_eq!(empty.items.len(), 0);
    assert!(
        outcome_ledger::load(&fixture.state, session)
            .await
            .unwrap()
            .is_none()
    );

    let added = ledger(
        &fixture,
        session,
        serde_json::json!([
            {"action":"add","id":"login","text":"Users can log in"},
            {"action":"add","id":"docs","text":"Document the login flow"},
        ]),
    )
    .await;
    assert_eq!(added.counts.not_started, 2);
    // An identical retry changes nothing; other text under the same id conflicts.
    let retried = ledger(
        &fixture,
        session,
        serde_json::json!([{"action":"add","id":"login","text":"Users can log in"}]),
    )
    .await;
    assert_eq!(retried.items.len(), 2);
    assert_conflicts_and_invalid_changes_apply_nothing(&fixture, session).await;
    let unchanged = ledger(&fixture, session, serde_json::json!([])).await;
    assert_eq!(state_of(&unchanged, "login"), OutcomeState::NotStarted);

    let evidence: Vec<String> = (0..MAX_LEDGER_EVIDENCE + 2)
        .map(|index| format!("check {index} passed"))
        .collect();
    let updated = ledger(
        &fixture,
        session,
        serde_json::json!([
            {"action":"update","id":"login","state":"delivered","evidence": evidence[..MAX_LEDGER_EVIDENCE]},
            {"action":"update","id":"login","evidence": evidence[MAX_LEDGER_EVIDENCE..]},
            {"action":"update","id":"docs","state":"blocked","reason":"waiting for the API owner"},
        ]),
    )
    .await;
    let login = updated
        .items
        .iter()
        .find(|item| item.id == "login")
        .unwrap();
    assert_eq!(login.state, OutcomeState::Delivered);
    // The oldest evidence is dropped first.
    assert_eq!(login.evidence, evidence[2..].to_vec());
    let docs = updated.items.iter().find(|item| item.id == "docs").unwrap();
    assert_eq!(docs.reason.as_deref(), Some("waiting for the API owner"));
    // Leaving blocked drops the reason.
    let resumed = ledger(
        &fixture,
        session,
        serde_json::json!([{"action":"update","id":"docs","state":"in_progress"}]),
    )
    .await;
    assert!(resumed.items.iter().all(|item| item.reason.is_none()));

    // The ledger is the latest canonical ledger event.
    let stored = outcome_ledger::load(&fixture.state, session)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.items.len(), 2);
    assert_eq!(
        stored.item("login").unwrap().evidence,
        evidence[2..].to_vec()
    );
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_new_or_changed_blockers_need_verification() {
    use serde_json::json;
    let fixture = Fixture::new().await;
    let session = fixture.root_session;
    let add = json!([{"action":"add","id":"docs","text":"Publish","state":"blocked","reason":"needs approval"}]);
    let block =
        json!([{"action":"update","id":"docs","state":"blocked","reason":"needs credentials"}]);
    let reopen = json!([{"action":"update","id":"docs","state":"in_progress"}]);
    for (changes, verify) in [
        (add, true),
        (json!([]), false),
        (block.clone(), true),
        (block.clone(), false),
        (
            json!([{"action":"update","id":"docs","text":"Publish docs"}]),
            false,
        ),
        (reopen, false),
        (block, true),
    ] {
        let result = ledger(&fixture, session, changes).await;
        if verify {
            assert_eq!(result.verify_blockers, ["docs"]);
        } else {
            assert_eq!(result.verify_blockers, Vec::<String>::new());
        }
    }
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ledgers_hold_a_bounded_number_of_items() {
    let fixture = Fixture::new().await;
    let session = fixture.root_session;
    // The ledger holds a bounded number of items.
    let fill: Vec<serde_json::Value> = (0..MAX_LEDGER_ITEMS)
        .map(|index| serde_json::json!({"action":"add","id":format!("i{index}"),"text":"more"}))
        .collect();
    for chunk in fill.chunks(32) {
        ledger(&fixture, session, serde_json::json!(chunk)).await;
    }
    assert_eq!(
        refused(
            &fixture,
            session,
            serde_json::json!([{"action":"add","id":"overflow","text":"one too many"}]),
        )
        .await,
        "native_delegation_ledger_full"
    );
    let removed = ledger(
        &fixture,
        session,
        serde_json::json!([{"action":"remove","id":"i0"}, {"action":"remove","id":"i0"}]),
    )
    .await;
    assert_eq!(removed.items.len(), MAX_LEDGER_ITEMS - 1);
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ledger_items_link_queue_tasks_and_delegated_children() {
    let fixture = Fixture::new().await;
    let parent = fixture.coordinator().await;
    // A paused queue keeps the tasks queued.
    fixture
        .dispatch(
            parent,
            serde_json::json!({"paused": true, "limits": limits()}),
        )
        .await;
    let mut referenced = task("echo-all a", "lane-a", 0, &[]);
    referenced.ledger_refs = vec!["login".into()];
    let queued = fixture
        .enqueue(
            parent,
            vec![referenced, task("echo-all b", "lane-b", 0, &[])],
        )
        .await;
    let lane_b = crate::delegation_queue_tests::task_id(&queued, "lane-b");
    ledger(
        &fixture,
        parent,
        serde_json::json!([{"action":"add","id":"login","text":"Users can log in"}]),
    )
    .await;
    let linked = ledger(
        &fixture,
        parent,
        serde_json::json!([{"action":"link","id":"login","tasks":["lane-b","no-such-task"]}]),
    )
    .await;
    let login = &linked.items[0];
    // A reference given at enqueue time and one linked here both show.
    let keys: Vec<_> = login
        .tasks
        .iter()
        .filter_map(|task| task.key.clone())
        .collect();
    assert_eq!(keys, vec!["lane-a".to_owned(), "lane-b".to_owned()]);
    assert_eq!(linked.skipped.len(), 1);
    assert_eq!(linked.skipped[0].task, "no-such-task");
    let queue = fixture.queue(parent).await;
    let task_b = queue
        .tasks
        .iter()
        .find(|task| task.task_id == lane_b)
        .unwrap();
    assert_eq!(task_b.ledger_refs.last().map(String::as_str), Some("login"));

    // Only delegated children of the session may be linked.
    assert_eq!(
        refused(
            &fixture,
            parent,
            serde_json::json!([{"action":"link","id":"login","children":[fixture.root_session]}]),
        )
        .await,
        "native_delegation_invalid_request"
    );
    let child = fixture.delegate(parent, "child", "echo-all child").await;
    let with_child = ledger(
        &fixture,
        parent,
        serde_json::json!([{"action":"link","id":"login","children":[child]}]),
    )
    .await;
    assert_eq!(with_child.items[0].children, vec![child]);
    fixture.wait_all(parent, &[child]).await;

    // A review summary sees the ledger, the queued tasks and the paused queue.
    let review = outcome_ledger::review_summary(&fixture.state, parent)
        .await
        .unwrap();
    let summary = review.ledger.unwrap();
    assert_eq!(summary.counts.not_started, 1);
    assert_eq!(summary.actionable[0].id, "login");
    assert_eq!(review.queued_tasks, 2);
    assert!(review.queue_paused);
    drop(fixture);
}

#[tokio::test]
async fn review_summaries_omit_an_empty_ledger() {
    let fixture = Fixture::new().await;
    let review = outcome_ledger::review_summary(&fixture.state, fixture.root_session)
        .await
        .unwrap();
    assert!(review.ledger.is_none());
    assert_eq!(review.queued_tasks, 0);
    assert_eq!(review.running_children, 0);
    drop(fixture);
}

#[test]
fn review_requests_ask_for_orchestration_only_explicitly() {
    let session_id = SessionId::new();
    let request = |payload: serde_json::Value| bcode_plugin_sdk::settled_turn::ApplicationRequest {
        invocation_id: "gate".into(),
        request_id: "r".into(),
        route_id: None,
        interface_id: bcode_plugin_sdk::settled_turn::host_contract::INTERFACE_ID_STR.into(),
        operation: "review".into(),
        payload,
    };
    let read = |payload| {
        bcode_plugin_sdk::settled_turn::read_host_review_request(&request(payload))
            .unwrap()
            .unwrap()
    };
    // A request that does not ask reads as not asking.
    assert_eq!(
        read(serde_json::json!({"request": {"session_id": session_id, "turn_id": "turn"}})),
        HostRequest::Review {
            session_id,
            turn_id: "turn".into(),
            orchestration: false,
        }
    );
    assert!(matches!(
        read(serde_json::json!({"request": {
            "session_id": session_id, "turn_id": "turn", "orchestration": true,
        }})),
        HostRequest::Review {
            orchestration: true,
            ..
        }
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delegated_workers_are_told_the_ledger_belongs_to_their_coordinator() {
    let fixture = Fixture::new().await;
    // The coordinator is a delegated child of the root session with no work of its own yet.
    let worker = fixture.coordinator().await;
    let recorded = ledger(
        &fixture,
        worker,
        serde_json::json!([{"action":"add","id":"lane","text":"Parser lane"}]),
    )
    .await;
    assert!(recorded.delegated_worker, "{recorded:?}");
    // The call still applies: a child may record outcomes just before it delegates.
    assert_eq!(state_of(&recorded, "lane"), OutcomeState::NotStarted);
    // Once it queues work of its own, it is a coordinator.
    fixture
        .dispatch(
            worker,
            serde_json::json!({"paused": true, "target_concurrency": 1, "limits": limits()}),
        )
        .await;
    fixture
        .enqueue(worker, vec![task("echo-all sub", "sub", 0, &[])])
        .await;
    assert!(
        !ledger(&fixture, worker, serde_json::json!([]))
            .await
            .delegated_worker
    );
    // A top-level session is never a worker.
    assert!(
        !ledger(
            &fixture,
            fixture.root_session,
            serde_json::json!([{"action":"add","id":"goal","text":"Ship it"}]),
        )
        .await
        .delegated_worker
    );
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lane_facts_name_actionable_items_no_lane_or_queued_task_covers() {
    use bcode_session_models::delegation::NativeSummariesResponse;
    let fixture = Fixture::new().await;
    let coordinator = fixture.coordinator().await;
    // A session with neither a queue nor a ledger has no lane facts.
    assert_eq!(
        outcome_ledger::lane_facts(&fixture.state, coordinator, coordinator).await,
        None
    );
    ledger(
        &fixture,
        coordinator,
        serde_json::json!([
            {"action":"add","id":"outcome-a","text":"Parser"},
            {"action":"add","id":"outcome-b","text":"Docs","state":"in_progress"},
            {"action":"add","id":"outcome-c","text":"Bench"},
            {"action":"add","id":"outcome-d","text":"Shipped"},
            {"action":"update","id":"outcome-d","state":"delivered","evidence":["released"]},
        ]),
    )
    .await;
    fixture
        .dispatch(
            coordinator,
            serde_json::json!({"paused": true, "target_concurrency": 4, "limits": limits()}),
        )
        .await;
    // The queued task names outcome-a in its ledger_refs, so outcome-a is covered.
    fixture
        .enqueue(coordinator, vec![task("echo-all a", "a", 0, &[])])
        .await;
    let facts = outcome_ledger::lane_facts(&fixture.state, coordinator, coordinator)
        .await
        .expect("lane facts");
    assert_eq!(facts.queued_tasks, 1);
    assert!(facts.queue_paused);
    assert_eq!(facts.target_concurrency, Some(4));
    assert_eq!(facts.actionable, 3);
    let ids = |facts: &bcode_session_models::delegation::NativeLaneFacts| {
        facts
            .uncovered_items
            .iter()
            .map(|item| item.id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&facts), ["outcome-b", "outcome-c"]);

    // With the queue drained, a wait answer reports every actionable item as uncovered.
    let _: serde_json::Value = fixture
        .call(
            coordinator,
            native_delegation_contract::OP_DEQUEUE.as_str(),
            serde_json::json!({"tasks": ["a"], "action": "cancel"}),
        )
        .await;
    let child = fixture.delegate(coordinator, "lane", "echo-all lane").await;
    let waited: NativeSummariesResponse = fixture
        .call(
            coordinator,
            native_delegation_contract::OP_WAIT.as_str(),
            serde_json::json!({"session_ids": [child], "until": "all", "timeout_ms": 60_000}),
        )
        .await;
    let lanes = waited.lanes.expect("wait answers carry lane facts");
    assert_eq!(lanes.queued_tasks, 0);
    assert_eq!(lanes.uncovered, 3);
    assert_eq!(ids(&lanes), ["outcome-a", "outcome-b", "outcome-c"]);
    drop(fixture);
}
