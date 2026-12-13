//! Scenarios that run scripts in an engine.

use std::sync::Arc;
use std::time::Duration;

use bcode_workflow_models::{
    ClusterKind, Format, NodeStatus, SignalKey, Submission, TaskOutcome, TaskState,
};
use serde_json::{Value, json};

use super::harness::{Harness, assert_unique};
use super::{CHILD_WORKFLOW, Fixtures, START, Scenario, TTL, test_limits};
use crate::Clock;
use crate::hash::definition_ref;
use crate::representation;
use crate::script::{ScriptKind, ScriptLimits};
use crate::testing::{Backend, CrashMode, CrashStorage};

const CRASH_BUDGETS: i64 = 200;

/// [`Scenario::Sequential`]: each await suspends and reruns; no child is created twice.
///
/// # Panics
///
/// * When the runtime does not conform.
pub async fn sequential(fixtures: &dyn Fixtures, backend: Backend) {
    let harness = Harness::new(fixtures, backend, test_limits()).await;
    let Some(run) = harness.submit(Scenario::Sequential, Value::Null).await else {
        return;
    };
    harness.settle().await;
    assert_eq!(harness.result(&run).await, json!([1, 2]));
    assert_eq!(harness.child_keys(&run).await, ["main/#0", "main/#1"]);
}

/// [`Scenario::FanOutAll`]: children run in parallel under one fail-fast wait, survive a
/// restart, and the script resumes once, after all have settled.
///
/// # Panics
///
/// * When the runtime does not conform.
pub async fn fan_out_all(fixtures: &dyn Fixtures, backend: Backend) {
    let mut harness = Harness::new(fixtures, backend, test_limits()).await;
    let Some(run) = harness.submit(Scenario::FanOutAll, Value::Null).await else {
        return;
    };
    harness.settle().await;
    let script = harness.script_task(&run).await;
    match &script.state {
        TaskState::Waiting { on, policy, .. } => {
            assert_eq!(on.len(), 3);
            assert_eq!(*policy, bcode_workflow_models::JoinPolicy::FailFast);
        }
        other => panic!("not waiting: {other:?}"),
    }
    harness.restart().await;
    for (name, value) in [("c", "C"), ("a", "A")] {
        harness.open(&run, name, json!(value)).await;
        harness.settle().await;
        harness.assert_waiting(&run).await;
    }
    harness.open(&run, "b", json!("B")).await;
    harness.settle().await;
    assert_eq!(harness.result(&run).await, json!(["A", "B", "C"]));
    assert_eq!(
        harness.child_keys(&run).await,
        ["main/#0", "main/#1", "main/#2"]
    );
}

/// [`Scenario::FanOutAll`] with the engine killed at every write: the survivor reattaches to
/// the children by key, creating none twice.
///
/// # Panics
///
/// * When the runtime does not conform.
pub async fn crash_reattaches(fixtures: &dyn Fixtures, backend: Backend) {
    let mut crashes = 0;
    for budget in 1..=CRASH_BUDGETS {
        let mut outlasted = 0;
        for mode in [CrashMode::BeforeStore, CrashMode::AfterStore] {
            let mut harness = Harness::new(fixtures, backend, test_limits()).await;
            let Some(workflow) = harness.workflow(Scenario::FanOutAll) else {
                return;
            };
            let crashing = Arc::new(CrashStorage::new(
                Arc::clone(&harness.store.storage),
                budget,
                mode,
            ));
            {
                let doomed = Harness::build(
                    fixtures,
                    harness.limits,
                    crashing.clone(),
                    &harness.clock,
                    "doomed",
                );
                let submission =
                    Submission::new(workflow.clone(), Value::Null).with_idempotency_key("scenario");
                if doomed.submit(submission).await.is_ok() {
                    let _ = doomed.run_until_idle().await;
                }
            }
            if !crashing.crashed() {
                outlasted += 1;
                continue;
            }
            crashes += 1;
            harness.store = harness.store.reopen().await;
            harness.clock.advance(TTL + 1);
            harness.engine = Harness::build(
                fixtures,
                harness.limits,
                Arc::clone(&harness.store.storage),
                &harness.clock,
                "survivor",
            );
            let run = harness
                .engine
                .submit(Submission::new(workflow, Value::Null).with_idempotency_key("scenario"))
                .await
                .expect("resubmit")
                .run
                .id;
            harness.settle().await;
            for (name, value) in [("a", "A"), ("b", "B"), ("c", "C")] {
                harness.open(&run, name, json!(value)).await;
                harness.settle().await;
            }
            assert_eq!(
                harness.result(&run).await,
                json!(["A", "B", "C"]),
                "budget {budget} {mode:?}"
            );
            let keys = harness.child_keys(&run).await;
            assert_unique(&keys);
            assert_eq!(
                keys,
                ["main/#0", "main/#1", "main/#2"],
                "budget {budget} {mode:?}"
            );
        }
        if outlasted == 2 {
            assert!(crashes > 0, "the scenario never crashed");
            return;
        }
    }
    panic!("the scenario outlasted {CRASH_BUDGETS} writes");
}

/// [`Scenario::AllFailsFast`]: the first failure aborts the rest and is thrown to the script.
///
/// # Panics
///
/// * When the runtime does not conform.
pub async fn all_fails_fast(fixtures: &dyn Fixtures, backend: Backend) {
    let harness = Harness::new(fixtures, backend, test_limits()).await;
    let Some(run) = harness.submit(Scenario::AllFailsFast, Value::Null).await else {
        return;
    };
    harness.settle().await;
    assert_eq!(harness.result(&run).await, json!("boom"));
    let slow = harness.gate(&run, "slow").await;
    assert!(
        matches!(slow.terminal_outcome(), Some(TaskOutcome::Aborted { .. })),
        "the sibling should be aborted: {:?}",
        slow.state
    );
}

/// [`Scenario::Any`]: the first completion wins and the rest are aborted.
///
/// # Panics
///
/// * When the runtime does not conform.
pub async fn any(fixtures: &dyn Fixtures, backend: Backend) {
    let harness = Harness::new(fixtures, backend, test_limits()).await;
    let Some(run) = harness.submit(Scenario::Any, Value::Null).await else {
        return;
    };
    harness.settle().await;
    harness.open(&run, "b", json!("B")).await;
    harness.settle().await;
    assert_eq!(harness.result(&run).await, json!("B"));
    let loser = harness.gate(&run, "a").await;
    assert!(
        matches!(loser.terminal_outcome(), Some(TaskOutcome::Aborted { .. })),
        "the loser should be aborted: {:?}",
        loser.state
    );
}

/// [`Scenario::AllSettled`]: every outcome, in order.
///
/// # Panics
///
/// * When the runtime does not conform.
pub async fn all_settled(fixtures: &dyn Fixtures, backend: Backend) {
    let harness = Harness::new(fixtures, backend, test_limits()).await;
    let Some(run) = harness.submit(Scenario::AllSettled, Value::Null).await else {
        return;
    };
    harness.settle().await;
    let result = harness.result(&run).await;
    assert_eq!(result[0], json!({ "status": "completed", "value": 1 }));
    assert_eq!(result[1]["status"], json!("failed"));
    assert_eq!(result[1]["error"]["code"], json!("boom"));
}

/// [`Scenario::Keys`]: ordinal and explicit keys.
///
/// # Panics
///
/// * When the runtime does not conform.
pub async fn keys(fixtures: &dyn Fixtures, backend: Backend) {
    let harness = Harness::new(fixtures, backend, test_limits()).await;
    let Some(run) = harness.submit(Scenario::Keys, Value::Null).await else {
        return;
    };
    harness.settle().await;
    assert_eq!(harness.result(&run).await, json!("ok"));
    assert_eq!(
        harness.child_keys(&run).await,
        ["main/#0", "main/#1", "main/named"]
    );
}

/// [`Scenario::Reordered`]: a rerun whose ordinal calls changed fails with a diagnostic
/// instead of attaching to the wrong child.
///
/// # Panics
///
/// * When the runtime does not conform.
pub async fn reordered_fails(fixtures: &dyn Fixtures, backend: Backend) {
    let harness = Harness::new(fixtures, backend, test_limits()).await;
    let Some(run) = harness.submit(Scenario::Reordered, Value::Null).await else {
        return;
    };
    harness.settle().await;
    harness.assert_waiting(&run).await;
    harness.open(&run, "g", json!("G")).await;
    harness.settle().await;
    let error = harness.failure(&run).await;
    assert_eq!(error.code, "script_call_mismatch", "{error:?}");
    assert!(error.message.contains("#0"), "{}", error.message);
    assert_eq!(harness.child_keys(&run).await, ["main/#0"]);
}

/// [`Scenario::ReorderedExplicit`]: explicitly keyed calls reattach in any order.
///
/// # Panics
///
/// * When the runtime does not conform.
pub async fn reordered_explicit(fixtures: &dyn Fixtures, backend: Backend) {
    let harness = Harness::new(fixtures, backend, test_limits()).await;
    let Some(run) = harness
        .submit(Scenario::ReorderedExplicit, Value::Null)
        .await
    else {
        return;
    };
    harness.settle().await;
    harness.open(&run, "g", json!("G")).await;
    harness.settle().await;
    assert_eq!(harness.result(&run).await, json!(["e", "G"]));
    assert_eq!(harness.child_keys(&run).await, ["main/echo", "main/gate"]);
}

/// [`Scenario::WaitAndSleep`]: a signal wait and a timer, each across a restart.
///
/// # Panics
///
/// * When the runtime does not conform.
pub async fn wait_and_sleep(fixtures: &dyn Fixtures, backend: Backend) {
    let mut harness = Harness::new(fixtures, backend, test_limits()).await;
    let Some(run) = harness.submit(Scenario::WaitAndSleep, Value::Null).await else {
        return;
    };
    harness.settle().await;
    harness.assert_waiting(&run).await;
    harness.restart().await;
    let delivery = harness
        .engine
        .signal_step(
            &run,
            "main/approve",
            SignalKey::new("approval", "approve"),
            json!("yes"),
        )
        .await
        .expect("signal");
    assert!(
        !matches!(delivery, bcode_workflow_models::SignalDelivery::NotFound),
        "{delivery:?}"
    );
    harness.settle().await;
    harness.assert_waiting(&run).await;
    let signalled = harness.clock.now();
    harness.restart().await;
    harness.clock.advance(4_999);
    harness.settle().await;
    harness.assert_waiting(&run).await;
    harness.restart().await;
    harness.clock.advance(1);
    harness.settle().await;
    let result = harness.result(&run).await;
    assert_eq!(result["v"], json!("yes"));
    assert_eq!(
        result["slept"],
        json!(signalled.plus_millis(5_000).millis())
    );
}

/// [`Scenario::Context`]: input, parameters, the recorded clock, documents and the log.
///
/// # Panics
///
/// * When the runtime does not conform.
pub async fn context(fixtures: &dyn Fixtures, backend: Backend) {
    let harness = Harness::new(fixtures, backend, test_limits()).await;
    let Some(run) = harness.submit(Scenario::Context, json!({ "n": 3 })).await else {
        return;
    };
    harness.settle().await;
    let result = harness.result(&run).await;
    assert_eq!(result["input"], json!({ "n": 3 }));
    assert_eq!(
        result.get("params").cloned().unwrap_or(Value::Null),
        Value::Null
    );
    assert_eq!(result["now"], json!(START.millis()));
    assert_eq!(result["doc"], json!({ "n": 3 }));
    let reader = harness.engine.reader();
    let note = reader
        .document(&run, &bcode_workflow_models::DocumentId::new("note"))
        .await
        .expect("read")
        .expect("the note document");
    assert_eq!(note.value, json!({ "n": 3 }));
    let script = harness.script_task(&run).await;
    let log = reader
        .document(&run, &ScriptKind::log_document(script.id))
        .await
        .expect("read")
        .expect("the log document");
    assert_eq!(log.value["lines"][0]["message"], json!("hello"));
}

/// [`Scenario::MapFunction`]: a function mapped over a list, each element in its own scope.
///
/// # Panics
///
/// * When the runtime does not conform.
pub async fn map_function(fixtures: &dyn Fixtures, backend: Backend) {
    let harness = Harness::new(fixtures, backend, test_limits()).await;
    let Some(run) = harness.submit(Scenario::MapFunction, Value::Null).await else {
        return;
    };
    harness.settle().await;
    assert_eq!(harness.result(&run).await, json!([10, 20, 30]));
    assert_eq!(
        harness.child_keys(&run).await,
        ["main/#0[0]/#0", "main/#0[1]/#0", "main/#0[2]/#0"]
    );
}

/// [`Scenario::MapSpec`]: a durable `map` task over a definition body.
///
/// # Panics
///
/// * When the runtime does not conform.
pub async fn map_spec(fixtures: &dyn Fixtures, backend: Backend) {
    let harness = Harness::new(fixtures, backend, test_limits()).await;
    let Some(run) = harness.submit(Scenario::MapSpec, Value::Null).await else {
        return;
    };
    harness.settle().await;
    assert_eq!(harness.result(&run).await, json!([1, 2]));
    assert_eq!(harness.child_keys(&run).await, ["main/#0"]);
    let graph = harness.engine.inspect(&run).await.expect("inspect").graph;
    assert!(
        graph
            .clusters
            .iter()
            .any(|cluster| cluster.kind == ClusterKind::Map && cluster.members.len() == 2),
        "{:#?}",
        graph.clusters
    );
}

/// [`Scenario::Call`]: a child run of a pinned definition.
///
/// # Panics
///
/// * When the runtime does not conform.
pub async fn call(fixtures: &dyn Fixtures, backend: Backend) {
    let harness = Harness::new(fixtures, backend, test_limits()).await;
    let child = representation::parse(
        "name = \"conformance-child\"\noutput_from = \"steps.double.output\"\n\n[[steps]]\nkey = \
         \"double\"\nkind = \"conformance.echo\"\ninput = \"input * 2\"\n",
        Format::Toml,
    )
    .expect("child definition")
    .workflow;
    assert_eq!(child.name, CHILD_WORKFLOW);
    harness
        .store
        .storage
        .pin_definition(&definition_ref(&child).expect("hash"), &child, START)
        .await
        .expect("pin");
    let Some(run) = harness.submit(Scenario::Call, Value::Null).await else {
        return;
    };
    harness.settle().await;
    assert_eq!(harness.result(&run).await, json!(10));
}

/// [`Scenario::ConcurrentBranches`] with keys: the branches finish in the opposite order to
/// the one they started in, and each reattaches to its own children.
///
/// # Panics
///
/// * When the runtime does not conform.
pub async fn concurrent_keyed(fixtures: &dyn Fixtures, backend: Backend) {
    let harness = Harness::new(fixtures, backend, test_limits()).await;
    let Some(run) = harness
        .submit(Scenario::ConcurrentBranches, json!({ "keyed": true }))
        .await
    else {
        return;
    };
    harness.settle().await;
    let mut opened_at = Vec::new();
    for (gate, value) in [("g2", "two"), ("g1", "one")] {
        harness.clock.advance(1_000);
        opened_at.push(harness.clock.now().millis());
        harness.open(&run, gate, json!(value)).await;
        harness.settle().await;
    }
    // Each branch keeps the time it read after its own gate opened, although the second
    // rerun reaches both reads in a different order than the first.
    assert_eq!(
        harness.result(&run).await,
        json!([
            { "value": "one", "at": opened_at[1] },
            { "value": "two", "at": opened_at[0] },
        ])
    );
    assert_eq!(
        harness.child_keys(&run).await,
        ["main/#0", "main/#1", "main/echo1", "main/echo2"]
    );
}

/// [`Scenario::ConcurrentBranches`] without keys fails, asking for keys.
///
/// Once one branch is parked on unfinished children, an unkeyed call from another fails the
/// script instead of taking an ordinal that a later rerun could give to the parked branch.
///
/// # Panics
///
/// * When the runtime does not conform.
pub async fn concurrent_unkeyed(fixtures: &dyn Fixtures, backend: Backend) {
    let harness = Harness::new(fixtures, backend, test_limits()).await;
    let Some(run) = harness
        .submit(Scenario::ConcurrentBranches, json!({ "keyed": false }))
        .await
    else {
        return;
    };
    harness.settle().await;
    harness.assert_waiting(&run).await;
    harness.open(&run, "g2", json!("two")).await;
    harness.settle().await;
    let error = harness.failure(&run).await;
    assert_eq!(error.code, "script_unkeyed_call");
    assert!(error.message.contains("key"), "{}", error.message);
}

/// [`Scenario::Outline`] run: the live graph starts from the declared children, and those the
/// script never created are skipped once it has finished.
///
/// # Panics
///
/// * When the runtime does not conform.
pub async fn outline_in_live_graph(fixtures: &dyn Fixtures, backend: Backend) {
    let harness = Harness::new(fixtures, backend, test_limits()).await;
    let Some(run) = harness.submit(Scenario::Outline, Value::Null).await else {
        return;
    };
    let statuses = |graph: &bcode_workflow_models::RunGraph| -> Vec<(String, NodeStatus)> {
        graph
            .nodes
            .iter()
            .map(|node| (node.step_key.to_string(), node.status))
            .collect()
    };
    let admitted = harness.engine.inspect(&run).await.expect("inspect").graph;
    assert_eq!(
        statuses(&admitted),
        [
            ("main".to_owned(), NodeStatus::Planned),
            ("main/lint".to_owned(), NodeStatus::Planned),
            ("main/approve".to_owned(), NodeStatus::Planned),
        ]
    );
    harness.settle().await;
    let finished = harness.engine.inspect(&run).await.expect("inspect").graph;
    assert_eq!(
        statuses(&finished),
        [
            ("main".to_owned(), NodeStatus::Completed),
            ("main/lint".to_owned(), NodeStatus::Skipped),
            ("main/approve".to_owned(), NodeStatus::Skipped),
        ]
    );
    assert_eq!(finished.clusters[0].kind, ClusterKind::Script);
}

/// [`Scenario::RerunLimit`]: a script that suspends more often than allowed fails.
///
/// # Panics
///
/// * When the runtime does not conform.
pub async fn rerun_limit(fixtures: &dyn Fixtures, backend: Backend) {
    let limits = ScriptLimits {
        max_executions: 2,
        ..test_limits()
    };
    let harness = Harness::new(fixtures, backend, limits).await;
    let Some(run) = harness.submit(Scenario::RerunLimit, Value::Null).await else {
        return;
    };
    harness.settle().await;
    assert_eq!(harness.failure(&run).await.code, "script_rerun_limit");
}

/// [`Scenario::Thrown`]: an uncaught error fails the task with its message.
///
/// # Panics
///
/// * When the runtime does not conform.
pub async fn thrown(fixtures: &dyn Fixtures, backend: Backend) {
    let harness = Harness::new(fixtures, backend, test_limits()).await;
    let Some(run) = harness.submit(Scenario::Thrown, Value::Null).await else {
        return;
    };
    harness.settle().await;
    let error = harness.failure(&run).await;
    assert_eq!(error.code, "script_error");
    assert!(error.message.contains("nope"), "{}", error.message);
}

/// [`Scenario::TimeLimit`]: a runaway execution is stopped and fails terminally.
///
/// # Panics
///
/// * When the runtime does not conform.
pub async fn time_limit(fixtures: &dyn Fixtures, backend: Backend) {
    let limits = ScriptLimits {
        max_execution: Duration::from_millis(200),
        ..test_limits()
    };
    let harness = Harness::new(fixtures, backend, limits).await;
    let Some(run) = harness.submit(Scenario::TimeLimit, Value::Null).await else {
        return;
    };
    harness.settle().await;
    assert_eq!(harness.failure(&run).await.code, "script_time_limit");
}

/// [`Scenario::MemoryLimit`]: an execution that allocates past its limit fails terminally.
///
/// # Panics
///
/// * When the runtime does not conform.
pub async fn memory_limit(fixtures: &dyn Fixtures, backend: Backend) {
    let limits = ScriptLimits {
        max_memory_bytes: 8 * 1024 * 1024,
        ..test_limits()
    };
    let harness = Harness::new(fixtures, backend, limits).await;
    let Some(run) = harness.submit(Scenario::MemoryLimit, Value::Null).await else {
        return;
    };
    harness.settle().await;
    assert_eq!(harness.failure(&run).await.code, "script_memory_limit");
}

/// [`Scenario::SwallowedTimeLimit`]: catching the time limit's error does not let the script
/// go on; it fails with the time limit, not with its own result.
///
/// # Panics
///
/// * When the runtime does not conform.
pub async fn swallowed_time_limit(fixtures: &dyn Fixtures, backend: Backend) {
    let limits = ScriptLimits {
        max_execution: Duration::from_millis(200),
        ..test_limits()
    };
    let harness = Harness::new(fixtures, backend, limits).await;
    let Some(run) = harness
        .submit(Scenario::SwallowedTimeLimit, Value::Null)
        .await
    else {
        return;
    };
    harness.settle().await;
    assert_eq!(harness.failure(&run).await.code, "script_time_limit");
}

/// [`Scenario::SwallowedMemoryLimit`]: catching an allocation failure does not let the script
/// go on; it fails with the memory limit, not with its own result.
///
/// # Panics
///
/// * When the runtime does not conform.
pub async fn swallowed_memory_limit(fixtures: &dyn Fixtures, backend: Backend) {
    let limits = ScriptLimits {
        max_memory_bytes: 8 * 1024 * 1024,
        ..test_limits()
    };
    let harness = Harness::new(fixtures, backend, limits).await;
    let Some(run) = harness
        .submit(Scenario::SwallowedMemoryLimit, Value::Null)
        .await
    else {
        return;
    };
    harness.settle().await;
    assert_eq!(harness.failure(&run).await.code, "script_memory_limit");
}

/// [`Scenario::ImitatedLimit`]: an error that merely reads like a limit error is an ordinary
/// script error; only the runtime's own enforcement reports a limit.
///
/// # Panics
///
/// * When the runtime does not conform.
pub async fn imitated_limit(fixtures: &dyn Fixtures, backend: Backend) {
    let harness = Harness::new(fixtures, backend, test_limits()).await;
    let Some(run) = harness.submit(Scenario::ImitatedLimit, Value::Null).await else {
        return;
    };
    harness.settle().await;
    let error = harness.failure(&run).await;
    assert_eq!(error.code, "script_error");
    assert!(error.message.contains("imitated"), "{}", error.message);
}

/// [`Scenario::Sandbox`]: nothing outside `wf` and pure functions is reachable.
///
/// # Panics
///
/// * When the runtime does not conform.
pub async fn sandbox(fixtures: &dyn Fixtures, backend: Backend) {
    let harness = Harness::new(fixtures, backend, test_limits()).await;
    let Some(run) = harness.submit(Scenario::Sandbox, Value::Null).await else {
        return;
    };
    harness.settle().await;
    assert_eq!(harness.result(&run).await, json!(""), "sandbox escapes");
}

/// [`Scenario::Stalled`]: awaiting something that is not a `wf` handle fails clearly.
///
/// # Panics
///
/// * When the runtime does not conform.
pub async fn stalled(fixtures: &dyn Fixtures, backend: Backend) {
    let harness = Harness::new(fixtures, backend, test_limits()).await;
    let Some(run) = harness.submit(Scenario::Stalled, Value::Null).await else {
        return;
    };
    harness.settle().await;
    assert_eq!(harness.failure(&run).await.code, "script_stalled");
}
