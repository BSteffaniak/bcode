//! Versioned task kinds and their registry.
//!
//! A task kind is a durable state machine. The engine invokes [`TaskKind::run_phase`] once per
//! phase with the task's committed checkpoint; the phase commits its next state through the
//! [`TaskRuntime`]. After a crash, a phase reruns from its top at the last committed checkpoint,
//! so everything a phase does before its commit must be safe to repeat for the kind's
//! [`EffectClass`].

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use bcode_workflow_models::{EffectClass, TaskError, TaskOutcome};
use serde_json::Value;

use crate::runtime::{PhaseError, TaskRuntime};

/// The result of one phase.
pub type PhaseResult = Result<(), PhaseError>;

/// A versioned task kind.
#[async_trait]
pub trait TaskKind: Send + Sync {
    /// The kind's name, stored on every task record.
    fn name(&self) -> &str;

    /// The kind's version. A stored task with a newer version stays blocked; an older one is
    /// migrated with [`Self::migrate`].
    fn version(&self) -> u32 {
        1
    }

    /// The default effect class of tasks of this kind.
    fn effect(&self) -> EffectClass {
        EffectClass::Pure
    }

    /// Run one phase. A new task starts at a `null` checkpoint.
    ///
    /// The phase must commit durable progress (a new checkpoint, a park or an outcome);
    /// returning without one faults the task.
    ///
    /// # Errors
    ///
    /// * [`PhaseError::Task`] when the task fails; transient failures may be retried.
    /// * [`PhaseError::Runtime`] when the runtime stopped the phase.
    async fn run_phase(&self, runtime: &mut TaskRuntime) -> PhaseResult;

    /// Run the abort handler once the task's owned work has drained. It must commit an
    /// outcome, or park and commit one when woken. The default commits `aborted`.
    ///
    /// # Errors
    ///
    /// * [`PhaseError::Task`] when the handler fails, which faults the task.
    /// * [`PhaseError::Runtime`] when the runtime stopped the phase.
    async fn abort(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        let reason = runtime.record().abort_reason.clone();
        runtime.finish(TaskOutcome::Aborted { reason }).await
    }

    /// Convert a task stored by an older version of this kind, returning its new input and
    /// checkpoint. `None` leaves the task blocked.
    fn migrate(
        &self,
        from_version: u32,
        input: Value,
        checkpoint: Value,
    ) -> Option<(Value, Value)> {
        let _ = (from_version, input, checkpoint);
        None
    }
}

/// Why a task cannot run with the registered kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blocked {
    /// No kind with the task's name is registered.
    MissingTask,
    /// The stored task is newer than the registered kind.
    TaskTooOld,
    /// Migration from the stored version failed.
    MigrationFailed,
}

impl Blocked {
    /// The stable reason name, used as the `orphaned` reason.
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::MissingTask => "missing_task",
            Self::TaskTooOld => "task_too_old",
            Self::MigrationFailed => "migration_failed",
        }
    }
}

/// The task kinds an engine can run, by name.
#[derive(Clone, Default)]
pub struct TaskRegistry {
    kinds: BTreeMap<String, Arc<dyn TaskKind>>,
}

impl std::fmt::Debug for TaskRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskRegistry")
            .field("kinds", &self.kinds.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl TaskRegistry {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A registry with the built-in control-flow kinds: `block`, `map`, `loop`, `wait`, `sleep`
    /// and `call`.
    #[must_use]
    pub fn with_builtins() -> Self {
        let mut registry = Self::new();
        crate::steps::register_builtins(&mut registry);
        registry
    }

    /// Register `kind`, replacing any kind with the same name.
    pub fn register(&mut self, kind: Arc<dyn TaskKind>) -> &mut Self {
        self.kinds.insert(kind.name().to_owned(), kind);
        self
    }

    /// The kind named `name`.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<Arc<dyn TaskKind>> {
        self.kinds.get(name).cloned()
    }

    /// The registered kind names, in order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.kinds.keys().map(String::as_str)
    }

    /// Resolve the kind for a task stored as `name` at `version`.
    ///
    /// # Errors
    ///
    /// * [`Blocked`] when no registered kind can take the task as stored.
    pub fn resolve(&self, name: &str, version: u32) -> Result<Arc<dyn TaskKind>, Blocked> {
        let kind = self.get(name).ok_or(Blocked::MissingTask)?;
        if version > kind.version() {
            return Err(Blocked::TaskTooOld);
        }
        Ok(kind)
    }
}

/// Convert a failure into a phase result. Lets phase code write `Err(error)?`.
impl From<TaskError> for PhaseError {
    fn from(value: TaskError) -> Self {
        Self::Task(value)
    }
}
