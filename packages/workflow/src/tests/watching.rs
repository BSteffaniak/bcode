//! Watch streams: gap-free commit sequences and projections that agree with storage.

use std::collections::BTreeMap;
use std::sync::Arc;

use bcode_workflow_models::{Body, Expr, JoinPolicy, MapStep, RunStatus, Step, StepKind, Workflow};
use serde_json::{Value, json};

use super::kinds::World;
use super::support::{Backend, START, Store, engine, plugin, submission};
use crate::ManualClock;
use crate::watch::RunWatch;

fn fan_out() -> Workflow {
    Workflow::new(
        "watched",
        vec![
            plugin("plan", "echo", json!({ "value": [1, 2, 3] })),
            Step::new(
                "work".into(),
                StepKind::Map(MapStep {
                    over: Expr::new("steps.plan.output"),
                    body: Body::Step(Box::new(
                        plugin("w", "echo", Value::Null).with_input("item"),
                    )),
                    join: JoinPolicy::AllSettled,
                    concurrency: Some(2),
                }),
            )
            .with_needs(["plan"]),
        ],
    )
}

async fn watch_streams_a_consistent_sequence(backend: Backend) {
    let store = Store::new(backend).await;
    let clock = ManualClock::new(START);
    let world = World::default();
    let engine = engine(&store, "a", &clock, &world);
    let run = engine
        .submit(submission(fan_out(), Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    let mut live = engine.watch(&run, 0);
    let follower = tokio::spawn(async move {
        let mut seqs = Vec::new();
        loop {
            let commit = live.next().await.expect("next");
            seqs.push(commit.seq);
            if live.view().status.is_some_and(RunStatus::is_terminal) {
                return (seqs, live);
            }
        }
    });
    engine.run_until_idle().await.expect("run");
    let (mut seqs, mut live) = follower.await.expect("follower");
    live.catch_up().await.expect("catch up");
    seqs.extend((seqs.len() as u64 + 1)..=live.view().seq);

    let inspection = engine.inspect(&run).await.expect("inspect");
    let expected: Vec<u64> = (1..=inspection.run.head_seq).collect();
    assert_eq!(
        seqs, expected,
        "commits arrive once each, in order, without gaps"
    );
    let stored: BTreeMap<_, _> = inspection
        .tasks
        .iter()
        .map(|task| (task.id, task.clone()))
        .collect();
    assert_eq!(live.view().tasks, stored);
    assert_eq!(live.view().status, Some(RunStatus::Completed));
    assert_eq!(live.graph(), inspection.graph);
    assert_eq!(live.tree(), inspection.tree);

    // A reader-only watcher replays the same line.
    let mut replay = RunWatch::new(
        Arc::clone(&store.storage) as Arc<dyn crate::StorageReader>,
        run.clone(),
        0,
        None,
        std::time::Duration::from_millis(1),
    );
    assert_eq!(
        replay.catch_up().await.expect("replay") as u64,
        inspection.run.head_seq
    );
    assert_eq!(replay.view(), live.view());

    // Starting later yields only later commits.
    let mut tail = engine.watch(&run, inspection.run.head_seq - 2);
    let first = tail.try_next().await.expect("tail").expect("commit");
    assert_eq!(first.seq, inspection.run.head_seq - 1);
    let graph = &inspection.graph;
    assert!(
        graph
            .nodes
            .iter()
            .any(|node| node.step_key.as_str() == "work[2]")
    );
    assert_eq!(graph.clusters[0].summary.values().sum::<u64>(), 3);
    let tree_root = inspection.tree.root.expect("root");
    assert_eq!(tree_root.children.len(), 2);
}

both_backends!(watch_streams_a_consistent_sequence);
