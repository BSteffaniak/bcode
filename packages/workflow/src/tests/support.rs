//! Test fixtures: engines and workflow builders, plus the shared stores and crash injection.

use std::sync::Arc;

use bcode_workflow_models::{
    Commit, CommitRecord, PluginStep, RunId, RunRecord, RunStatus, Step, StepKind, Submission,
    TaskId, TaskRecord, Timestamp, Workflow,
};
use serde_json::Value;

use super::kinds::{World, test_registry};
use crate::clock::ManualClock;
use crate::storage::{Storage, StorageReader};
pub use crate::testing::{Backend, CrashMode, CrashStorage, Store};
use crate::{Engine, EngineConfig};

pub const START: Timestamp = Timestamp(1_000_000);
pub const TTL: u64 = 10_000;

pub fn config(owner: &str) -> EngineConfig {
    let mut config = EngineConfig::new(owner);
    config.lease_ttl_ms = TTL;
    config.max_idle_passes = 2_000;
    config.watch_poll = std::time::Duration::from_millis(5);
    config
}

pub fn engine_with(
    storage: Arc<dyn Storage>,
    config: EngineConfig,
    clock: &ManualClock,
    world: &World,
) -> Engine {
    Engine::builder(storage, config)
        .clock(Arc::new(clock.clone()))
        .registry(test_registry(world))
        .build()
}

pub fn engine(store: &Store, owner: &str, clock: &ManualClock, world: &World) -> Engine {
    engine_with(Arc::clone(&store.storage), config(owner), clock, world)
}

pub fn plugin(key: &str, op: &str, config: Value) -> Step {
    Step::new(
        key.into(),
        StepKind::Plugin(PluginStep {
            plugin: "test".into(),
            op: op.into(),
            version: 1,
            config,
        }),
    )
}

pub fn submission(workflow: Workflow, input: Value) -> Submission {
    Submission::new(workflow, input)
}

pub async fn run_record(engine: &Engine, run: &RunId) -> RunRecord {
    engine
        .reader()
        .run(run)
        .await
        .expect("read run")
        .expect("run exists")
}

pub async fn root_outcome(engine: &Engine, run: &RunId) -> bcode_workflow_models::TaskOutcome {
    let record = run_record(engine, run).await;
    engine
        .reader()
        .task(run, record.root_task)
        .await
        .expect("read root")
        .expect("root exists")
        .terminal_outcome()
        .cloned()
        .unwrap_or_else(|| panic!("root task of {run} is not terminal"))
}

pub async fn result_of(engine: &Engine, run: &RunId) -> Value {
    match root_outcome(engine, run).await {
        bcode_workflow_models::TaskOutcome::Completed { result } => result,
        other => panic!("run {run} did not complete: {other:?}"),
    }
}

pub async fn status_of(engine: &Engine, run: &RunId) -> RunStatus {
    run_record(engine, run).await.status
}

pub async fn task_by_step(engine: &Engine, run: &RunId, step: &str) -> TaskRecord {
    engine
        .reader()
        .tasks(run)
        .await
        .expect("tasks")
        .into_iter()
        .rev()
        .find(|task| {
            task.step_key
                .as_ref()
                .is_some_and(|key| key.as_str() == step)
        })
        .unwrap_or_else(|| panic!("no task for step {step}"))
}

pub async fn all_commits(reader: &dyn StorageReader, run: &RunId) -> Vec<Commit> {
    reader.commits(run, 0, usize::MAX).await.expect("commits")
}

/// The sequence number of the commit that made each task terminal.
pub async fn terminal_seqs(reader: &dyn StorageReader, run: &RunId) -> Vec<(TaskId, u64)> {
    let mut seqs = Vec::new();
    for commit in all_commits(reader, run).await {
        for record in &commit.records {
            if let CommitRecord::Task(task) = record
                && matches!(
                    task.state,
                    bcode_workflow_models::TaskState::Terminal { .. }
                )
            {
                seqs.push((task.id, commit.seq));
            }
        }
    }
    seqs
}
