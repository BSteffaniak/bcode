//! The ownership tree across runs and spawned join groups: child runs admitted under a task are
//! its owned work, and a spawned group's join policy is applied by the engine from committed
//! state, so both hold across crashes and whichever engine drives each run.

use std::sync::Arc;

use bcode_workflow_models::{
    Body, Expr, JoinPolicy, MapStep, RunId, RunStatus, SignalKey, Submission, TaskOutcome,
    TaskRecord, TaskStatus, Workflow,
};
use serde_json::{Value, json};

use super::kinds::World;
use super::support::{
    Backend, CrashMode, CrashStorage, START, Store, TTL, config, engine, engine_with, plugin,
    result_of, run_record, status_of, task_by_step,
};
use crate::storage::OutputQuery;
use crate::{Engine, ManualClock, SpawnedTask, SpawnedWork};

const MAX_CRASH_POINTS: i64 = 200;

fn holding() -> Workflow {
    Workflow::new("holding", vec![plugin("hold", "park", Value::Null)])
        .with_output_from("steps.hold.output")
}

/// An engine that drives the runs it admits or acquires, but adopts no others.
fn keeper(store: &Store, owner: &str, clock: &ManualClock, world: &World) -> Engine {
    let mut config = config(owner);
    config.adopt_runs = false;
    engine_with(Arc::clone(&store.storage), config, clock, world)
}

/// A spawned one-element fan-out over a parked step, timing out after `timeout_ms`.
fn parked(key: &str, timeout_ms: Option<u64>) -> SpawnedTask {
    SpawnedTask {
        key: key.into(),
        work: SpawnedWork::Map {
            map: MapStep {
                over: Expr::from("[]"),
                body: Body::Step(Box::new(plugin("wait", "park", Value::Null))),
                join: JoinPolicy::AllSettled,
                concurrency: None,
            },
            items: vec![json!(1)],
            input: Value::Null,
        },
        output: None,
        timeout_ms,
        retry: None,
    }
}

/// A spawned one-element fan-out that fails at once.
fn failing(key: &str) -> SpawnedTask {
    SpawnedTask {
        key: key.into(),
        work: SpawnedWork::Map {
            map: MapStep {
                over: Expr::from("[]"),
                body: Body::Step(Box::new(plugin("boom", "fail", Value::Null))),
                join: JoinPolicy::FailFast,
                concurrency: None,
            },
            items: vec![json!(1)],
            input: Value::Null,
        },
        output: None,
        timeout_ms: None,
        retry: None,
    }
}

/// A spawned one-element fan-out over a step that completes at once.
fn completing(key: &str) -> SpawnedTask {
    SpawnedTask {
        key: key.into(),
        work: SpawnedWork::Map {
            map: MapStep {
                over: Expr::from("[]"),
                body: Body::Step(Box::new(plugin("say", "echo", json!({ "value": "hi" })))),
                join: JoinPolicy::AllSettled,
                concurrency: None,
            },
            items: vec![json!(1)],
            input: Value::Null,
        },
        output: None,
        timeout_ms: None,
        retry: None,
    }
}

async fn submit_parked(engine: &Engine) -> (RunId, TaskRecord) {
    let run = engine
        .submit(Submission::new(holding(), Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("park");
    let hold = task_by_step(engine, &run, "hold").await;
    (run, hold)
}

async fn release(engine: &Engine, run: &RunId, task: &TaskRecord, value: Value) {
    engine
        .signal(run, task.id, SignalKey::new("test.go", "go"), value)
        .await
        .expect("signal");
}

fn ended_unsuccessfully(status: RunStatus) -> bool {
    status.is_terminal() && status != RunStatus::Completed
}

async fn aborting_a_task_aborts_its_child_runs_first(backend: Backend) {
    let store = Store::new(backend).await;
    let clock = ManualClock::new(START);
    let world = World::default();
    let parent_engine = keeper(&store, "parent", &clock, &world);
    let child_engine = keeper(&store, "child", &clock, &world);
    let (run, hold) = submit_parked(&parent_engine).await;
    // The child run is admitted by, and leased to, another engine.
    let child = child_engine
        .submit_child(&run, hold.id, Submission::new(holding(), Value::Null))
        .await
        .expect("child run")
        .run
        .id;
    child_engine.run_until_idle().await.expect("child parks");
    assert_eq!(child_engine.owned_runs().await, vec![child.clone()]);

    parent_engine
        .abort_task(&run, hold.id, Some("stop".into()))
        .await
        .expect("abort");
    parent_engine.run_until_idle().await.expect("abort pass");
    let parent_task = task_by_step(&parent_engine, &run, "hold").await;
    assert!(parent_task.abort_requested, "{parent_task:?}");
    assert!(
        parent_task.is_live(),
        "the task waits for its child run to end before its own abort: {parent_task:?}"
    );
    assert_eq!(status_of(&parent_engine, &child).await, RunStatus::Active);

    child_engine.run_until_idle().await.expect("child aborts");
    assert!(
        ended_unsuccessfully(status_of(&child_engine, &child).await),
        "the abort reached the child run through its own line"
    );
    parent_engine
        .run_until_idle()
        .await
        .expect("parent finishes");
    let parent_task = task_by_step(&parent_engine, &run, "hold").await;
    assert!(
        matches!(
            parent_task.terminal_outcome(),
            Some(TaskOutcome::Aborted { .. })
        ),
        "{parent_task:?}"
    );
    assert!(status_of(&parent_engine, &run).await.is_terminal());
}

/// Wait until `run`'s task at `step` has `status`.
async fn until_status(engine: &Engine, run: &RunId, step: &str, status: TaskStatus) {
    for _ in 0..10_000 {
        let tasks = engine.reader().tasks(run).await.expect("tasks");
        if tasks.iter().any(|task| {
            task.step_key
                .as_ref()
                .is_some_and(|key| key.as_str() == step)
                && task.status() == status
        }) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    panic!("step {step} never reached {status:?}");
}

async fn a_cancelled_owner_stops_its_child_runs_running_phases(backend: Backend) {
    let store = Store::new(backend).await;
    let clock = ManualClock::new(START);
    let world = World::default();
    let parent_engine = keeper(&store, "parent", &clock, &world);
    let child_engine = keeper(&store, "child", &clock, &world);
    let (run, hold) = submit_parked(&parent_engine).await;
    let busy = Workflow::new("busy", vec![plugin("work", "until_aborted", Value::Null)]);
    let child = child_engine
        .submit_child(&run, hold.id, Submission::new(busy, Value::Null))
        .await
        .expect("child run")
        .run
        .id;
    let driver = child_engine.clone();
    let passes = tokio::spawn(async move { driver.run_until_idle().await });
    until_status(&child_engine, &child, "work", TaskStatus::Running).await;

    parent_engine
        .abort_task(&run, hold.id, Some("stop".into()))
        .await
        .expect("abort");
    parent_engine.run_until_idle().await.expect("abort pass");
    tokio::time::timeout(std::time::Duration::from_secs(10), passes)
        .await
        .expect("the child's running phase stops without the clock moving")
        .expect("join")
        .expect("passes");
    assert_eq!(world.with(|world| world.phases["aborted"]), 1);
    assert!(matches!(
        task_by_step(&child_engine, &child, "work")
            .await
            .terminal_outcome(),
        Some(TaskOutcome::Aborted { .. })
    ));
    assert!(ended_unsuccessfully(status_of(&child_engine, &child).await));
}

async fn aborting_a_run_reaches_child_runs_across_a_crash(backend: Backend) {
    for mode in [CrashMode::BeforeStore, CrashMode::AfterStore] {
        let mut crashes = 0;
        let mut budget = 1;
        loop {
            assert!(budget < MAX_CRASH_POINTS, "the scenario never finished");
            let store = Store::new(backend).await;
            let clock = ManualClock::new(START);
            let world = World::default();
            let (run, hold) = submit_parked(&engine(&store, "doomed", &clock, &world)).await;
            let child_engine = keeper(&store, "child", &clock, &world);
            let child = child_engine
                .submit_child(&run, hold.id, Submission::new(holding(), Value::Null))
                .await
                .expect("child run")
                .run
                .id;
            child_engine.run_until_idle().await.expect("child parks");
            // Anyone may ask; the run's owner applies it.
            child_engine
                .abort_run(&run, Some("stop".into()))
                .await
                .expect("abort");

            // The parent's owner dies at write `budget` while applying the abort.
            let crashing = Arc::new(CrashStorage::new(Arc::clone(&store.storage), budget, mode));
            let doomed = engine_with(crashing.clone(), config("doomed"), &clock, &world);
            let _ = doomed.run_until_idle().await;
            drop(doomed);
            if crashing.crashed() {
                crashes += 1;
            }

            clock.advance(TTL + 1);
            child_engine.tick().await.expect("child renews its lease");
            let survivor = engine(&store, "survivor", &clock, &world);
            for _ in 0..8 {
                survivor.run_until_idle().await.expect("parent");
                let parent_task = task_by_step(&survivor, &run, "hold").await;
                if !parent_task.is_live() {
                    assert!(
                        status_of(&survivor, &child).await.is_terminal(),
                        "budget {budget} {mode:?}: the owner ended before its child run"
                    );
                }
                child_engine.run_until_idle().await.expect("child");
            }
            assert!(
                ended_unsuccessfully(status_of(&survivor, &child).await),
                "budget {budget} {mode:?}: the child run was not aborted"
            );
            let parent_task = task_by_step(&survivor, &run, "hold").await;
            assert!(
                matches!(
                    parent_task.terminal_outcome(),
                    Some(TaskOutcome::Aborted { .. })
                ),
                "budget {budget} {mode:?}: {parent_task:?}"
            );
            assert!(status_of(&survivor, &run).await.is_terminal());
            if !crashing.crashed() {
                break;
            }
            budget += 1;
        }
        assert!(crashes > 1, "{mode:?}: only {crashes} crash points");
    }
}

async fn a_completing_task_holds_until_its_child_runs_end(backend: Backend) {
    let store = Store::new(backend).await;
    let clock = ManualClock::new(START);
    let world = World::default();
    let engine = engine(&store, "a", &clock, &world);
    let (run, hold) = submit_parked(&engine).await;
    let child = engine
        .submit_child(&run, hold.id, Submission::new(holding(), Value::Null))
        .await
        .expect("child run")
        .run
        .id;
    engine.run_until_idle().await.expect("child parks");
    release(&engine, &run, &hold, json!("parent done")).await;
    engine
        .run_until_idle()
        .await
        .expect("parent finishes its phase");
    let parent_task = task_by_step(&engine, &run, "hold").await;
    assert_eq!(
        parent_task.status(),
        TaskStatus::Completing,
        "{parent_task:?}"
    );
    let outputs = engine
        .reader()
        .outputs(&OutputQuery {
            definition: "holding".into(),
            step_key: None,
            partition_key: None,
        })
        .await
        .expect("outputs");
    assert!(
        outputs.iter().all(|output| output.run_id != run),
        "no output is reported while owned work runs: {outputs:?}"
    );

    let child_hold = task_by_step(&engine, &child, "hold").await;
    release(&engine, &child, &child_hold, json!("child done")).await;
    engine.run_until_idle().await.expect("both finish");
    assert_eq!(result_of(&engine, &child).await, json!("child done"));
    assert_eq!(result_of(&engine, &run).await, json!("parent done"));
}

async fn detaching_a_session_leaves_child_runs_running(backend: Backend) {
    let store = Store::new(backend).await;
    let clock = ManualClock::new(START);
    let world = World::default();
    let engine = engine(&store, "a", &clock, &world);
    let run = engine
        .submit(Submission::new(holding(), Value::Null).with_session("session-1"))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("park");
    let hold = task_by_step(&engine, &run, "hold").await;
    let child = engine
        .submit_child(&run, hold.id, Submission::new(holding(), Value::Null))
        .await
        .expect("child run")
        .run
        .id;
    engine.run_until_idle().await.expect("child parks");
    engine.detach_session(&run).await.expect("detach");
    engine.run_until_idle().await.expect("idle");
    assert_eq!(run_record(&engine, &run).await.session, None);
    assert_eq!(status_of(&engine, &run).await, RunStatus::Active);
    assert_eq!(status_of(&engine, &child).await, RunStatus::Active);
}

async fn a_fail_fast_join_aborts_the_rest_and_survives_a_restart(backend: Backend) {
    let store = Store::new(backend).await;
    let clock = ManualClock::new(START);
    let world = World::default();
    let (run, hold) = {
        let doomed = engine(&store, "doomed", &clock, &world);
        let (run, hold) = submit_parked(&doomed).await;
        doomed
            .spawn_tasks(
                &run,
                hold.id,
                vec![parked("slow", Some(TTL / 2)), parked("stay", None)],
                JoinPolicy::FailFast,
            )
            .await
            .expect("spawn");
        doomed.run_until_idle().await.expect("children park");
        // The agent's turn ends; its task holds while the group runs.
        release(&doomed, &run, &hold, json!("parent done")).await;
        doomed.run_until_idle().await.expect("hold");
        let parent_task = task_by_step(&doomed, &run, "hold").await;
        assert_eq!(
            parent_task.status(),
            TaskStatus::Completing,
            "{parent_task:?}"
        );
        // The engine dies here, with no tool or caller left waiting on the join.
        (run, hold)
    };

    clock.advance(TTL + 1);
    let survivor = engine(&store, "survivor", &clock, &world);
    survivor.run_until_idle().await.expect("recover");
    let slow = task_by_step(&survivor, &run, "hold/slow").await;
    assert!(
        matches!(slow.terminal_outcome(), Some(TaskOutcome::Failed { error }) if error.code == "timeout"),
        "{slow:?}"
    );
    let stay = task_by_step(&survivor, &run, "hold/stay").await;
    assert!(
        matches!(stay.terminal_outcome(), Some(TaskOutcome::Aborted { .. })),
        "{stay:?}"
    );
    assert_eq!(stay.abort_reason.as_deref(), Some("sibling failed"));
    let parent_task = task_by_step(&survivor, &run, "hold").await;
    assert_eq!(parent_task.id, hold.id);
    assert_eq!(result_of(&survivor, &run).await, json!("parent done"));
}

async fn join_policies_settle_spawned_groups(backend: Backend) {
    for (join, first, rest_aborted) in [
        (JoinPolicy::FailFast, failing("first"), true),
        (JoinPolicy::Any, completing("first"), true),
        (JoinPolicy::AllSettled, failing("first"), false),
        (JoinPolicy::FailFast, completing("first"), false),
    ] {
        let store = Store::new(backend).await;
        let clock = ManualClock::new(START);
        let world = World::default();
        let engine = engine(&store, "a", &clock, &world);
        let (run, hold) = submit_parked(&engine).await;
        engine
            .spawn_tasks(&run, hold.id, vec![first, parked("rest", None)], join)
            .await
            .expect("spawn");
        engine.run_until_idle().await.expect("settle");
        let rest = task_by_step(&engine, &run, "hold/rest").await;
        assert_eq!(
            rest.abort_requested, rest_aborted,
            "{join:?}: {:?}",
            rest.state
        );
        assert_eq!(rest.is_live(), !rest_aborted, "{join:?}: {:?}", rest.state);
    }
}

both_backends!(
    aborting_a_task_aborts_its_child_runs_first,
    a_cancelled_owner_stops_its_child_runs_running_phases,
    aborting_a_run_reaches_child_runs_across_a_crash,
    a_completing_task_holds_until_its_child_runs_end,
    detaching_a_session_leaves_child_runs_running,
    a_fail_fast_join_aborts_the_rest_and_survives_a_restart,
    join_policies_settle_spawned_groups,
);
