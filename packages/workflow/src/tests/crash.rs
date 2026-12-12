//! Crash injection: kill the engine at every write of a run, reopen, and check recovery per
//! effect class.

use std::sync::Arc;

use bcode_workflow_models::{
    CommitRecord, EffectClass, FailureClass, RunStatus, TaskOutcome, TaskStatus, Workflow,
};
use serde_json::{Value, json};

use super::kinds::World;
use super::support::{
    Backend, CrashMode, CrashStorage, START, Store, TTL, all_commits, config, engine, engine_with,
    plugin, run_record, submission, task_by_step,
};
use crate::ManualClock;

const MAX_CRASH_POINTS: i64 = 400;

fn effects() -> Workflow {
    Workflow::new(
        "effects",
        vec![
            plugin("pure", "effect", json!({ "key": "p" })).with_effect(EffectClass::Pure),
            plugin("idem", "effect", json!({ "key": "i" })).with_effect(EffectClass::Idempotent),
            plugin("recon", "effect", json!({ "key": "r" }))
                .with_effect(EffectClass::Reconcilable)
                .with_needs(["pure"]),
            plugin("unsafe", "effect", json!({ "key": "u" }))
                .with_effect(EffectClass::Unsafe)
                .with_needs(["idem"]),
        ],
    )
}

#[derive(Debug, Default)]
struct Coverage {
    crashes: usize,
    interrupted: usize,
    unsafe_completed: usize,
    restarted: usize,
}

/// Run the scenario with the engine dying at write `budget`, then recover with a new engine.
/// Returns `false` once the budget outlasts the whole run.
async fn crash_at(backend: Backend, mode: CrashMode, budget: i64, coverage: &mut Coverage) -> bool {
    let store = Store::new(backend).await;
    let clock = ManualClock::new(START);
    let world = World::default();
    let crashing = Arc::new(CrashStorage::new(Arc::clone(&store.storage), budget, mode));
    {
        let doomed = engine_with(crashing.clone(), config("doomed"), &clock, &world);
        let submitted = doomed
            .submit(submission(effects(), Value::Null).with_idempotency_key("crash"))
            .await;
        if submitted.is_ok() {
            let _ = doomed.run_until_idle().await;
        }
    }
    if !crashing.crashed() {
        return false;
    }
    coverage.crashes += 1;

    let reopened = store.reopen().await;
    clock.advance(TTL + 1);
    let survivor = engine(&reopened, "survivor", &clock, &world);
    let run = survivor
        .submit(submission(effects(), Value::Null).with_idempotency_key("crash"))
        .await
        .expect("resubmit")
        .run
        .id;
    survivor.run_until_idle().await.expect("recover");
    let status = run_record(&survivor, &run).await.status;
    assert!(
        status.is_terminal(),
        "budget {budget} {mode:?}: run left {status:?}"
    );

    for step in ["pure", "idem", "recon"] {
        let task = task_by_step(&survivor, &run, step).await;
        assert!(
            matches!(task.terminal_outcome(), Some(TaskOutcome::Completed { .. })),
            "budget {budget} {mode:?}: {step} ended {:?}",
            task.state
        );
    }
    let restarted = all_commits(&*survivor.reader(), &run)
        .await
        .into_iter()
        .flat_map(|commit| commit.records)
        .any(|record| matches!(record, CommitRecord::Task(task) if task.restarts > 0));
    if restarted {
        coverage.restarted += 1;
    }
    world.with(|world| {
        assert_eq!(
            world.applied.get("i"),
            Some(&1),
            "budget {budget}: idempotent effect"
        );
        assert_eq!(
            world.starts.get("r").map(Vec::len),
            Some(1),
            "budget {budget} {mode:?}: a reconcilable effect started once and reattached"
        );
    });
    let unsafe_task = task_by_step(&survivor, &run, "unsafe").await;
    let charges = world.with(|world| world.charges.get("u").copied().unwrap_or(0));
    assert!(
        charges <= 1,
        "budget {budget} {mode:?}: unsafe effect replayed"
    );
    match unsafe_task.terminal_outcome() {
        Some(TaskOutcome::Completed { .. }) => {
            assert_eq!(charges, 1);
            assert_eq!(status, RunStatus::Completed);
            coverage.unsafe_completed += 1;
        }
        Some(TaskOutcome::Failed { error }) => {
            assert_eq!(error.code, "interrupted");
            assert_eq!(error.class, FailureClass::Ambiguous);
            assert_eq!(status, RunStatus::Failed);
            coverage.interrupted += 1;
        }
        other => panic!("budget {budget} {mode:?}: unsafe ended {other:?}"),
    }
    let tasks = survivor.reader().tasks(&run).await.expect("tasks");
    assert!(
        tasks
            .iter()
            .all(|task| task.status() == TaskStatus::Terminal)
    );
    true
}

async fn recovery_matches_each_effect_class(backend: Backend) {
    for mode in [CrashMode::BeforeStore, CrashMode::AfterStore] {
        let mut coverage = Coverage::default();
        let mut budget = 1;
        while crash_at(backend, mode, budget, &mut coverage).await {
            budget += 1;
            assert!(budget < MAX_CRASH_POINTS, "the scenario never finished");
        }
        assert!(coverage.crashes > 10, "{mode:?}: {coverage:?}");
        assert!(coverage.interrupted > 0, "{mode:?}: {coverage:?}");
        assert!(coverage.unsafe_completed > 0, "{mode:?}: {coverage:?}");
        assert!(coverage.restarted > 0, "{mode:?}: {coverage:?}");
    }
}

async fn repeated_crashes_hit_the_restart_limit(backend: Backend) {
    let store = Store::new(backend).await;
    let clock = ManualClock::new(START);
    let world = World::default();
    let workflow = Workflow::new("loops", vec![plugin("x", "echo", Value::Null)]);
    let run = engine(&store, "first", &clock, &world)
        .submit(submission(workflow, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    // Every incarnation dies on the write that would reserve or finish work.
    for attempt in 0..8 {
        let crashing = Arc::new(CrashStorage::new(
            Arc::clone(&store.storage),
            3,
            CrashMode::AfterStore,
        ));
        clock.advance(TTL + 1);
        let doomed = engine_with(
            crashing,
            config(&format!("crash-{attempt}")),
            &clock,
            &world,
        );
        let _ = doomed.run_until_idle().await;
    }
    clock.advance(TTL + 1);
    let survivor = engine(&store, "survivor", &clock, &world);
    survivor.run_until_idle().await.expect("settle");
    let record = run_record(&survivor, &run).await;
    assert!(record.status.is_terminal());
    let faulted = survivor
        .reader()
        .tasks(&run)
        .await
        .expect("tasks")
        .into_iter()
        .any(|task| matches!(task.terminal_outcome(), Some(TaskOutcome::Faulted { error }) if error.code == "restart_limit"));
    assert!(faulted, "a task cut off past the restart limit faults");
}

both_backends!(
    recovery_matches_each_effect_class,
    repeated_crashes_hit_the_restart_limit,
);
