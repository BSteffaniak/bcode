//! `bcode.wait` and `bcode.sleep`: durable parks on signals and time.

use async_trait::async_trait;
use bcode_workflow_models::{SignalKey, TaskError, TimeoutBehavior, Timestamp, WakeReason};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{SLEEP_KIND, WAIT_KIND, parse, phase};
use crate::registry::{PhaseResult, TaskKind};
use crate::runtime::TaskRuntime;

#[derive(Debug, Deserialize)]
struct WaitInput {
    signal: String,
    key: String,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    on_timeout: TimeoutBehavior,
}

/// The wait kind: completes with the delivered signal value.
#[derive(Debug, Clone, Copy)]
pub struct WaitKind;

#[async_trait]
impl TaskKind for WaitKind {
    fn name(&self) -> &str {
        WAIT_KIND
    }

    async fn run_phase(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        let input: WaitInput = parse(runtime.input(), "wait input")?;
        let key = SignalKey::new(input.signal.clone(), input.key.clone());
        if phase(runtime.checkpoint()) == "start" {
            if !key.is_deliverable() {
                return Err(TaskError::terminal(
                    "invalid_signal",
                    format!(
                        "no signal could end this wait: the signal {:?} must be a name without /, \
                         and its key {:?} must not be empty",
                        key.signal, key.key
                    ),
                )
                .into());
            }
            let until = input
                .timeout_ms
                .map(|timeout| runtime.now().plus_millis(timeout));
            return runtime
                .sleep(until, vec![key], json!({ "phase": "woke" }))
                .await;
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
            _ => match input.on_timeout {
                TimeoutBehavior::Complete => runtime.complete(Value::Null).await,
                TimeoutBehavior::Fail => Err(TaskError::terminal(
                    "timeout",
                    format!("no {key} signal arrived before the deadline"),
                )
                .into()),
            },
        }
    }
}

#[derive(Debug, Deserialize)]
struct SleepInput {
    #[serde(default)]
    until: Option<u64>,
    #[serde(default)]
    duration_ms: Option<u64>,
}

/// The sleep kind: completes with `null` once its time has come.
#[derive(Debug, Clone, Copy)]
pub struct SleepKind;

#[async_trait]
impl TaskKind for SleepKind {
    fn name(&self) -> &str {
        SLEEP_KIND
    }

    async fn run_phase(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        if phase(runtime.checkpoint()) != "start" {
            return runtime.complete(Value::Null).await;
        }
        let input: SleepInput = parse(runtime.input(), "sleep input")?;
        let now = runtime.now();
        let until = match (input.until, input.duration_ms) {
            (Some(until), _) => Timestamp(until),
            (None, Some(duration)) => now.plus_millis(duration),
            (None, None) => now,
        };
        if until <= now {
            return runtime.complete(Value::Null).await;
        }
        runtime
            .sleep(Some(until), Vec::new(), json!({ "phase": "done" }))
            .await
    }
}
