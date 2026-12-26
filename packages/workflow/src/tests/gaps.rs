//! Default retry policies, step timeouts, wait cycles, and driving: its heartbeat and stopping.

use std::time::Duration;

use bcode_workflow_models::{
    Body, Exhaustion, LoopStep, RetryPolicy, RunId, RunStatus, Schema, Step, StepKind, TaskOutcome,
    TaskStatus, TimeoutBehavior, WaitStep, Workflow,
};
use serde_json::{Value, json};

use super::kinds::World;
use super::support::{
    Backend, START, Store, TTL, engine, plugin, result_of, run_record, status_of, submission,
    task_by_step,
};
use crate::{Clock, Engine, ManualClock};

fn setup() -> (ManualClock, World) {
    (ManualClock::new(START), World::default())
}

fn retry(max_attempts: u32) -> RetryPolicy {
    RetryPolicy {
        max_attempts,
        initial_backoff_ms: 10,
        max_backoff_ms: None,
        multiplier_percent: 100,
    }
}

fn failure_code(task: &bcode_workflow_models::TaskRecord) -> String {
    match task.terminal_outcome() {
        Some(TaskOutcome::Failed { error } | TaskOutcome::Faulted { error }) => error.code.clone(),
        other => panic!(
            "task {} did not fail: {other:?}",
            crate::models::task_label(task.id)
        ),
    }
}

/// Yield until `step` of `run` has `status`.
async fn until_status(engine: &Engine, run: &RunId, step: &str, status: TaskStatus) {
    for _ in 0..10_000 {
        let found = engine
            .reader()
            .tasks(run)
            .await
            .expect("tasks")
            .into_iter()
            .any(|task| {
                task.step_key
                    .as_ref()
                    .is_some_and(|key| key.as_str() == step)
                    && task.status() == status
            });
        if found {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("step {step} never reached {status:?}");
}

async fn workflow_retry_applies_to_steps_without_their_own(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let flaky = json!({ "class": "transient", "succeed_after": 2 });
    let mut workflow = Workflow::new(
        "defaults",
        vec![
            plugin("inherits", "fail", flaky.clone()),
            plugin("overrides", "fail", flaky).with_retry(retry(1)),
        ],
    );
    workflow.policy.retry = Some(retry(3));
    let run = engine
        .submit(submission(workflow, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("first attempts");
    assert_eq!(
        failure_code(&task_by_step(&engine, &run, "overrides").await),
        "test_failure"
    );
    let inherits = task_by_step(&engine, &run, "inherits").await;
    assert_eq!(inherits.retry, Some(retry(3)));
    assert_eq!(inherits.attempt, 1);
}

async fn timeouts_fail_parked_steps_after_aborting_owned_work(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let workflow = Workflow::new(
        "slow",
        vec![
            plugin(
                "fan",
                "join",
                json!({ "children": [{ "kind": "test.park" }, { "kind": "test.park" }] }),
            )
            .with_timeout_ms(5_000),
        ],
    );
    let run = engine
        .submit(submission(workflow, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    let report = engine.run_until_idle().await.expect("park");
    assert_eq!(report.next_wake, Some(START.plus_millis(5_000)));
    clock.advance(4_999);
    engine.run_until_idle().await.expect("not yet");
    assert_eq!(
        task_by_step(&engine, &run, "fan").await.status(),
        TaskStatus::Waiting
    );
    clock.advance(1);
    engine.run_until_idle().await.expect("time out");
    let fan = task_by_step(&engine, &run, "fan").await;
    assert!(fan.timed_out);
    assert_eq!(failure_code(&fan), "timeout");
    for child in ["fan/c0", "fan/c1"] {
        let child = task_by_step(&engine, &run, child).await;
        assert!(matches!(
            child.terminal_outcome(),
            Some(TaskOutcome::Aborted { .. })
        ));
        assert!(child.ended_at <= fan.ended_at, "owned work ends first");
    }
    assert_eq!(status_of(&engine, &run).await, RunStatus::Failed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeouts_interrupt_running_phases() {
    let store = Store::new(Backend::Memory).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let workflow = Workflow::new(
        "hangs",
        vec![plugin("hang", "hang", Value::Null).with_timeout_ms(1_000)],
    );
    let run = engine
        .submit(submission(workflow, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    let driver = engine.clone();
    let passes = tokio::spawn(async move { driver.run_until_idle().await });
    until_status(&engine, &run, "hang", TaskStatus::Running).await;
    clock.advance(1_000);
    passes.await.expect("join").expect("passes");
    assert_eq!(
        failure_code(&task_by_step(&engine, &run, "hang").await),
        "timeout"
    );
    assert_eq!(status_of(&engine, &run).await, RunStatus::Failed);
}

async fn waits_that_would_form_a_cycle_are_refused(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let workflow = Workflow::new("cycle", vec![plugin("loopy", "wait_owner", Value::Null)]);
    let run = engine
        .submit(submission(workflow, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("run");
    let task = task_by_step(&engine, &run, "loopy").await;
    match task.terminal_outcome() {
        Some(TaskOutcome::Faulted { error }) => {
            assert_eq!(error.code, "invalid_state");
            assert!(
                error.message.contains("wait on itself"),
                "{}",
                error.message
            );
        }
        other => panic!("a cyclic wait faults the task: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn driving_renews_leases_while_a_phase_runs() {
    let store = Store::new(Backend::Memory).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let release_at = START.plus_millis(TTL * 5);
    let workflow = Workflow::new(
        "long",
        vec![plugin("hang", "hang", json!({ "until": release_at }))],
    )
    .with_output_from("steps.hang.output");
    let run = engine
        .submit(submission(workflow, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let driver = engine.clone();
    let driving = tokio::spawn(async move {
        driver
            .drive(async {
                let _ = stopped.await;
            })
            .await
    });
    until_status(&engine, &run, "hang", TaskStatus::Running).await;
    let rival = super::support::engine(&store, "b", &clock, &world);
    for _ in 0..16 {
        clock.advance(TTL / 4);
        tokio::time::sleep(Duration::from_millis(5)).await;
        let lease = run_record(&engine, &run).await.lease.expect("lease");
        assert!(
            clock.now().since(lease.heartbeat_at) < TTL,
            "the lease stays fresh while the phase runs"
        );
        assert!(!rival.acquire(&run).await.expect("acquire"));
    }
    clock.set(release_at);
    for _ in 0..1_000 {
        if status_of(&engine, &run).await == RunStatus::Completed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert_eq!(result_of(&engine, &run).await, json!("done"));
    stop.send(()).expect("stop");
    driving.await.expect("join").expect("drive");
}

async fn aborts_reach_running_phases_at_once(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let rival = super::support::engine(&store, "b", &clock, &world);
    for (name, requester) in [("same", &engine), ("other", &rival)] {
        let workflow = Workflow::new(name, vec![plugin("work", "until_aborted", Value::Null)]);
        let run = engine
            .submit(submission(workflow, Value::Null))
            .await
            .expect("submit")
            .run
            .id;
        let driver = engine.clone();
        let passes = tokio::spawn(async move { driver.run_until_idle().await });
        until_status(&engine, &run, "work", TaskStatus::Running).await;
        requester
            .abort_run(&run, Some("stop".into()))
            .await
            .expect("abort");
        tokio::time::timeout(Duration::from_secs(10), passes)
            .await
            .expect("the running phase stops without the clock moving")
            .expect("join")
            .expect("passes");
        assert!(matches!(
            task_by_step(&engine, &run, "work").await.terminal_outcome(),
            Some(TaskOutcome::Aborted { .. })
        ));
        assert_eq!(status_of(&engine, &run).await, RunStatus::Aborted);
    }
    assert_eq!(world.with(|world| world.phases["aborted"]), 2);
}

both_backends!(
    aborts_reach_running_phases_at_once,
    workflow_retry_applies_to_steps_without_their_own,
    timeouts_fail_parked_steps_after_aborting_owned_work,
    waits_that_would_form_a_cycle_are_refused,
);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_engine_stops_when_asked() {
    let store = Store::new(Backend::Memory).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    // Every pass makes progress: the loop never runs out of iterations.
    let workflow = Workflow::new(
        "busy",
        vec![Step::new(
            "again".into(),
            StepKind::Loop(LoopStep {
                body: Body::Step(Box::new(plugin("echo", "echo", Value::Null))),
                until: Some("false".into()),
                max: None,
                on_exhausted: Exhaustion::Fail,
            }),
        )],
    );
    let run = engine
        .submit(submission(workflow, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let driver = engine.clone();
    let driving = tokio::spawn(async move {
        driver
            .drive(async {
                let _ = stopped.await;
            })
            .await
    });
    until_status(&engine, &run, "again", TaskStatus::Waiting).await;
    stop.send(()).expect("stop");
    tokio::time::timeout(Duration::from_secs(10), driving)
        .await
        .expect("the engine stops although work is left")
        .expect("join")
        .expect("drive");
    assert_eq!(status_of(&engine, &run).await, RunStatus::Active);
    assert!(
        engine.owned_runs().await.is_empty(),
        "the lease is released"
    );
}

#[tokio::test]
async fn a_wait_no_signal_can_end_fails_at_once() {
    let store = Store::new(Backend::Memory).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let workflow = Workflow::new(
        "gate",
        vec![Step::new(
            "approve".into(),
            StepKind::Wait(WaitStep {
                signal: "approval".into(),
                signal_key: Some("''".into()),
                schema: Some(Schema(json!({}))),
                prompt: None,
                on_timeout: TimeoutBehavior::Fail,
            }),
        )],
    );
    let run = engine
        .submit(submission(workflow, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("run");
    let task = task_by_step(&engine, &run, "approve").await;
    match task.terminal_outcome() {
        Some(TaskOutcome::Failed { error }) => assert_eq!(error.code, "invalid_signal"),
        other => panic!("the wait fails: {other:?}"),
    }
}
