#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! bcode's durable workflow engine.
//!
//! A **run** executes one pinned definition. It owns one strictly ordered commit line and one
//! lease. Every visible change is a commit; projections (tasks, signals, documents, outputs)
//! are written in the same transaction, and watchers read the line.
//!
//! A **task** is a versioned durable state machine in the run's ownership tree. Its kind runs
//! one phase at a time and commits a checkpoint, a park (`waiting` on owned tasks or
//! `sleeping` on time and signals) or an outcome. Phases rerun from their top after a crash;
//! a task's [`EffectClass`](bcode_workflow_models::EffectClass) decides how a phase cut off
//! mid-effect recovers.
//!
//! Any number of [`Engine`]s may share one store. Each run is driven by the engine holding its
//! lease, and every execution commit is fenced by the lease epoch inside its transaction, so a
//! stale owner can never write. Authority moves only after release or expiry.
//!
//! The pieces:
//!
//! * [`storage`]: the [`Storage`] contract with memory and `SQLite` backends;
//! * [`Engine`]: admission, scheduling, signals, aborts, plan edits and inspection;
//! * [`TaskKind`] and [`TaskRuntime`]: how task kinds are written;
//! * [`steps`]: the built-in control-flow kinds (`block`, `map`, `loop`, `wait`, `sleep`,
//!   `call`);
//! * [`ExpressionEvaluator`]: the expression boundary, implemented with CEL;
//! * [`RunWatch`]: read-only subscriptions with live graph and tree projections;
//! * [`representation`]: TOML, YAML and JSON codecs for definitions;
//! * [`validate`]: definition validation with diagnostics;
//! * [`catalog`]: bounded discovery of definitions, packages and templates;
//! * [`trigger`]: the trigger contract, its supervisor and the `manual`, `cron` and `signal`
//!   kinds.
//! * [`script`]: script workflows, the [`ScriptRuntime`] boundary and the `bcode.script` kind.
//! * `webhook` (feature `webhook`): the opt-in loopback webhook listener for `signal`
//!   bindings.
//! * [`plugin`]: step kinds, trigger kinds and script runtimes contributed by plugins, and
//!   [`collect_contributions`], which turns enabled plugins' contributions into the registries.

pub mod catalog;
pub mod clock;
mod engine;
pub mod error;
pub mod expr;
pub mod hash;
pub mod plan;
pub mod plugin;
pub mod projection;
pub mod registry;
pub mod representation;
pub mod runtime;
pub mod schema;
pub mod script;
pub mod steps;
pub mod storage;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod trigger;
pub mod validate;
pub mod watch;
#[cfg(feature = "webhook")]
pub mod webhook;

pub use bcode_workflow_models as models;

pub use crate::clock::{Clock, ManualClock, SystemClock};
pub use crate::engine::{
    EmittedEvent, Engine, EngineBuilder, EngineConfig, JOIN_DOCUMENT_KIND, JoinGroup,
    RunInspection, Spawned, SpawnedTask, SpawnedWork, Submitted, TickReport,
};
pub use crate::error::{EngineError, Refusal, StorageError};
pub use crate::expr::{
    CelEvaluator, ExpressionError, ExpressionEvaluator, ExpressionReferences, Variables,
};
pub use crate::plugin::{
    LinkedRuntime, PluginCall, PluginCallError, PluginServices, WorkflowContributions,
    collect_contributions,
};
pub use crate::registry::{Blocked, PhaseResult, TaskKind, TaskRegistry};
pub use crate::runtime::{
    AbortSignal, ChildSpec, DocumentWrite, NextState, PhaseError, RuntimeError, TaskRuntime, Tx,
};
pub use crate::script::{ScriptKind, ScriptLimits, ScriptRuntime, ScriptRuntimes};
pub use crate::storage::{MemoryStorage, SqliteStorage, Storage, StorageReader};
pub use crate::trigger::{
    BoundTrigger, TriggerError, TriggerHandle, TriggerKind, TriggerKinds, TriggerSink,
    TriggerSource,
};
pub use crate::watch::{RunView, RunWatch};

#[cfg(test)]
mod tests;
