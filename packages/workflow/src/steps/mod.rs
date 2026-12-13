//! Built-in control-flow task kinds.
//!
//! | Kind | Step | Behavior |
//! |---|---|---|
//! | `bcode.block` | root, `block` bodies | Runs a plan of steps by their `needs` |
//! | `bcode.map` | `map` | Fans a body out over a list with a join policy and concurrency |
//! | `bcode.loop` | `loop` | Repeats a body until an expression holds or a maximum |
//! | `bcode.wait` | `wait` | Sleeps until a signal arrives or a deadline |
//! | `bcode.sleep` | `sleep` | Sleeps until a time |
//! | `bcode.call` | `call` | Runs a child workflow run and takes its outcome |
//!
//! `agent` and `script` steps become `bcode.agent` and `bcode.script` tasks, and plugin steps
//! become `<plugin>.<op>` tasks. Their kinds are registered by the components that own them:
//! `bcode.script` is a [`ScriptKind`](crate::script::ScriptKind) over the host's script
//! runtimes. Until then such tasks stay pending and blocked.

pub(crate) mod block;
mod call;
mod gates;
mod iterate;
mod map;
pub(crate) mod scope;

use std::sync::Arc;

use crate::registry::TaskRegistry;

pub use self::scope::{BlockInput, plan_variables};

/// The kind that runs a block of steps, including a run's root.
pub const BLOCK_KIND: &str = "bcode.block";
/// The kind that runs a `map` step.
pub const MAP_KIND: &str = "bcode.map";
/// The kind that runs a `loop` step.
pub const LOOP_KIND: &str = "bcode.loop";
/// The kind that runs a `wait` step.
pub const WAIT_KIND: &str = "bcode.wait";
/// The kind that runs a `sleep` step.
pub const SLEEP_KIND: &str = "bcode.sleep";
/// The kind that runs a `call` step.
pub const CALL_KIND: &str = "bcode.call";
/// The kind that runs an `agent` step, registered by the agent step adapter.
pub const AGENT_KIND: &str = "bcode.agent";
/// The kind that runs a `script` step: a [`ScriptKind`](crate::script::ScriptKind) a host
/// registers with its script runtimes.
pub const SCRIPT_KIND: &str = "bcode.script";

/// Register the built-in control-flow kinds.
pub fn register_builtins(registry: &mut TaskRegistry) {
    registry
        .register(Arc::new(block::BlockKind))
        .register(Arc::new(map::MapKind))
        .register(Arc::new(iterate::LoopKind))
        .register(Arc::new(gates::WaitKind))
        .register(Arc::new(gates::SleepKind))
        .register(Arc::new(call::CallKind));
}

fn parse<T: serde::de::DeserializeOwned>(
    value: &serde_json::Value,
    what: &str,
) -> Result<T, bcode_workflow_models::TaskError> {
    serde_json::from_value(value.clone()).map_err(|error| {
        bcode_workflow_models::TaskError::terminal("invalid_input", format!("{what}: {error}"))
    })
}

fn phase(checkpoint: &serde_json::Value) -> &str {
    checkpoint
        .get("phase")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("start")
}
