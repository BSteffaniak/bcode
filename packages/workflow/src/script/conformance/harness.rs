//! The engine, store and clock a scenario drives.

use std::sync::Arc;

use bcode_workflow_models::{
    RunId, SignalKey, Submission, TaskError, TaskOutcome, TaskRecord, TaskState, Workflow,
};
use serde_json::{Value, json};

use super::{Fixtures, GATE_KIND, GATE_SIGNAL, START, Scenario, TTL, registry};
use crate::script::ScriptLimits;
use crate::script::load::load_script_file;
use crate::steps::SCRIPT_KIND;
use crate::testing::{Backend, Store};
use crate::{Engine, EngineConfig, ManualClock};

/// An engine, a store and a clock driving one fixture's scripts.
pub struct Harness<'a> {
    pub fixtures: &'a dyn Fixtures,
    pub limits: ScriptLimits,
    pub store: Store,
    pub clock: ManualClock,
    pub engine: Engine,
    restarts: u32,
}

pub fn engine_config(owner: &str) -> EngineConfig {
    let mut config = EngineConfig::new(owner);
    config.lease_ttl_ms = TTL;
    config.max_idle_passes = 5_000;
    config
}

impl<'a> Harness<'a> {
    pub async fn new(fixtures: &'a dyn Fixtures, backend: Backend, limits: ScriptLimits) -> Self {
        let store = Store::new(backend).await;
        let clock = ManualClock::new(START);
        let engine = Self::build(
            fixtures,
            limits,
            Arc::clone(&store.storage),
            &clock,
            "engine-0",
        );
        Self {
            fixtures,
            limits,
            store,
            clock,
            engine,
            restarts: 0,
        }
    }

    pub fn build(
        fixtures: &dyn Fixtures,
        limits: ScriptLimits,
        storage: Arc<dyn crate::Storage>,
        clock: &ManualClock,
        owner: &str,
    ) -> Engine {
        Engine::builder(storage, engine_config(owner))
            .clock(Arc::new(clock.clone()))
            .registry(registry(fixtures.runtime(), limits))
            .build()
    }

    pub fn file_name(&self) -> String {
        format!("scenario.workflow.{}", self.fixtures.extension())
    }

    /// The script workflow for `scenario`, or `None` when the language cannot express it.
    pub fn workflow(&self, scenario: Scenario) -> Option<Workflow> {
        let source = self.fixtures.source(scenario)?;
        let runtime = self.fixtures.runtime();
        let file = load_script_file(
            runtime.as_ref(),
            "scenario",
            &self.file_name(),
            &source,
            &self.limits,
        )
        .unwrap_or_else(|diagnostics| panic!("{scenario:?} does not load: {diagnostics:#?}"));
        Some(file.document.workflow)
    }

    pub async fn submit(&self, scenario: Scenario, input: Value) -> Option<RunId> {
        let workflow = self.workflow(scenario)?;
        let submitted = self
            .engine
            .submit(Submission::new(workflow, input).with_idempotency_key("scenario"))
            .await
            .unwrap_or_else(|error| panic!("{scenario:?} is refused: {error}"));
        Some(submitted.run.id)
    }

    pub async fn settle(&self) {
        self.engine.run_until_idle().await.expect("run until idle");
    }

    /// Stop the engine cleanly and start another on a reopened store.
    pub async fn restart(&mut self) {
        self.engine.shutdown().await.expect("shutdown");
        self.restarts += 1;
        self.store = self.store.reopen().await;
        self.engine = Self::build(
            self.fixtures,
            self.limits,
            Arc::clone(&self.store.storage),
            &self.clock,
            &format!("engine-{}", self.restarts),
        );
    }

    pub async fn tasks(&self, run: &RunId) -> Vec<TaskRecord> {
        self.engine.reader().tasks(run).await.expect("tasks")
    }

    pub async fn script_task(&self, run: &RunId) -> TaskRecord {
        self.tasks(run)
            .await
            .into_iter()
            .find(|task| task.kind == SCRIPT_KIND)
            .expect("a script task")
    }

    pub async fn children(&self, run: &RunId) -> Vec<TaskRecord> {
        let script = self.script_task(run).await;
        self.tasks(run)
            .await
            .into_iter()
            .filter(|task| task.owner == Some(script.id))
            .collect()
    }

    pub async fn child_keys(&self, run: &RunId) -> Vec<String> {
        let mut keys: Vec<String> = self
            .children(run)
            .await
            .into_iter()
            .filter_map(|task| {
                task.step_key
                    .map(bcode_workflow_models::StepKey::into_inner)
            })
            .collect();
        keys.sort();
        keys
    }

    pub async fn gate(&self, run: &RunId, name: &str) -> TaskRecord {
        self.tasks(run)
            .await
            .into_iter()
            .find(|task| task.kind == GATE_KIND && task.input["input"] == json!(name))
            .unwrap_or_else(|| panic!("no gate {name}"))
    }

    pub async fn open(&self, run: &RunId, name: &str, value: Value) {
        let gate = self.gate(run, name).await;
        self.engine
            .signal(run, gate.id, SignalKey::new(GATE_SIGNAL, name), value)
            .await
            .expect("signal");
    }

    pub async fn outcome(&self, run: &RunId) -> Option<TaskOutcome> {
        self.script_task(run).await.terminal_outcome().cloned()
    }

    pub async fn result(&self, run: &RunId) -> Value {
        match self.outcome(run).await {
            Some(TaskOutcome::Completed { result }) => result,
            other => panic!("the script did not complete: {other:?}"),
        }
    }

    pub async fn failure(&self, run: &RunId) -> TaskError {
        match self.outcome(run).await {
            Some(TaskOutcome::Failed { error }) => error,
            other => panic!("the script did not fail: {other:?}"),
        }
    }

    pub async fn assert_waiting(&self, run: &RunId) {
        let script = self.script_task(run).await;
        assert!(
            matches!(script.state, TaskState::Waiting { .. }),
            "the script should be waiting: {:?}",
            script.state
        );
    }
}

/// Assert no two children of the script share a step key.
pub fn assert_unique(keys: &[String]) {
    let mut unique = keys.to_vec();
    unique.dedup();
    assert_eq!(unique.len(), keys.len(), "duplicate children: {keys:?}");
}
