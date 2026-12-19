//! Context unit tests: keys, claims, recorded values, documents and joins.

use std::collections::BTreeMap;

use bcode_workflow_models::{TaskId, Timestamp};

use super::*;
use crate::script::call::ScriptCall;

fn snapshot() -> Snapshot {
    Snapshot {
        input: json!({ "n": 1 }),
        params: Value::Null,
        limits: ScriptLimits::default(),
        now: Timestamp(42),
        memos: BTreeMap::new(),
        children: BTreeMap::new(),
        documents: BTreeMap::new(),
        kinds: BTreeSet::from(["test.echo".to_owned()]),
    }
}

fn sleep(ms: u64) -> SpawnRequest {
    SpawnRequest::new(ScriptCall::Sleep {
        duration_ms: Some(ms),
        until: None,
    })
}

#[test]
fn keys_are_ordinal_or_explicit() {
    let context = ScriptContext::new(snapshot());
    context.spawn(sleep(1)).expect("first");
    context.spawn(sleep(2).with_key("named")).expect("named");
    context.spawn(sleep(3)).expect("second");
    let scope = context.open_scope(None).expect("scope");
    context.enter_scope(&scope, 0);
    context.spawn(sleep(4)).expect("inner");
    context.leave_scope();
    let keys: Vec<String> = context
        .take()
        .spawned
        .into_iter()
        .map(|child| child.key)
        .collect();
    assert_eq!(keys, ["#0", "named", "#1", "#2[0]/#0"]);
}

#[test]
fn rejects_bad_and_duplicate_keys() {
    let context = ScriptContext::new(snapshot());
    for bad in ["", "#1", "a/b", "a[0]"] {
        let error = context.spawn(sleep(1).with_key(bad)).expect_err(bad);
        assert_eq!(error.code, "invalid_call");
    }
    context.spawn(sleep(1).with_key("x")).expect("first");
    let error = context.spawn(sleep(1).with_key("x")).expect_err("dup");
    assert_eq!(error.code, "duplicate_key");
    assert!(context.fatal().is_none());
}

#[test]
fn a_changed_request_under_a_claimed_key_is_fatal() {
    let mut snapshot = snapshot();
    let task = TaskId(7);
    snapshot.children.insert(task, None);
    snapshot.memos.insert(
        Execution::claim_name("#0"),
        Execution::claim(Some(task), &sleep(1).fingerprint()),
    );
    let context = ScriptContext::new(snapshot);
    let error = context.spawn(sleep(2)).expect_err("mismatch");
    assert_eq!(error.code, "script_call_mismatch");
    assert!(context.fatal().is_some());
    assert!(context.now(None).is_err());
}

#[test]
fn now_is_recorded_by_position() {
    let mut snapshot = snapshot();
    snapshot.memos.insert(format!("{NOW_MEMO}0"), json!(7));
    let context = ScriptContext::new(snapshot);
    assert_eq!(context.now(None).expect("now"), 7);
    assert_eq!(context.now(None).expect("now"), 42);
    let execution = context.take();
    assert_eq!(execution.memos, [(format!("{NOW_MEMO}1"), json!(42))]);
}

#[test]
fn now_after_a_parked_await_needs_a_key() {
    let parked = || {
        let context = ScriptContext::new(snapshot());
        let handle = context.spawn(sleep(1)).expect("spawn");
        assert!(matches!(
            context.await_handle(handle).expect("await"),
            Awaited::Pending
        ));
        context
    };
    let unkeyed = parked();
    let error = unkeyed.now(None).expect_err("refused");
    assert_eq!(error.code, "script_unkeyed_call");
    assert!(error.message.contains("wf.now({ key"), "{}", error.message);
    assert!(unkeyed.fatal().is_some());

    let keyed = parked();
    assert_eq!(keyed.now(Some("done")).expect("keyed"), 42);
    assert_eq!(keyed.now(Some("done")).expect("same key"), 42);
    let memos = keyed.take().memos;
    assert_eq!(memos.len(), 1, "{memos:?}");

    let mut later = snapshot();
    later.now = Timestamp(99);
    later.memos.extend(memos);
    let rerun = ScriptContext::new(later);
    let handle = rerun.spawn(sleep(1)).expect("spawn");
    let _ = rerun.await_handle(handle).expect("await");
    assert_eq!(
        rerun.now(Some("done")).expect("keyed"),
        42,
        "a rerun reads the recorded value whatever order the branches ran in"
    );
    assert_eq!(rerun.now(Some("other")).expect("new key"), 99);
}

#[test]
fn documents_read_their_writes() {
    let context = ScriptContext::new(snapshot());
    assert_eq!(context.document("state").expect("get"), None);
    context.set_document("state", json!(1)).expect("set");
    assert_eq!(context.document("state").expect("get"), Some(json!(1)));
    assert!(context.document("bcode.internal").is_err());
}

#[test]
fn any_records_its_winner_and_aborts_the_rest() {
    let mut snapshot = snapshot();
    let (first, second) = (TaskId(1), TaskId(2));
    snapshot.children.insert(first, None);
    snapshot
        .children
        .insert(second, Some(TaskOutcome::Completed { result: json!("b") }));
    for (key, task, ms) in [("#0", first, 1), ("#1", second, 2)] {
        snapshot.memos.insert(
            Execution::claim_name(key),
            Execution::claim(Some(task), &sleep(ms).fingerprint()),
        );
    }
    let context = ScriptContext::new(snapshot);
    let a = context.spawn(sleep(1)).expect("a");
    let b = context.spawn(sleep(2)).expect("b");
    let any = context.join(&[a, b], Join::Any).expect("join");
    assert_eq!(
        context.await_handle(any).expect("await"),
        Awaited::Ready(json!("b"))
    );
    let execution = context.take();
    assert!(execution.aborts.contains(&first));
    assert_eq!(execution.memos.len(), 1);
}

#[test]
fn pending_awaits_name_their_policy() {
    let context = ScriptContext::new(snapshot());
    let a = context.spawn(sleep(1)).expect("a");
    let b = context.spawn(sleep(2)).expect("b");
    let all = context.join(&[a, b], Join::All).expect("join");
    assert_eq!(context.await_handle(all).expect("await"), Awaited::Pending);
    let nested = context.join(&[all, a], Join::Any).expect("nested");
    assert_eq!(
        context.await_handle(nested).expect("await"),
        Awaited::Pending
    );
    let execution = context.take();
    assert_eq!(execution.awaits[0].policy, JoinPolicy::FailFast);
    assert_eq!(execution.awaits[0].targets.len(), 2);
    assert_eq!(execution.awaits[1].policy, JoinPolicy::Any);
}
