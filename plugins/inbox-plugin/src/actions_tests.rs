use super::*;
use crate::collect::collect;
use crate::test_support::{Call, FakeSource, permission, question, run};
use bcode_session_models::SessionId;
use serde_json::json;

async fn fixture() -> (FakeSource, InboxSnapshot) {
    let session = SessionId::new();
    let mut source = FakeSource::new();
    let mut once = permission("perm-x-1", session, "shell", &json!({ "command": "ls" }));
    once.can_remember_policy = false;
    source.permissions = vec![
        permission("perm-x-2", session, "shell", &json!({ "command": "make" })),
        once,
    ];
    source.questions = vec![question("ex-1", session, json!({ "question": "Which?" }))];
    source.runs = Some(vec![run(
        "run-1",
        Some(session),
        1,
        None,
        &[
            (4, "approval", "ship", "approval", None, None),
            (
                5,
                "details",
                "form",
                "input",
                None,
                Some(json!({ "type": "object" })),
            ),
        ],
    )]);
    let snapshot = collect(&source, None).await.unwrap();
    (source, snapshot)
}

#[tokio::test]
async fn permission_decisions_go_to_the_permission_owner() {
    let (source, snapshot) = fixture().await;
    let item = find_item(&snapshot, "perm:perm-x-2").unwrap();
    decide(&source, item, Decision::Approve { remember: true })
        .await
        .unwrap();
    decide(&source, item, Decision::Approve { remember: false })
        .await
        .unwrap();
    decide(&source, item, Decision::Deny).await.unwrap();
    assert_eq!(
        source.calls(),
        [
            Call::Permission {
                permission_id: "perm-x-2".into(),
                approved: true,
                remember: true,
            },
            Call::Permission {
                permission_id: "perm-x-2".into(),
                approved: true,
                remember: false,
            },
            Call::Permission {
                permission_id: "perm-x-2".into(),
                approved: false,
                remember: false,
            },
        ]
    );
}

#[tokio::test]
async fn remember_is_refused_when_the_policy_offers_nothing() {
    let (source, snapshot) = fixture().await;
    let item = find_item(&snapshot, "perm-x-1").unwrap();
    let error = decide(&source, item, Decision::Approve { remember: true })
        .await
        .unwrap_err();
    assert!(error.message().contains("approve it once"), "{error}");
    assert!(source.calls().is_empty(), "nothing reached the owner");
}

#[tokio::test]
async fn gate_decisions_signal_the_waiting_task() {
    let (source, snapshot) = fixture().await;
    let approval = find_item(&snapshot, "gate:run-1:4:approval/ship").unwrap();
    decide(&source, approval, Decision::Deny).await.unwrap();
    let input = find_item(&snapshot, "gate:run-1:5").unwrap();
    decide(&source, input, Decision::Answer(json!({ "name": "x" })))
        .await
        .unwrap();
    assert_eq!(
        source.calls(),
        [
            Call::Signal {
                target: SignalTarget {
                    run: RunId::new("run-1"),
                    task: TaskTarget::Task(TaskId(4)),
                    key: SignalKey::new("approval", "ship"),
                },
                value: approval_value(false),
            },
            Call::Signal {
                target: SignalTarget {
                    run: RunId::new("run-1"),
                    task: TaskTarget::Task(TaskId(5)),
                    key: SignalKey::new("details", "form"),
                },
                value: json!({ "name": "x" }),
            },
        ]
    );
}

#[tokio::test]
async fn decisions_that_do_not_apply_never_reach_a_source() {
    let (source, snapshot) = fixture().await;
    let question = find_item(&snapshot, "ask:ex-1").unwrap();
    let error = decide(&source, question, Decision::Approve { remember: false })
        .await
        .unwrap_err();
    assert!(
        error
            .message()
            .contains("bcode interaction respond ex-1 --payload"),
        "{error}"
    );
    let input = find_item(&snapshot, "gate:run-1:5").unwrap();
    let error = decide(&source, input, Decision::Approve { remember: false })
        .await
        .unwrap_err();
    assert!(error.message().contains("bcode inbox answer"), "{error}");
    let approval = find_item(&snapshot, "gate:run-1:4").unwrap();
    assert!(
        decide(&source, approval, Decision::Answer(json!(true)))
            .await
            .is_err()
    );
    assert_eq!(source.calls(), []);
}

#[tokio::test]
async fn items_resolved_elsewhere_are_reported_as_such() {
    let (mut source, snapshot) = fixture().await;
    source.permission_resolves = false;
    let item = find_item(&snapshot, "perm:perm-x-2").unwrap();
    let error = decide(&source, item, Decision::Deny).await.unwrap_err();
    assert!(error.message().contains("no longer waiting"), "{error}");
    source.delivery = Some(SignalDelivery::Closed);
    let gate = find_item(&snapshot, "gate:run-1:4").unwrap();
    let error = decide(&source, gate, Decision::Approve { remember: false })
        .await
        .unwrap_err();
    assert!(error.message().contains("no longer waiting"), "{error}");
    source.delivery = Some(SignalDelivery::Invalid);
    let input = find_item(&snapshot, "gate:run-1:5").unwrap();
    let error = decide(&source, input, Decision::Answer(json!("x")))
        .await
        .unwrap_err();
    assert!(error.message().contains("does not match"), "{error}");
}

#[tokio::test]
async fn ambiguous_or_unknown_ids_fail_closed() {
    let (_, snapshot) = fixture().await;
    let error = find_item(&snapshot, "perm:perm-x").unwrap_err();
    assert!(error.message().contains("matches 2 items"), "{error}");
    let error = find_item(&snapshot, "gate:").unwrap_err();
    assert!(error.message().contains("matches 2 items"), "{error}");
    let error = find_item(&snapshot, "perm-zzz").unwrap_err();
    assert!(error.message().contains("bcode inbox"), "{error}");
    assert!(find_item(&snapshot, "").is_err());
    assert_eq!(find_item(&snapshot, "ex-1").unwrap().id, "ask:ex-1");
}
