//! A conformance suite every [`ScriptRuntime`] runs.
//!
//! A runtime supplies [`Fixtures`]: itself, its file extension, and one script per
//! [`Scenario`] written in its language to the scenario's contract. Each scenario function that
//! takes a [`Backend`] runs its script in a real [`Engine`] over it with a [`ManualClock`],
//! drives it as the scenario needs, such as through restarts, crashes and signals, and asserts
//! on what was committed. The others only load or discover scripts.
//! [`script_conformance_tests!`](crate::script_conformance_tests) generates a test per function,
//! and per backend for those that take one.
//!
//! Scripts reach three test task kinds through `wf.step`:
//!
//! * [`ECHO_KIND`] completes with its input;
//! * [`FAIL_KIND`] fails with the terminal code `boom`;
//! * [`GATE_KIND`] parks until the signal [`GATE_SIGNAL`] keyed by its input (a string)
//!   arrives, then completes with the signal's value.

mod discovery;
mod harness;
mod scenarios;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bcode_workflow_models::{SignalKey, TaskError, Timestamp};
use serde_json::{Value, json};

pub use self::discovery::{discovery_is_bounded, outline, static_definition};
pub use self::scenarios::{
    all_fails_fast, all_settled, any, call, concurrent_keyed, concurrent_unkeyed, context,
    crash_reattaches, fan_out_all, imitated_limit, keys, map_function, map_spec, memory_limit,
    outline_in_live_graph, reordered_explicit, reordered_fails, rerun_limit, sandbox, sequential,
    stalled, swallowed_memory_limit, swallowed_time_limit, thrown, time_limit, wait_and_sleep,
};
use super::{ScriptKind, ScriptLimits, ScriptRuntime, ScriptRuntimes};
use crate::registry::{PhaseResult, TaskKind, TaskRegistry};
use crate::runtime::TaskRuntime;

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
    /// Run two branches concurrently, as the language allows (two async functions under
    /// `Promise.all`). Branch `n` (1 and 2) awaits `wf.step(GATE, "g<n>")`, reads
    /// `at = wf.now()`, then awaits `wf.step(ECHO, value)` on the gate's value; when
    /// `wf.input.keyed` is true it passes `{ key: "at<n>" }` to `wf.now` and
    /// `{ key: "echo<n>" }` to `wf.step`. Each branch returns `{ value, at }`; return both
    /// branches' results. Languages without concurrent branches return no source.
    ConcurrentBranches,
    /// Loop forever inside every construct the language has for catching errors, swallowing
    /// what they catch, then return `"survived"`.
    SwallowedTimeLimit,
    /// Allocate small values without bound inside every construct the language has for catching
    /// errors, swallowing what they catch, drop what was allocated and return `"survived"`.
    SwallowedMemoryLimit,
    /// Throw and catch errors whose messages read like limit errors (`out of memory`,
    /// `interrupted`, `not enough memory`, the time limit's message), then throw one uncaught
    /// whose message contains `imitated`.
    ImitatedLimit,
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
    /// Loop forever at module scope; export an entry point after the loop.
    ModuleTimeLimit,
    /// Allocate memory without bound at module scope; export an entry point after the loop.
    ModuleMemoryLimit,
    /// Export an `outline` of 20000 steps keyed `step-<i>`, kind `agent`, all labelled with
    /// one string of 60 `x` characters, and an entry point returning `null`.
    ModuleLargeExport,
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

/// Script limits for most scenarios: generous, but short enough that a runaway script fails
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

/// Generate a test per conformance scenario and backend for the [`Fixtures`] that `$fixtures`
/// evaluates to. The calling crate needs `tokio` with the `macros` and `rt` features.
#[macro_export]
macro_rules! script_conformance_tests {
    ($fixtures:expr) => {
        $crate::script_conformance_tests!(@backends $fixtures;
            sequential fan_out_all crash_reattaches all_fails_fast any all_settled keys
            reordered_fails reordered_explicit wait_and_sleep context map_function map_spec call
            concurrent_keyed concurrent_unkeyed outline_in_live_graph rerun_limit thrown time_limit memory_limit
            swallowed_time_limit
            swallowed_memory_limit imitated_limit sandbox stalled);

        #[test]
        fn outline() {
            $crate::script::conformance::outline(&$fixtures);
        }

        #[test]
        fn static_definition() {
            $crate::script::conformance::static_definition(&$fixtures);
        }

        #[test]
        fn discovery_is_bounded() {
            $crate::script::conformance::discovery_is_bounded(&$fixtures);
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
