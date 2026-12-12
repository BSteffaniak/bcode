//! A conformance suite every [`ScriptRuntime`] runs.
//!
//! A runtime supplies [`Fixtures`]: itself, its file extension, and one script per
//! [`Scenario`] written in its language to the scenario's contract. Each scenario function runs
//! its script in a real [`Engine`] over the chosen [`Backend`] with a [`ManualClock`], drives it
//! through restarts, crashes and signals, and asserts on the committed outcome, the children it
//! created and their keys. [`script_conformance_tests!`](crate::script_conformance_tests)
//! generates a test per scenario and backend.
//!
//! Scripts reach three test task kinds through `wf.step`:
//!
//! * [`ECHO_KIND`] completes with its input;
//! * [`FAIL_KIND`] fails with the terminal code `boom`;
//! * [`GATE_KIND`] parks until the signal [`GATE_SIGNAL`] keyed by its input (a string)
//!   arrives, then completes with the signal's value.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bcode_workflow_models::{
    ClusterKind, DiscoveryRoot, EdgeKind, Format, NodeStatus, Readiness, RootKind, RunId,
    SignalKey, Submission, TaskError, TaskOutcome, TaskRecord, TaskState, Timestamp, Workflow,
};
use serde_json::{Value, json};

use super::load::load_script_file;
use super::{ScriptKind, ScriptLimits, ScriptRuntime, ScriptRuntimes, ScriptSource};
use crate::catalog::{DiscoveryRequest, discover};
use crate::hash::definition_ref;
use crate::registry::{PhaseResult, TaskKind, TaskRegistry};
use crate::representation;
use crate::runtime::TaskRuntime;
use crate::steps::SCRIPT_KIND;
use crate::testing::{Backend, CrashMode, CrashStorage, Store};
use crate::{CelEvaluator, Clock, Engine, EngineConfig, ManualClock};

/// A test kind that completes with its input.
pub const ECHO_KIND: &str = "conformance.echo";
/// A test kind that fails with the terminal code `boom`.
pub const FAIL_KIND: &str = "conformance.fail";
/// A test kind that parks on [`GATE_SIGNAL`] keyed by its input.
pub const GATE_KIND: &str = "conformance.gate";
/// The signal that opens a gate.
pub const GATE_SIGNAL: &str = "open";
/// The definition [`Scenario::Call`] calls: it doubles its input.
pub const CHILD_WORKFLOW: &str = "conformance-child";
/// The TOML definition [`Scenario::StaticDefinition`] must export as data.
pub const STATIC_TOML: &str = r#"name = "conformance-static"
description = "A static definition exported by a script"
output_from = "steps.second.output"

[[steps]]
key = "first"
kind = "conformance.echo"
input = "input"

[[steps]]
key = "second"
kind = "conformance.echo"
needs = ["first"]
input = "steps.first.output + 1"
"#;

const START: Timestamp = Timestamp(1_000_000);
const TTL: u64 = 10_000;
const CRASH_BUDGETS: i64 = 200;

/// A scenario's script contract. `ECHO`, `FAIL` and `GATE` stand for [`ECHO_KIND`],
/// [`FAIL_KIND`] and [`GATE_KIND`]; `await h` means awaiting a handle in the language's way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scenario {
    /// `a = await wf.step(ECHO, 1)`, then `b = await wf.step(ECHO, a + 1)`; return `[a, b]`.
    Sequential,
    /// Return `await wf.all([wf.step(GATE, "a"), wf.step(GATE, "b"), wf.step(GATE, "c")])`.
    FanOutAll,
    /// Await `wf.all([wf.step(FAIL, "x"), wf.step(GATE, "slow")])`, catch the error and return
    /// its `code`.
    AllFailsFast,
    /// Return `await wf.any([wf.step(GATE, "a"), wf.step(GATE, "b")])`.
    Any,
    /// Return `await wf.allSettled([wf.step(ECHO, 1), wf.step(FAIL, "x")])` (`all_settled` in
    /// languages without camel case).
    AllSettled,
    /// Await `wf.step(ECHO, 1)`, `wf.step(ECHO, 2, { key: "named" })` and `wf.step(ECHO, 3)` in
    /// turn; return `"ok"`.
    Keys,
    /// Read `phase = wf.document("phase").get()`, then set it to `1`. When `phase` was unset,
    /// await `wf.step(GATE, "g")`; otherwise await `wf.step(ECHO, "e")`. Return `"unreachable"`.
    Reordered,
    /// Read and set `phase` as [`Self::Reordered`] does. When it was unset, start
    /// `wf.step(GATE, "g", { key: "gate" })` then `wf.step(ECHO, "e", { key: "echo" })`;
    /// otherwise start them the other way round. Return `await wf.all([first, second])`.
    ReorderedExplicit,
    /// `v = await wf.wait("approval", { key: "approve" })`, then `await wf.sleep(5000)`;
    /// return `{ v: v, slept: wf.now() }`.
    WaitAndSleep,
    /// `wf.log("hello")`; `n = wf.now()`; set `wf.document("note")` to `{ n: wf.input.n }`;
    /// return `{ input: wf.input, params: wf.params, now: n, doc: wf.document("note").get() }`.
    Context,
    /// Return `await wf.map([1, 2, 3], x => wf.step(ECHO, x * 10))`.
    MapFunction,
    /// Return `await wf.map([1, 2], { body: { step: { key: "e", kind: ECHO, input: "item" } },
    /// join: "fail_fast" })`.
    MapSpec,
    /// Return `await wf.call(CHILD_WORKFLOW, 5)`.
    Call,
    /// Await `wf.step(ECHO, n)` for `n` in 1, 2, 3 in turn; return `"done"`.
    RerunLimit,
    /// Throw an error whose message contains `nope`.
    Thrown,
    /// Loop forever without calling `wf`.
    TimeLimit,
    /// Allocate memory without bound.
    MemoryLimit,
    /// Try every way the language offers to reach the filesystem, network, processes, module
    /// loading, dynamic code loading, ambient time and randomness. Return a string listing the
    /// names of those that worked, joined by `,`: empty when the sandbox holds.
    Sandbox,
    /// Await something that is not a `wf` handle and never settles. Languages that cannot
    /// express this return no source.
    Stalled,
    /// Export the outline `[{ key: "lint", kind: "agent" }, { key: "approve", kind: "wait",
    /// needs: ["lint"] }]` and an entry point returning `null`.
    Outline,
    /// Export [`STATIC_TOML`]'s definition as the data `workflow`, and no entry point.
    StaticDefinition,
}

/// What a runtime under test supplies.
pub trait Fixtures: Send + Sync {
    /// The runtime.
    fn runtime(&self) -> Arc<dyn ScriptRuntime>;
    /// The extension of script files, without the dot.
    fn extension(&self) -> &'static str;
    /// The script for `scenario`; `None` when the language cannot express it.
    fn source(&self, scenario: Scenario) -> Option<String>;
}

/// Engine limits for most scenarios: generous, but short enough that a runaway script fails
/// the test quickly.
#[must_use]
pub const fn test_limits() -> ScriptLimits {
    ScriptLimits {
        max_execution: Duration::from_secs(5),
        max_memory_bytes: 32 * 1024 * 1024,
        max_stack_bytes: 1024 * 1024,
        max_executions: 100,
    }
}

struct Echo;

#[async_trait]
impl TaskKind for Echo {
    fn name(&self) -> &'static str {
        ECHO_KIND
    }

    async fn run_phase(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        let input = runtime.input()["input"].clone();
        runtime.complete(input).await
    }
}

struct Fail;

#[async_trait]
impl TaskKind for Fail {
    fn name(&self) -> &'static str {
        FAIL_KIND
    }

    async fn run_phase(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        Err(TaskError::terminal("boom", format!("failed on {}", runtime.input()["input"])).into())
    }
}

struct Gate;

#[async_trait]
impl TaskKind for Gate {
    fn name(&self) -> &'static str {
        GATE_KIND
    }

    async fn run_phase(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        let name = runtime.input()["input"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let key = SignalKey::new(GATE_SIGNAL, name);
        if runtime.checkpoint().is_null() {
            return runtime.sleep(None, vec![key], json!("open")).await;
        }
        let value = runtime
            .signal(&key)
            .await?
            .and_then(|signal| signal.value)
            .unwrap_or(Value::Null);
        runtime.complete(value).await
    }
}

/// A registry with the built-in kinds, the test kinds and a script kind for `runtime`.
#[must_use]
pub fn registry(runtime: Arc<dyn ScriptRuntime>, limits: ScriptLimits) -> TaskRegistry {
    let mut runtimes = ScriptRuntimes::new();
    runtimes.register(runtime);
    let mut registry = TaskRegistry::with_builtins();
    registry
        .register(Arc::new(ScriptKind::new(runtimes).with_limits(limits)))
        .register(Arc::new(Echo))
        .register(Arc::new(Fail))
        .register(Arc::new(Gate));
    registry
}

/// An engine, a store and a clock driving one fixture's scripts.
struct Harness<'a> {
    fixtures: &'a dyn Fixtures,
    limits: ScriptLimits,
    store: Store,
    clock: ManualClock,
    engine: Engine,
    restarts: u32,
}

fn engine_config(owner: &str) -> EngineConfig {
    let mut config = EngineConfig::new(owner);
    config.lease_ttl_ms = TTL;
    config.max_idle_passes = 5_000;
    config
}

impl<'a> Harness<'a> {
    async fn new(fixtures: &'a dyn Fixtures, backend: Backend, limits: ScriptLimits) -> Self {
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

    fn build(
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

    fn file_name(&self) -> String {
        format!("scenario.workflow.{}", self.fixtures.extension())
    }

    /// The script workflow for `scenario`, or `None` when the language cannot express it.
    fn workflow(&self, scenario: Scenario) -> Option<Workflow> {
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

    async fn submit(&self, scenario: Scenario, input: Value) -> Option<RunId> {
        let workflow = self.workflow(scenario)?;
        let submitted = self
            .engine
            .submit(Submission::new(workflow, input).with_idempotency_key("scenario"))
            .await
            .unwrap_or_else(|error| panic!("{scenario:?} is refused: {error}"));
        Some(submitted.run.id)
    }

    async fn settle(&self) {
        self.engine.run_until_idle().await.expect("run until idle");
    }

    /// Stop the engine cleanly and start another on a reopened store.
    async fn restart(&mut self) {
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

    async fn tasks(&self, run: &RunId) -> Vec<TaskRecord> {
        self.engine.reader().tasks(run).await.expect("tasks")
    }

    async fn script_task(&self, run: &RunId) -> TaskRecord {
        self.tasks(run)
            .await
            .into_iter()
            .find(|task| task.kind == SCRIPT_KIND)
            .expect("a script task")
    }

    async fn children(&self, run: &RunId) -> Vec<TaskRecord> {
        let script = self.script_task(run).await;
        self.tasks(run)
            .await
            .into_iter()
            .filter(|task| task.owner == Some(script.id))
            .collect()
    }

    async fn child_keys(&self, run: &RunId) -> Vec<String> {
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

    async fn gate(&self, run: &RunId, name: &str) -> TaskRecord {
        self.tasks(run)
            .await
            .into_iter()
            .find(|task| task.kind == GATE_KIND && task.input["input"] == json!(name))
            .unwrap_or_else(|| panic!("no gate {name}"))
    }

    async fn open(&self, run: &RunId, name: &str, value: Value) {
        let gate = self.gate(run, name).await;
        self.engine
            .signal(run, gate.id, SignalKey::new(GATE_SIGNAL, name), value)
            .await
            .expect("signal");
    }

    async fn outcome(&self, run: &RunId) -> Option<TaskOutcome> {
        self.script_task(run).await.terminal_outcome().cloned()
    }

    async fn result(&self, run: &RunId) -> Value {
        match self.outcome(run).await {
            Some(TaskOutcome::Completed { result }) => result,
            other => panic!("the script did not complete: {other:?}"),
        }
    }

    async fn failure(&self, run: &RunId) -> TaskError {
        match self.outcome(run).await {
            Some(TaskOutcome::Failed { error }) => error,
            other => panic!("the script did not fail: {other:?}"),
        }
    }

    async fn assert_waiting(&self, run: &RunId) {
        let script = self.script_task(run).await;
        assert!(
            matches!(script.state, TaskState::Waiting { .. }),
            "the script should be waiting: {:?}",
            script.state
        );
    }
}

/// Assert no two children of the script share a step key.
fn assert_unique(keys: &[String]) {
    let mut unique = keys.to_vec();
    unique.dedup();
    assert_eq!(unique.len(), keys.len(), "duplicate children: {keys:?}");
}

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

/// [`Scenario::Outline`]: the runtime reports the declared outline, and discovery projects it
/// as a cluster under the script's node.
///
/// # Panics
///
/// * When the outline is missing or projected wrongly.
pub fn outline(fixtures: &dyn Fixtures) {
    let Some(source) = fixtures.source(Scenario::Outline) else {
        return;
    };
    let runtime = fixtures.runtime();
    let file_name = format!("outlined.workflow.{}", fixtures.extension());
    let module = runtime
        .load(
            &ScriptSource::new(file_name.clone(), source.clone()),
            &test_limits(),
        )
        .expect("load");
    let declared = runtime.outline(&module).expect("an outline");
    let keys: Vec<(&str, &str)> = declared
        .steps
        .iter()
        .map(|step| (step.key.as_str(), step.kind.as_str()))
        .collect();
    assert_eq!(keys, [("lint", "agent"), ("approve", "wait")]);
    assert_eq!(declared.steps[1].needs, ["lint"]);

    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join(&file_name), &source).expect("write");
    let catalog = discover_in(dir.path(), fixtures);
    let entry = catalog.runnable("outlined").unwrap_or_else(|| {
        panic!("a runnable entry: {catalog:#?}");
    });
    assert_eq!(entry.language.as_deref(), Some(runtime.language()));
    let graph = entry.outline.as_ref().expect("an outline graph");
    let nodes: Vec<&str> = graph
        .nodes
        .iter()
        .map(|node| node.step_key.as_str())
        .collect();
    assert_eq!(nodes, ["main", "main/lint", "main/approve"]);
    assert!(
        graph
            .nodes
            .iter()
            .all(|node| node.status == NodeStatus::Planned)
    );
    assert_eq!(graph.clusters.len(), 1);
    assert_eq!(graph.clusters[0].kind, ClusterKind::Script);
    assert!(graph.edges.iter().any(|edge| edge.kind == EdgeKind::Needs
        && edge.from.as_str() == "main/lint"
        && edge.to.as_str() == "main/approve"));
}

fn discover_in(dir: &Path, fixtures: &dyn Fixtures) -> bcode_workflow_models::Catalog {
    let mut scripts = ScriptRuntimes::new();
    scripts.register(fixtures.runtime());
    let request = DiscoveryRequest {
        roots: vec![DiscoveryRoot {
            path: dir.to_path_buf(),
            kind: RootKind::Workspace,
            tier: 0,
        }],
        scripts,
        script_limits: test_limits(),
        ..DiscoveryRequest::default()
    };
    discover(&request, &CelEvaluator::default())
}

/// [`Scenario::StaticDefinition`]: an exported definition reads exactly like its TOML, has the
/// same content hash, and round-trips through the canonical model.
///
/// # Panics
///
/// * When the exported definition differs from [`STATIC_TOML`]'s.
pub fn static_definition(fixtures: &dyn Fixtures) {
    let Some(source) = fixtures.source(Scenario::StaticDefinition) else {
        return;
    };
    let toml = representation::parse(STATIC_TOML, Format::Toml).expect("toml");
    let dir = tempfile::tempdir().expect("tempdir");
    let file_name = format!("conformance-static.workflow.{}", fixtures.extension());
    std::fs::write(dir.path().join(&file_name), &source).expect("write");
    let catalog = discover_in(dir.path(), fixtures);
    let entry = catalog
        .named("conformance-static")
        .next()
        .unwrap_or_else(|| panic!("an entry: {catalog:#?}"));
    assert_eq!(
        entry.readiness,
        Readiness::Ready,
        "{:#?}",
        entry.diagnostics
    );
    let exported = entry.definition.clone().expect("a definition");
    assert_eq!(exported, toml.workflow);
    assert_eq!(entry.hash.as_deref(), Some(toml.hash().as_str()));
    for format in Format::ALL {
        let text = representation::to_string(&exported, format).expect("write");
        let back = representation::parse(&text, format).expect("read back");
        assert_eq!(back.workflow, exported, "{format}");
    }
}

/// Generate a test per conformance scenario and backend for the [`Fixtures`] that `$fixtures`
/// evaluates to. The calling crate needs `tokio` with the `macros` and `rt` features.
#[macro_export]
macro_rules! script_conformance_tests {
    ($fixtures:expr) => {
        $crate::script_conformance_tests!(@backends $fixtures;
            sequential fan_out_all crash_reattaches all_fails_fast any all_settled keys
            reordered_fails reordered_explicit wait_and_sleep context map_function map_spec call
            rerun_limit thrown time_limit memory_limit sandbox stalled);

        #[test]
        fn outline() {
            $crate::script::conformance::outline(&$fixtures);
        }

        #[test]
        fn static_definition() {
            $crate::script::conformance::static_definition(&$fixtures);
        }
    };
    (@backends $fixtures:expr; $($scenario:ident)*) => {
        mod memory {
            #[allow(unused_imports)]
            use super::*;
            $(
                #[tokio::test]
                async fn $scenario() {
                    $crate::script::conformance::$scenario(
                        &$fixtures,
                        $crate::testing::Backend::Memory,
                    )
                    .await;
                }
            )*
        }
        mod sqlite {
            #[allow(unused_imports)]
            use super::*;
            $(
                #[tokio::test]
                async fn $scenario() {
                    $crate::script::conformance::$scenario(
                        &$fixtures,
                        $crate::testing::Backend::Sqlite,
                    )
                    .await;
                }
            )*
        }
    };
}
