//! Test-only task kinds and the outside world their effects reach.
//!
//! Plugin steps `test.<op>` run these kinds with input `{ "input": ..., "config": ... }`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bcode_workflow_models::{
    EffectClass, FailureClass, JoinPolicy, SignalKey, TaskError, TaskOutcome, WakeReason,
};
use serde_json::{Value, json};

use crate::registry::{PhaseResult, TaskKind, TaskRegistry};
use crate::runtime::{ChildSpec, NextState, TaskRuntime};

/// External state reached by test effects. Survives engine restarts.
#[derive(Debug, Clone, Default)]
pub struct World {
    inner: Arc<Mutex<WorldState>>,
}

#[derive(Debug, Default)]
pub struct WorldState {
    /// Idempotent applications: calls per key. The effect itself is a set insert.
    pub applied_calls: BTreeMap<String, u32>,
    /// Keys the idempotent effect has changed.
    pub applied: BTreeMap<String, u32>,
    /// Unsafe charges per key.
    pub charges: BTreeMap<String, u32>,
    /// Reconcilable operations started, per task key, and the handles they used.
    pub starts: BTreeMap<String, Vec<String>>,
    pub next_handle: u64,
    /// Phases run per key, of any kind.
    pub phases: BTreeMap<String, u32>,
}

impl World {
    pub fn with<R>(&self, read: impl FnOnce(&mut WorldState) -> R) -> R {
        read(&mut self.inner.lock().expect("world lock"))
    }
}

pub fn test_registry(world: &World) -> TaskRegistry {
    let mut registry = TaskRegistry::with_builtins();
    registry
        .register(Arc::new(Echo))
        .register(Arc::new(Fail))
        .register(Arc::new(Park))
        .register(Arc::new(Join))
        .register(Arc::new(Stall))
        .register(Arc::new(Panics))
        .register(Arc::new(Hang))
        .register(Arc::new(UntilAborted {
            world: world.clone(),
        }))
        .register(Arc::new(WaitOwner))
        .register(Arc::new(Effect {
            world: world.clone(),
        }));
    registry
}

fn config(runtime: &TaskRuntime) -> &Value {
    &runtime.input()["config"]
}

/// `test.echo`: completes with `{ "input": input, "config": config }`'s input, or with the
/// config's `value` when present.
struct Echo;

#[async_trait]
impl TaskKind for Echo {
    fn name(&self) -> &'static str {
        "test.echo"
    }

    async fn run_phase(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        let result = config(runtime)
            .get("value")
            .cloned()
            .unwrap_or_else(|| runtime.input()["input"].clone());
        runtime.complete(result).await
    }
}

/// `test.fail`: fails with `config.class` until `config.succeed_after` retries were used.
struct Fail;

#[async_trait]
impl TaskKind for Fail {
    fn name(&self) -> &'static str {
        "test.fail"
    }

    async fn run_phase(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        let config = config(runtime).clone();
        let succeed_after = config["succeed_after"].as_u64().unwrap_or(u64::MAX);
        if u64::from(runtime.record().attempt) >= succeed_after {
            return runtime
                .complete(json!({ "attempt": runtime.record().attempt }))
                .await;
        }
        let class = match config["class"].as_str() {
            Some("transient") => FailureClass::Transient,
            Some("ambiguous") => FailureClass::Ambiguous,
            _ => FailureClass::Terminal,
        };
        Err(TaskError::new(class, "test_failure", "configured to fail").into())
    }
}

/// `test.park`: sleeps on signal `test.go/<config.key or "go">`, optionally with
/// `config.timeout_ms`, then completes with the value or `{ "woke": <wake reason> }`.
struct Park;

#[async_trait]
impl TaskKind for Park {
    fn name(&self) -> &'static str {
        "test.park"
    }

    async fn run_phase(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        let config = config(runtime).clone();
        let key = SignalKey::new("test.go", config["key"].as_str().unwrap_or("go"));
        if runtime.checkpoint().is_null() {
            let until = config["timeout_ms"]
                .as_u64()
                .map(|timeout| runtime.now().plus_millis(timeout));
            return runtime.sleep(until, vec![key], json!("parked")).await;
        }
        match runtime.record().state.wake() {
            Some(WakeReason::Signal { .. }) => {
                let value = runtime
                    .signal(&key)
                    .await?
                    .and_then(|signal| signal.value)
                    .unwrap_or(Value::Null);
                runtime.complete(value).await
            }
            other => runtime.complete(json!({ "woke": other })).await,
        }
    }
}

/// `test.join`: creates `config.children` (`{kind, config}`), waits with `config.policy`, then
/// completes with their outcome statuses. With `config.finish_early`, it commits its outcome
/// right after creating its children, exercising the `completing` hold.
struct Join;

#[async_trait]
impl TaskKind for Join {
    fn name(&self) -> &'static str {
        "test.join"
    }

    async fn run_phase(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        let config = config(runtime).clone();
        if runtime.checkpoint().is_null() {
            let policy: JoinPolicy =
                serde_json::from_value(config["policy"].clone()).unwrap_or_default();
            let finish_early = config["finish_early"].as_bool().unwrap_or(false);
            let children: Vec<Value> = config["children"].as_array().cloned().unwrap_or_default();
            let prefix = runtime
                .record()
                .step_key
                .as_ref()
                .map_or_else(|| "join".to_owned(), ToString::to_string);
            return runtime
                .commit(move |tx, _| {
                    let mut ids = Vec::new();
                    for (index, child) in children.iter().enumerate() {
                        let spec = ChildSpec::new(
                            child["kind"].as_str().unwrap_or("test.echo"),
                            json!({ "input": child["input"], "config": child["config"] }),
                        )
                        .with_step_key(format!("{prefix}/c{index}"));
                        ids.push(tx.create_child(spec));
                    }
                    Ok(Some(if finish_early {
                        NextState::Finish(TaskOutcome::Completed {
                            result: json!("early"),
                        })
                    } else {
                        NextState::Wait {
                            on: ids.clone(),
                            policy,
                            checkpoint: json!({ "phase": "joined", "on": ids }),
                        }
                    }))
                })
                .await;
        }
        let ids: Vec<bcode_workflow_models::TaskId> =
            serde_json::from_value(runtime.checkpoint()["on"].clone()).unwrap_or_default();
        let ended = match runtime.record().state.wake() {
            Some(WakeReason::Tasks { ended }) => ended.clone(),
            _ => ids.clone(),
        };
        let outcomes = runtime.outcomes(&ended).await?;
        let statuses: Vec<&str> = outcomes.iter().map(TaskOutcome::status_name).collect();
        runtime.complete(json!(statuses)).await
    }
}

/// `test.stall`: returns without committing anything.
struct Stall;

#[async_trait]
impl TaskKind for Stall {
    fn name(&self) -> &'static str {
        "test.stall"
    }

    async fn run_phase(&self, _runtime: &mut TaskRuntime) -> PhaseResult {
        Ok(())
    }
}

/// `test.panic`: panics.
struct Panics;

#[async_trait]
impl TaskKind for Panics {
    fn name(&self) -> &'static str {
        "test.panic"
    }

    async fn run_phase(&self, _runtime: &mut TaskRuntime) -> PhaseResult {
        panic!("test kind panicked");
    }
}

/// `test.hang`: one phase that holds until the clock reaches `config.until` (forever when
/// absent), then completes with `"done"`.
struct Hang;

#[async_trait]
impl TaskKind for Hang {
    fn name(&self) -> &'static str {
        "test.hang"
    }

    async fn run_phase(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        let until = config(runtime)["until"].as_u64().unwrap_or(u64::MAX);
        runtime
            .core
            .clock
            .sleep_until(bcode_workflow_models::Timestamp(until))
            .await;
        runtime.complete(json!("done")).await
    }
}

/// `test.until_aborted`: runs until an abort reaching it is requested, then stops, counting
/// the notices it saw under `aborted`.
struct UntilAborted {
    world: World,
}

#[async_trait]
impl TaskKind for UntilAborted {
    fn name(&self) -> &'static str {
        "test.until_aborted"
    }

    async fn run_phase(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        runtime.abort_signal().requested().await;
        self.world
            .with(|world| *world.phases.entry("aborted".into()).or_default() += 1);
        Err(crate::runtime::RuntimeError::Stopped.into())
    }
}

/// `test.wait_owner`: waits on its own owner, which waits on it.
struct WaitOwner;

#[async_trait]
impl TaskKind for WaitOwner {
    fn name(&self) -> &'static str {
        "test.wait_owner"
    }

    async fn run_phase(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        let owner = runtime.record().owner.into_iter().collect::<Vec<_>>();
        runtime
            .commit(move |_, _| {
                Ok(Some(NextState::Wait {
                    on: owner.clone(),
                    policy: JoinPolicy::AllSettled,
                    checkpoint: json!("waiting"),
                }))
            })
            .await
    }
}

/// `test.effect`: performs one external effect keyed by `config.key`, according to the task's
/// effect class, following the effect sandwich.
struct Effect {
    world: World,
}

#[async_trait]
impl TaskKind for Effect {
    fn name(&self) -> &'static str {
        "test.effect"
    }

    fn effect(&self) -> EffectClass {
        EffectClass::Idempotent
    }

    async fn run_phase(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        let key = config(runtime)["key"]
            .as_str()
            .unwrap_or("effect")
            .to_owned();
        self.world
            .with(|world| *world.phases.entry(key.clone()).or_default() += 1);
        match runtime.record().effect {
            EffectClass::Pure => {}
            EffectClass::Idempotent => {
                self.world.with(|world| {
                    *world.applied_calls.entry(key.clone()).or_default() += 1;
                    world.applied.entry(key.clone()).or_insert(1);
                });
            }
            EffectClass::Reconcilable => {
                let handle = if let Some(handle) = runtime.memo_value("handle") {
                    handle.clone()
                } else {
                    let candidate = self.world.with(|world| {
                        world.next_handle += 1;
                        format!("h{}", world.next_handle)
                    });
                    runtime.memo("handle", json!(candidate)).await?
                };
                let handle = handle.as_str().unwrap_or_default().to_owned();
                self.world.with(|world| {
                    let starts = world.starts.entry(key.clone()).or_default();
                    if !starts.contains(&handle) {
                        starts.push(handle.clone());
                    }
                });
            }
            EffectClass::Unsafe => {
                runtime.begin_effect("charge").await?;
                self.world
                    .with(|world| *world.charges.entry(key.clone()).or_default() += 1);
            }
        }
        runtime.complete(json!({ "key": key })).await
    }
}
