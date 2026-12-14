//! Several engines on one `SQLite` file: concurrent admission, per-run ownership and fencing.

use std::sync::Arc;

use bcode_workflow_models::{
    CommitAuthor, CommitRecord, Lease, RunId, RunStatus, SignalKey, Step, StepKind,
    TimeoutBehavior, WaitStep, Workflow,
};
use serde_json::{Value, json};

use super::kinds::World;
use super::support::{
    Backend, START, Store, TTL, all_commits, engine, plugin, run_record, submission, task_by_step,
};
use crate::error::Refusal;
use crate::storage::{Authority, CommitBatch, CommitOutcome, StorageReader};
use crate::{EngineError, ManualClock};

fn gate() -> Workflow {
    Workflow::new(
        "gate",
        vec![Step::new(
            "gate".into(),
            StepKind::Wait(WaitStep {
                signal: "approval".into(),
                signal_key: None,
                schema: Some(bcode_workflow_models::Schema(serde_json::json!({}))),
                prompt: None,
                on_timeout: TimeoutBehavior::Fail,
            }),
        )],
    )
    .with_output_from("steps.gate.output")
}

/// Every owner-authored commit was written under the most recently acquired lease.
async fn assert_fenced(reader: &dyn StorageReader, run: &RunId) {
    let mut current: Option<(String, u64)> = None;
    for commit in all_commits(reader, run).await {
        for record in &commit.records {
            if let CommitRecord::LeaseAcquired { owner, epoch } = record {
                if let Some((_, previous)) = &current {
                    assert!(epoch > previous, "epochs only grow");
                }
                current = Some((owner.to_string(), *epoch));
            }
        }
        if let CommitAuthor::Owner { owner, epoch } = &commit.author {
            assert_eq!(
                current.as_ref(),
                Some(&(owner.to_string(), *epoch)),
                "commit {} of {run} was written without the current lease",
                commit.seq
            );
        }
    }
}

// Engines in separate processes never share a thread; a multi-thread runtime keeps one
// engine's blocking busy-wait from starving the other's open transaction.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn engines_admit_and_drive_runs_concurrently() {
    let store = Store::new(Backend::Sqlite).await;
    let other = store.reopen().await;
    let clock = ManualClock::new(START);
    let world = World::default();
    let a = engine(&store, "a", &clock, &world);
    let b = engine(&other, "b", &clock, &world);
    let workflow = Workflow::new(
        "pair",
        vec![
            plugin("x", "echo", json!({ "value": 1 })),
            plugin("y", "echo", Value::Null)
                .with_needs(["x"])
                .with_input("steps.x.output + 1"),
        ],
    )
    .with_output_from("steps.y.output");
    // Each engine runs on its own task, as it would in its own process.
    let drive = |engine: crate::Engine| {
        let workflow = workflow.clone();
        tokio::spawn(async move {
            let runs = futures::future::join_all((0..3).map(|index| {
                let engine = engine.clone();
                let workflow = workflow.clone();
                async move {
                    engine
                        .submit(submission(workflow, json!(index)))
                        .await
                        .expect("submit")
                        .run
                        .id
                }
            }))
            .await;
            engine.run_until_idle().await.expect("drive");
            runs
        })
    };
    let (runs_a, runs_b) = tokio::join!(drive(a.clone()), drive(b.clone()));
    let (runs_a, runs_b) = (runs_a.expect("a"), runs_b.expect("b"));
    for (runs, owner) in [(&runs_a, "a"), (&runs_b, "b")] {
        for run in runs {
            let record = run_record(&a, run).await;
            assert_eq!(record.status, RunStatus::Completed);
            assert_eq!(record.lease.expect("lease").owner.as_str(), owner);
            assert_fenced(&*a.reader(), run).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn takeover_waits_for_expiry_and_fences_the_stale_owner() {
    let store = Store::new(Backend::Sqlite).await;
    let other = store.reopen().await;
    let clock = ManualClock::new(START);
    let world = World::default();
    let a = engine(&store, "a", &clock, &world);
    let b = engine(&other, "b", &clock, &world);
    let run = a
        .submit(submission(gate(), Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    a.run_until_idle().await.expect("park");
    let a_lease = Lease {
        owner: "a".into(),
        epoch: 1,
    };

    b.run_until_idle().await.expect("b defers");
    assert_eq!(b.owned_runs().await, Vec::<RunId>::new());
    assert!(
        !b.acquire(&run).await.expect("acquire"),
        "a live lease is not taken"
    );

    clock.advance(TTL);
    b.run_until_idle().await.expect("b takes over");
    assert_eq!(b.owned_runs().await, vec![run.clone()]);
    assert_eq!(
        run_record(&b, &run).await.lease.expect("lease").token(),
        Lease {
            owner: "b".into(),
            epoch: 2
        }
    );

    let stale = other
        .storage
        .commit(CommitBatch {
            run_id: run.clone(),
            authority: Authority::Lease(a_lease),
            preconditions: Vec::new(),
            records: vec![CommitRecord::SessionDetached],
            deliveries: Vec::new(),
            at: crate::Clock::now(&clock),
        })
        .await
        .expect("commit");
    assert!(matches!(
        stale,
        CommitOutcome::Refused(Refusal::StaleLease { .. })
    ));
    let edit = a
        .edit_plan(
            &run,
            bcode_workflow_models::PlanEdit {
                target: None,
                ops: Vec::new(),
            },
        )
        .await;
    assert!(matches!(edit, Err(EngineError::NotOwner(_))), "{edit:?}");
    a.run_until_idle().await.expect("a notices");
    assert_eq!(a.owned_runs().await, Vec::<RunId>::new());

    let gate = task_by_step(&b, &run, "gate").await;
    a.signal(
        &run,
        gate.id,
        SignalKey::new("approval", "gate"),
        json!("ok"),
    )
    .await
    .expect("any engine may signal");
    b.run_until_idle().await.expect("finish");
    let record = run_record(&b, &run).await;
    assert_eq!(record.status, RunStatus::Completed);
    assert_fenced(&*b.reader(), &run).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn released_runs_are_driven_by_exactly_one_engine_at_a_time() {
    let store = Store::new(Backend::Sqlite).await;
    let clock = ManualClock::new(START);
    let world = World::default();
    let first = engine(&store, "first", &clock, &world);
    let workflow = Workflow::new(
        "chain",
        (0..4)
            .map(|index| {
                let step = plugin(&format!("s{index}"), "echo", json!({ "value": index }));
                if index == 0 {
                    step
                } else {
                    step.with_needs([format!("s{}", index - 1)])
                }
            })
            .collect(),
    );
    let mut runs = Vec::new();
    for index in 0..6 {
        runs.push(
            first
                .submit(submission(workflow.clone(), json!(index)))
                .await
                .expect("submit")
                .run
                .id,
        );
    }
    first.shutdown().await.expect("release");
    let engines: Vec<crate::Engine> = futures::future::join_all((0..3).map(|index| {
        let store = store.clone();
        let clock = clock.clone();
        let world = world.clone();
        async move {
            let handle = store.reopen().await;
            engine(&handle, &format!("e{index}"), &clock, &world)
        }
    }))
    .await;
    let handles: Vec<_> = engines
        .iter()
        .cloned()
        .map(|engine| tokio::spawn(async move { engine.run_until_idle().await }))
        .collect();
    for handle in handles {
        handle.await.expect("join").expect("drive");
    }
    let reader: Arc<dyn StorageReader> = engines[0].reader();
    for run in &runs {
        assert_eq!(
            run_record(&engines[0], run).await.status,
            RunStatus::Completed
        );
        assert_fenced(&*reader, run).await;
    }
}
