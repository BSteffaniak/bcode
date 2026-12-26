//! Scheduling semantics: joins, aborts, holds, sleeps, signals, retries, admission and faults.

use bcode_workflow_models::{
    AdmissionLimits, AdmissionPolicy, CommitRecord, FailureClass, JoinPolicy, NodeStatus,
    RetryPolicy, RunStatus, SignalDelivery, SignalKey, Step, StepKind, TaskOutcome, TaskState,
    WaitStep, Workflow,
};
use serde_json::{Value, json};

use super::kinds::World;
use super::support::{
    Backend, START, Store, all_commits, config, engine, engine_with, plugin, result_of,
    root_outcome, run_record, status_of, submission, task_by_step, terminal_seqs,
};
use crate::ManualClock;
use crate::storage::OutputQuery;

fn setup() -> (ManualClock, World) {
    (ManualClock::new(START), World::default())
}

async fn pipeline_runs_steps_by_needs_and_records_outputs(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let workflow = Workflow::new(
        "pipe",
        vec![
            plugin("a", "echo", Value::Null).with_input("input.x + 1"),
            plugin("b", "echo", Value::Null)
                .with_needs(["a"])
                .with_input("steps.a.output * 10"),
            plugin("c", "echo", Value::Null)
                .with_needs(["a"])
                .with_when("false"),
            plugin("d", "echo", Value::Null).with_needs(["c"]),
        ],
    )
    .with_output_from("{'b': steps.b.output, 'c': steps.c.status, 'd': steps.d.status}");
    let run = engine
        .submit(submission(workflow, json!({ "x": 1 })))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("run");
    assert_eq!(
        result_of(&engine, &run).await,
        json!({ "b": 20, "c": "skipped", "d": "skipped" })
    );
    assert_eq!(status_of(&engine, &run).await, RunStatus::Completed);

    let outputs = engine
        .reader()
        .outputs(&OutputQuery {
            definition: "pipe".into(),
            ..OutputQuery::default()
        })
        .await
        .expect("outputs");
    let keys: Vec<&str> = outputs
        .iter()
        .map(|output| output.step_key.as_str())
        .collect();
    assert_eq!(keys, ["a", "b"]);
    let (a, b) = (&outputs[0], &outputs[1]);
    assert_eq!(a.value, json!(2));
    assert_eq!(b.value, json!(20));
    assert_eq!(b.upstream, vec![a.reference()]);
    assert_eq!(a.code_version.as_deref(), Some("test.echo@1"));

    let inspection = engine.inspect(&run).await.expect("inspect");
    let status = |key: &str| {
        inspection
            .graph
            .nodes
            .iter()
            .find(|node| node.step_key.as_str() == key)
            .map(|node| node.status)
    };
    assert_eq!(status("a"), Some(NodeStatus::Completed));
    assert_eq!(status("b"), Some(NodeStatus::Completed));
    assert_eq!(status("c"), Some(NodeStatus::Skipped));
    assert_eq!(status("d"), Some(NodeStatus::Skipped));
    assert_eq!(inspection.graph.edges.len(), 3);
}

async fn outputs_commit_atomically_with_completion(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let workflow = Workflow::new(
        "atomic",
        vec![plugin("only", "echo", json!({ "value": 7 }))],
    );
    let run = engine
        .submit(submission(workflow, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("run");
    let task = task_by_step(&engine, &run, "only").await;
    let commits = all_commits(&*engine.reader(), &run).await;
    let completion = commits
        .iter()
        .find(|commit| {
            commit.records.iter().any(|record| {
                matches!(record, CommitRecord::Task(record)
                    if record.id == task.id && matches!(record.state, TaskState::Terminal { .. }))
            })
        })
        .expect("completion commit");
    assert!(completion.records.iter().any(|record| matches!(
        record,
        CommitRecord::Output(output) if output.task_id == task.id && output.value == json!(7)
    )));
    let outputs_elsewhere = commits
        .iter()
        .filter(|commit| commit.seq != completion.seq)
        .flat_map(|commit| &commit.records)
        .any(|record| matches!(record, CommitRecord::Output(output) if output.task_id == task.id));
    assert!(!outputs_elsewhere);
}

async fn idempotent_submission_returns_the_existing_run(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let workflow = Workflow::new("once", vec![plugin("x", "echo", json!({ "value": 1 }))]);
    let first = engine
        .submit(submission(workflow.clone(), Value::Null).with_idempotency_key("k1"))
        .await
        .expect("first");
    let second = engine
        .submit(submission(workflow.clone(), json!("other")).with_idempotency_key("k1"))
        .await
        .expect("second");
    assert!(first.created);
    assert!(!second.created);
    assert_eq!(first.run.id, second.run.id);
    let other = engine
        .submit(submission(workflow, Value::Null).with_idempotency_key("k2"))
        .await
        .expect("third");
    assert_ne!(other.run.id, first.run.id);
    let runs = engine
        .reader()
        .runs(&crate::storage::RunQuery::default())
        .await
        .expect("runs");
    assert_eq!(runs.len(), 2);
}

fn join_workflow(policy: &str, children: &Value) -> Workflow {
    Workflow::new(
        "join",
        vec![plugin(
            "j",
            "join",
            json!({ "policy": policy, "children": children }),
        )],
    )
    .with_output_from("steps.j.output")
}

async fn join_all_settled_waits_for_every_child(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let children = json!([
        { "kind": "test.echo", "input": 1 },
        { "kind": "test.fail", "config": { "class": "terminal" } },
        { "kind": "test.echo", "input": 3 },
    ]);
    let run = engine
        .submit(submission(
            join_workflow("all_settled", &children),
            Value::Null,
        ))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("run");
    assert_eq!(
        result_of(&engine, &run).await,
        json!(["completed", "failed", "completed"])
    );
}

async fn join_fail_fast_aborts_live_siblings(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let children = json!([
        { "kind": "test.park", "config": { "key": "one" } },
        { "kind": "test.fail", "config": { "class": "terminal" } },
        { "kind": "test.park", "config": { "key": "two" } },
    ]);
    let run = engine
        .submit(submission(
            join_workflow("fail_fast", &children),
            Value::Null,
        ))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("run");
    assert_eq!(
        result_of(&engine, &run).await,
        json!(["aborted", "failed", "aborted"])
    );
    let parked = task_by_step(&engine, &run, "j/c0").await;
    assert!(parked.abort_requested);
    assert_eq!(parked.abort_reason.as_deref(), Some("sibling failed"));
}

async fn join_any_resumes_on_the_first_settled_child(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let children = json!([
        { "kind": "test.park", "config": { "key": "slow" } },
        { "kind": "test.echo", "input": "fast" },
    ]);
    let run = engine
        .submit(submission(join_workflow("any", &children), Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("run");
    // `any` does not abort the rest: the join's outcome is held until the slow child ends.
    let join = task_by_step(&engine, &run, "j").await;
    assert!(matches!(
        join.state,
        TaskState::Completing {
            outcome: TaskOutcome::Completed { .. }
        }
    ));
    assert_eq!(status_of(&engine, &run).await, RunStatus::Active);
    let slow = task_by_step(&engine, &run, "j/c0").await;
    assert_eq!(
        engine
            .signal(
                &run,
                slow.id,
                SignalKey::new("test.go", "slow"),
                json!("done")
            )
            .await
            .expect("signal"),
        SignalDelivery::Delivered
    );
    engine.run_until_idle().await.expect("drain");
    assert_eq!(result_of(&engine, &run).await, json!(["completed"]));
}

async fn completing_holds_until_owned_work_drains(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let workflow = Workflow::new(
        "hold",
        vec![plugin(
            "j",
            "join",
            json!({
                "finish_early": true,
                "children": [{ "kind": "test.park", "config": { "key": "late" } }],
            }),
        )],
    )
    .with_output_from("steps.j.output");
    let run = engine
        .submit(submission(workflow, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("run");
    let join = task_by_step(&engine, &run, "j").await;
    assert_eq!(join.status(), bcode_workflow_models::TaskStatus::Completing);
    assert!(join.memos.is_empty());
    let child = task_by_step(&engine, &run, "j/c0").await;
    assert!(
        !child.abort_requested,
        "a held completed outcome does not abort"
    );
    engine
        .signal(&run, child.id, SignalKey::new("test.go", "late"), json!(1))
        .await
        .expect("signal");
    engine.run_until_idle().await.expect("drain");
    assert_eq!(result_of(&engine, &run).await, json!("early"));
    let seqs = terminal_seqs(&*engine.reader(), &run).await;
    let seq_of = |id| {
        seqs.iter()
            .find(|(task, _)| *task == id)
            .map(|(_, seq)| *seq)
    };
    assert!(seq_of(child.id) < seq_of(join.id));
}

async fn abort_runs_bottom_up(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let nested = json!([
        { "kind": "test.park", "config": { "key": "a" } },
        { "kind": "test.join", "config": {
            "policy": "all_settled",
            "children": [
                { "kind": "test.park", "config": { "key": "b" } },
                { "kind": "test.park", "config": { "key": "c" } },
            ],
        } },
    ]);
    let run = engine
        .submit(submission(
            join_workflow("all_settled", &nested),
            Value::Null,
        ))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("park");
    engine
        .abort_run(&run, Some("user".into()))
        .await
        .expect("abort");
    engine.run_until_idle().await.expect("abort drains");
    assert_eq!(status_of(&engine, &run).await, RunStatus::Aborted);
    assert_eq!(
        root_outcome(&engine, &run).await,
        TaskOutcome::Aborted {
            reason: Some("user".into())
        }
    );
    let tasks = engine.reader().tasks(&run).await.expect("tasks");
    let seqs = terminal_seqs(&*engine.reader(), &run).await;
    let seq_of = |id| {
        seqs.iter()
            .find(|(task, _)| *task == id)
            .map(|(_, seq)| *seq)
            .expect("terminal")
    };
    for task in &tasks {
        assert!(matches!(
            task.terminal_outcome(),
            Some(TaskOutcome::Aborted { .. })
        ));
        if let Some(owner) = task.owner {
            assert!(
                seq_of(task.id) < seq_of(owner),
                "task {} must end before its owner {}",
                crate::models::task_label(task.id),
                crate::models::task_label(owner)
            );
        }
    }
}

async fn durable_sleep_survives_reopen(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let workflow = Workflow::new(
        "nap",
        vec![Step::new(
            "nap".into(),
            StepKind::Sleep(bcode_workflow_models::SleepStep {
                duration_ms: Some(60_000),
                until: None,
            }),
        )],
    );
    let run = {
        let first = engine(&store, "a", &clock, &world);
        let run = first
            .submit(submission(workflow, Value::Null))
            .await
            .expect("submit")
            .run
            .id;
        let report = first.run_until_idle().await.expect("sleep");
        assert_eq!(report.next_wake, Some(START.plus_millis(60_000)));
        first.shutdown().await.expect("release");
        run
    };
    let reopened = store.reopen().await;
    let second = engine(&reopened, "b", &clock, &world);
    clock.advance(59_999);
    second.run_until_idle().await.expect("too early");
    assert_eq!(status_of(&second, &run).await, RunStatus::Active);
    let nap = task_by_step(&second, &run, "nap").await;
    assert_eq!(nap.status(), bcode_workflow_models::TaskStatus::Sleeping);
    clock.advance(1);
    second.run_until_idle().await.expect("wake");
    assert_eq!(status_of(&second, &run).await, RunStatus::Completed);
    let nap = task_by_step(&second, &run, "nap").await;
    assert_eq!(nap.restarts, 0, "a clean release is not a crash");
}

fn wait_workflow(timeout_ms: Option<u64>) -> Workflow {
    let mut gate = Step::new(
        "gate".into(),
        StepKind::Wait(WaitStep {
            signal: "approval".into(),
            signal_key: None,
            schema: Some(bcode_workflow_models::Schema(serde_json::json!({}))),
            prompt: None,
            on_timeout: bcode_workflow_models::TimeoutBehavior::Fail,
        }),
    );
    gate.timeout_ms = timeout_ms;
    Workflow::new("gate", vec![gate]).with_output_from("steps.gate.output")
}

async fn signals_wake_waits_without_deadline(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let run = engine
        .submit(submission(wait_workflow(None), Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("park");
    clock.advance(1_000_000_000);
    engine.run_until_idle().await.expect("still parked");
    assert_eq!(status_of(&engine, &run).await, RunStatus::Active);
    let key = SignalKey::new("approval", "gate");
    let delivered = engine
        .signal_step(&run, "gate", key.clone(), json!({ "ok": true }))
        .await
        .expect("signal");
    assert_eq!(delivered, SignalDelivery::Delivered);
    let duplicate = engine
        .signal_step(&run, "gate", key.clone(), json!({ "ok": false }))
        .await
        .expect("duplicate");
    assert_eq!(duplicate, SignalDelivery::Duplicate);
    engine.run_until_idle().await.expect("wake");
    assert_eq!(result_of(&engine, &run).await, json!({ "ok": true }));
    let closed = engine
        .signal_step(&run, "gate", SignalKey::new("approval", "late"), json!(1))
        .await
        .expect("closed");
    assert_eq!(closed, SignalDelivery::Closed);
    let missing = engine
        .signal_step(&run, "nope", key, json!(1))
        .await
        .expect("missing");
    assert_eq!(missing, SignalDelivery::NotFound);
}

async fn signal_deadline_expires_the_wait(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let run = engine
        .submit(submission(wait_workflow(Some(5_000)), Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("park");
    clock.advance(5_000);
    engine.run_until_idle().await.expect("expire");
    match root_outcome(&engine, &run).await {
        TaskOutcome::Failed { error } => {
            assert_eq!(error.code, "step_failed");
            assert!(
                error
                    .detail
                    .expect("detail")
                    .to_string()
                    .contains("timeout")
            );
        }
        other => panic!("expected failure, got {other:?}"),
    }
    // A signal that arrived before the deadline wins.
    let early = engine
        .submit(submission(wait_workflow(Some(5_000)), Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("park");
    engine
        .signal_step(
            &early,
            "gate",
            SignalKey::new("approval", "gate"),
            json!("yes"),
        )
        .await
        .expect("signal");
    clock.advance(10_000);
    engine.run_until_idle().await.expect("wake");
    assert_eq!(result_of(&engine, &early).await, json!("yes"));
}

async fn retries_apply_only_to_transient_failures(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let retry = RetryPolicy {
        max_attempts: 3,
        initial_backoff_ms: 100,
        max_backoff_ms: None,
        multiplier_percent: 200,
    };
    let workflow = Workflow::new(
        "retry",
        vec![
            plugin(
                "flaky",
                "fail",
                json!({ "class": "transient", "succeed_after": 2 }),
            )
            .with_retry(retry.clone()),
            plugin(
                "denied",
                "fail",
                json!({ "class": "terminal", "succeed_after": 1 }),
            )
            .with_retry(retry.clone()),
        ],
    );
    let run = engine
        .submit(submission(workflow, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("first attempt");
    let denied = task_by_step(&engine, &run, "denied").await;
    match denied.terminal_outcome() {
        Some(TaskOutcome::Failed { error }) => assert_eq!(error.class, FailureClass::Terminal),
        other => panic!("terminal failures are not retried: {other:?}"),
    }
    assert_eq!(denied.attempt, 0);
    // The block failed and aborts the flaky step while it backs off.
    assert_eq!(status_of(&engine, &run).await, RunStatus::Failed);

    let only_flaky = Workflow::new(
        "retry-ok",
        vec![
            plugin(
                "flaky",
                "fail",
                json!({ "class": "transient", "succeed_after": 2 }),
            )
            .with_retry(retry),
        ],
    )
    .with_output_from("steps.flaky.output");
    let run = engine
        .submit(submission(only_flaky, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("attempt 1");
    let flaky = task_by_step(&engine, &run, "flaky").await;
    assert_eq!(flaky.attempt, 1);
    assert!(
        matches!(flaky.state, TaskState::Sleeping { until: Some(until), .. } if until == START.plus_millis(100))
    );
    clock.advance(100);
    engine.run_until_idle().await.expect("attempt 2");
    let flaky = task_by_step(&engine, &run, "flaky").await;
    assert_eq!(flaky.attempt, 2);
    let failures: Vec<_> = flaky
        .failures
        .iter()
        .map(|failure| (failure.attempt, failure.error.code.as_str(), failure.at))
        .collect();
    assert_eq!(
        failures,
        [
            (0, "test_failure", START),
            (1, "test_failure", START.plus_millis(100))
        ]
    );
    clock.advance(200);
    engine.run_until_idle().await.expect("attempt 3");
    assert_eq!(result_of(&engine, &run).await, json!({ "attempt": 2 }));
}

async fn missing_kinds_block_and_orphan_on_abort(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let workflow = Workflow::new(
        "agentic",
        vec![Step::new(
            "think".into(),
            StepKind::Agent(bcode_workflow_models::AgentStep {
                prompt: "hello".into(),
                profile: None,
                model: None,
                tools: None,
                context: bcode_workflow_models::AgentContext::Fresh,
                response: bcode_workflow_models::AgentResponse::Text,
            }),
        )],
    );
    let run = engine
        .submit(submission(workflow, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    let report = engine.run_until_idle().await.expect("blocked");
    assert_eq!(report.blocked, 1);
    let think = task_by_step(&engine, &run, "think").await;
    assert_eq!(think.status(), bcode_workflow_models::TaskStatus::Pending);
    engine.abort_run(&run, None).await.expect("abort");
    engine.run_until_idle().await.expect("orphan");
    let think = task_by_step(&engine, &run, "think").await;
    assert_eq!(
        think.terminal_outcome(),
        Some(&TaskOutcome::Orphaned {
            reason: "missing_task".into()
        })
    );
    assert_eq!(status_of(&engine, &run).await, RunStatus::Aborted);
}

async fn phases_without_progress_or_that_panic_fault(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    for (op, code) in [("stall", "no_progress"), ("panic", "panic")] {
        let workflow = Workflow::new(op, vec![plugin("x", op, Value::Null)]);
        let run = engine
            .submit(submission(workflow, Value::Null))
            .await
            .expect("submit")
            .run
            .id;
        engine.run_until_idle().await.expect("run");
        match task_by_step(&engine, &run, "x").await.terminal_outcome() {
            Some(TaskOutcome::Faulted { error }) => assert_eq!(error.code, code),
            other => panic!("expected a fault for {op}: {other:?}"),
        }
    }
}

async fn concurrency_limits_and_pool_priority(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let mut settings = config("a");
    settings.pools.insert("gpu".into(), 1);
    let engine = engine_with(
        std::sync::Arc::clone(&store.storage),
        settings,
        &clock,
        &world,
    );
    let wide = Workflow::new(
        "wide",
        (0..4)
            .map(|index| plugin(&format!("s{index}"), "echo", json!({ "value": index })))
            .collect(),
    );
    let limited = AdmissionPolicy {
        limits: AdmissionLimits {
            max_concurrency: Some(2),
            ..AdmissionLimits::default()
        },
        ..AdmissionPolicy::default()
    };
    let run = engine
        .submit(submission(wide, Value::Null).with_policy(limited))
        .await
        .expect("submit")
        .run
        .id;
    let first = engine.tick().await.expect("root");
    assert_eq!(first.invoked, 1);
    let second = engine.tick().await.expect("children");
    assert_eq!(second.invoked, 2, "max_concurrency bounds a pass");
    engine.run_until_idle().await.expect("drain");
    assert_eq!(status_of(&engine, &run).await, RunStatus::Completed);

    let single = Workflow::new("single", vec![plugin("x", "echo", Value::Null)]);
    let pooled = |priority| AdmissionPolicy {
        pool: Some("gpu".into()),
        priority,
        ..AdmissionPolicy::default()
    };
    let low = engine
        .submit(submission(single.clone(), json!("low")).with_policy(pooled(1)))
        .await
        .expect("low")
        .run
        .id;
    let high = engine
        .submit(submission(single, json!("high")).with_policy(pooled(9)))
        .await
        .expect("high")
        .run
        .id;
    assert_eq!(run_record(&engine, &high).await.policy.priority, 9);
    let report = engine.tick().await.expect("one pooled root");
    assert_eq!(report.invoked, 1);
    let high_root = engine
        .reader()
        .task(&high, bcode_workflow_models::TaskId(1))
        .await
        .expect("read")
        .expect("root");
    let low_root = engine
        .reader()
        .task(&low, bcode_workflow_models::TaskId(1))
        .await
        .expect("read")
        .expect("root");
    assert_ne!(
        high_root.status(),
        bcode_workflow_models::TaskStatus::Pending
    );
    assert_eq!(
        low_root.status(),
        bcode_workflow_models::TaskStatus::Pending
    );
    engine.run_until_idle().await.expect("drain");
    assert_eq!(status_of(&engine, &low).await, RunStatus::Completed);
}

async fn wall_time_limit_aborts_the_run(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let policy = AdmissionPolicy {
        limits: AdmissionLimits {
            max_wall_time_ms: Some(1_000),
            ..AdmissionLimits::default()
        },
        ..AdmissionPolicy::default()
    };
    let run = engine
        .submit(submission(wait_workflow(None), Value::Null).with_policy(policy))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("park");
    clock.advance(1_001);
    engine.run_until_idle().await.expect("abort");
    assert_eq!(
        root_outcome(&engine, &run).await,
        TaskOutcome::Aborted {
            reason: Some("wall_time_exceeded".into())
        }
    );
}

async fn session_detach_needs_no_lease(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let owner = engine(&store, "a", &clock, &world);
    let mut sub = submission(wait_workflow(None), Value::Null);
    sub.session = Some("session-1".into());
    let run = owner.submit(sub).await.expect("submit").run.id;
    owner.run_until_idle().await.expect("park");
    let mut other_config = config("b");
    other_config.adopt_runs = false;
    let other = engine_with(
        std::sync::Arc::clone(&store.storage),
        other_config,
        &clock,
        &world,
    );
    other.detach_session(&run).await.expect("detach");
    let record = run_record(&owner, &run).await;
    assert_eq!(record.session, None);
    assert_eq!(record.lease.expect("lease").owner.as_str(), "a");
    assert_eq!(record.status, RunStatus::Active);
}

both_backends!(
    pipeline_runs_steps_by_needs_and_records_outputs,
    outputs_commit_atomically_with_completion,
    idempotent_submission_returns_the_existing_run,
    join_all_settled_waits_for_every_child,
    join_fail_fast_aborts_live_siblings,
    join_any_resumes_on_the_first_settled_child,
    completing_holds_until_owned_work_drains,
    abort_runs_bottom_up,
    durable_sleep_survives_reopen,
    signals_wake_waits_without_deadline,
    signal_deadline_expires_the_wait,
    retries_apply_only_to_transient_failures,
    missing_kinds_block_and_orphan_on_abort,
    phases_without_progress_or_that_panic_fault,
    concurrency_limits_and_pool_priority,
    wall_time_limit_aborts_the_run,
    session_detach_needs_no_lease,
);

#[test]
fn join_policy_names_are_stable() {
    assert_eq!(
        serde_json::to_value(JoinPolicy::FailFast).expect("json"),
        json!("fail_fast")
    );
}
