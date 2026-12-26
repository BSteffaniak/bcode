//! The engine: admission, scheduling, inputs to runs, plan edits and inspection.

pub mod admission;
pub mod assemble;
pub mod core;
mod external;
mod invocation;
mod plan_edit;
mod reconcile;
mod scheduler;
mod triggers;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bcode_workflow_models::{
    AdmissionLimits, JoinPolicy, OutputRecord, OwnerId, PlanEdit, RunGraph, RunId, RunRecord,
    SignalDelivery, SignalKey, Submission, TaskId, TaskRecord, TaskTree,
};
use serde_json::Value;
use tokio::sync::{Mutex, watch};

pub use self::admission::Submitted;
use self::core::Core;
pub use self::external::{Spawned, SpawnedTask, SpawnedWork};
pub use self::reconcile::{JOIN_DOCUMENT_KIND, JoinGroup};
pub use self::scheduler::TickReport;
pub use self::triggers::EmittedEvent;
use crate::clock::{Clock, SystemClock};
use crate::error::EngineError;
use crate::expr::{CelEvaluator, ExpressionEvaluator};
use crate::projection;
use crate::registry::TaskRegistry;
use crate::storage::{Storage, StorageReader};
use crate::trigger::{TriggerBackoff, TriggerKinds, TriggerState};
use crate::watch::RunWatch;

/// Engine configuration.
#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// This engine instance's identity as a lease holder. Unique per live instance; a restarted
    /// instance that reuses its identity takes its runs back at once.
    pub owner: OwnerId,
    /// How long a lease lives without renewal.
    pub lease_ttl_ms: u64,
    /// Restarts in a row after which a task is faulted; unlimited when `None`.
    pub restart_limit: Option<u32>,
    /// Limits for runs whose definition and submission leave them unset.
    pub default_limits: AdmissionLimits,
    /// Maximum tasks running a phase at once per named pool, across the runs this engine
    /// drives. Each engine enforces its own pools: engines sharing a store each apply the
    /// limit to their own runs, so a bound across them is the sum of their limits.
    pub pools: BTreeMap<String, u32>,
    /// Acquire active runs that are unowned or whose holder's lease expired.
    pub adopt_runs: bool,
    /// How often a watcher polls storage for commits made by other engines, and a running
    /// phase's watch checks for abort requests made through them.
    pub watch_poll: Duration,
    /// Upper bound on passes in [`Engine::run_until_idle`].
    pub max_idle_passes: usize,
    /// Restart backoff for failed triggers. Trigger binding leases use `lease_ttl_ms`.
    pub trigger_backoff: TriggerBackoff,
}

impl EngineConfig {
    /// A configuration for `owner` with defaults: 30 s leases, five restarts, no limits.
    #[must_use]
    pub fn new(owner: impl Into<OwnerId>) -> Self {
        Self {
            owner: owner.into(),
            lease_ttl_ms: 30_000,
            restart_limit: Some(5),
            default_limits: AdmissionLimits::default(),
            pools: BTreeMap::new(),
            adopt_runs: true,
            watch_poll: Duration::from_millis(250),
            max_idle_passes: 100_000,
            trigger_backoff: TriggerBackoff::default(),
        }
    }
}

/// A run's header, tasks and projections.
///
/// The header, tasks and tree are read at one commit; the graph and outputs may already reflect
/// later ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunInspection {
    /// The header.
    pub run: RunRecord,
    /// Every task.
    pub tasks: Vec<TaskRecord>,
    /// The run graph.
    pub graph: RunGraph,
    /// The task tree.
    pub tree: TaskTree,
    /// The output records the run's tasks wrote, by task.
    pub outputs: Vec<OutputRecord>,
}

/// Builder for an [`Engine`].
pub struct EngineBuilder {
    storage: Arc<dyn Storage>,
    config: EngineConfig,
    clock: Arc<dyn Clock>,
    registry: TaskRegistry,
    expressions: Arc<dyn ExpressionEvaluator>,
    triggers: TriggerKinds,
}

impl EngineBuilder {
    /// Use `triggers` instead of the built-in trigger kinds alone.
    #[must_use]
    pub fn triggers(mut self, triggers: TriggerKinds) -> Self {
        self.triggers = triggers;
        self
    }

    /// Use `clock` instead of the system clock.
    #[must_use]
    pub fn clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Use `registry` instead of the built-in kinds alone.
    #[must_use]
    pub fn registry(mut self, registry: TaskRegistry) -> Self {
        self.registry = registry;
        self
    }

    /// Use `expressions` instead of the CEL evaluator.
    #[must_use]
    pub fn expressions(mut self, expressions: Arc<dyn ExpressionEvaluator>) -> Self {
        self.expressions = expressions;
        self
    }

    /// Build the engine.
    #[must_use]
    pub fn build(self) -> Engine {
        let (commits, _) = watch::channel(0);
        let triggers = TriggerState::new(Arc::new(self.triggers), self.config.trigger_backoff);
        Engine {
            core: Arc::new(Core {
                triggers,
                storage: self.storage,
                clock: self.clock,
                registry: self.registry,
                expressions: self.expressions,
                config: self.config,
                owned: Mutex::new(BTreeMap::new()),
                commits,
            }),
            pass: Arc::new(Mutex::new(())),
        }
    }
}

/// The durable workflow engine.
///
/// Any number of engines may share one store. Each run is driven by the one engine holding
/// its lease; others defer to it until it releases the lease or its lease expires.
#[derive(Clone)]
pub struct Engine {
    core: Arc<Core>,
    pass: Arc<Mutex<()>>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("owner", &self.core.config.owner)
            .finish_non_exhaustive()
    }
}

impl Engine {
    /// Start building an engine over `storage`.
    #[must_use]
    pub fn builder(storage: Arc<dyn Storage>, config: EngineConfig) -> EngineBuilder {
        EngineBuilder {
            storage,
            config,
            clock: Arc::new(SystemClock),
            registry: TaskRegistry::with_builtins(),
            expressions: Arc::new(CelEvaluator::default()),
            triggers: TriggerKinds::with_builtins(),
        }
    }

    /// The engine's configuration.
    #[must_use]
    pub fn config(&self) -> &EngineConfig {
        &self.core.config
    }

    /// The engine's storage, for reads.
    #[must_use]
    pub fn reader(&self) -> Arc<dyn StorageReader> {
        Arc::clone(&self.core.storage) as Arc<dyn StorageReader>
    }

    /// Admit a run. A submission whose idempotency key names an existing run returns it.
    ///
    /// The definition is validated, and the input and parameters are checked against its
    /// schemas, before anything is stored.
    ///
    /// # Errors
    ///
    /// * [`EngineError::DefinitionNotFound`] for an unknown definition reference.
    /// * [`EngineError::Validation`] when the definition has errors, the input or parameters
    ///   do not match its schemas, or no registered task kind provides one of its plugin steps.
    /// * [`EngineError::Refused`] and [`EngineError::Storage`].
    pub async fn submit(&self, submission: Submission) -> Result<Submitted, EngineError> {
        admission::submit(&self.core, submission).await
    }

    /// Deliver a signal to a task. Needs no lease. A value for a `wait` step is checked against
    /// the step's signal schema first.
    ///
    /// # Errors
    ///
    /// * [`EngineError::Validation`] when the value does not match the wait's schema.
    /// * [`EngineError::Storage`].
    pub async fn signal(
        &self,
        run: &RunId,
        task: TaskId,
        key: SignalKey,
        value: Value,
    ) -> Result<SignalDelivery, EngineError> {
        admission::deliver_signal(&self.core, run, task, key, value).await
    }

    /// Deliver a signal to the newest task executing `step_key`, as [`Self::signal`] does.
    /// Returns [`SignalDelivery::NotFound`] when no task has that step key.
    ///
    /// # Errors
    ///
    /// * As [`Self::signal`].
    pub async fn signal_step(
        &self,
        run: &RunId,
        step_key: &str,
        key: SignalKey,
        value: Value,
    ) -> Result<SignalDelivery, EngineError> {
        let task = self
            .core
            .storage
            .tasks(run)
            .await?
            .into_iter()
            .rev()
            .find(|task| {
                task.step_key
                    .as_ref()
                    .is_some_and(|key| key.as_str() == step_key)
            });
        match task {
            Some(task) => self.signal(run, task.id, key, value).await,
            None => Ok(SignalDelivery::NotFound),
        }
    }

    /// Request a run's abort. Needs no lease; the run's owner aborts it bottom-up.
    ///
    /// # Errors
    ///
    /// * [`EngineError::RunNotFound`], [`EngineError::Refused`] and [`EngineError::Storage`].
    pub async fn abort_run(&self, run: &RunId, reason: Option<String>) -> Result<(), EngineError> {
        admission::request_abort(&self.core, run, None, reason).await
    }

    /// Request a task's abort. Needs no lease.
    ///
    /// # Errors
    ///
    /// * [`EngineError::RunNotFound`], [`EngineError::Refused`] and [`EngineError::Storage`].
    pub async fn abort_task(
        &self,
        run: &RunId,
        task: TaskId,
        reason: Option<String>,
    ) -> Result<(), EngineError> {
        admission::request_abort(&self.core, run, Some(task), reason).await
    }

    /// Remove a run's session association. Needs no lease and changes nothing else.
    ///
    /// # Errors
    ///
    /// * [`EngineError::RunNotFound`], [`EngineError::Refused`] and [`EngineError::Storage`].
    pub async fn detach_session(&self, run: &RunId) -> Result<(), EngineError> {
        admission::detach_session(&self.core, run).await
    }

    /// Apply a plan edit to steps that have not started. Requires holding the run's lease.
    ///
    /// # Errors
    ///
    /// * [`EngineError::NotOwner`] when this engine does not hold the run's lease.
    /// * [`EngineError::PlanEdit`] when the target is not a block still accepting edits, the
    ///   edit touches started work or is inconsistent, or the plan keeps changing concurrently.
    /// * [`EngineError::Validation`] when the edited plan fails definition validation.
    /// * [`EngineError::TaskNotFound`] when the target task does not exist.
    /// * [`EngineError::Invalid`], [`EngineError::Refused`] and [`EngineError::Storage`].
    pub async fn edit_plan(&self, run: &RunId, edit: PlanEdit) -> Result<(), EngineError> {
        plan_edit::edit_plan(&self.core, run, edit).await
    }

    /// Add `tasks` as owned children of the live task `parent`, from outside the task's own
    /// phases (an agent step's session adding work while its task sleeps). The children run
    /// like any other task: the parent's `completing` hold waits for them, and aborting the
    /// parent aborts them. `join` is committed with them and applied by the scheduler, so it
    /// holds across restarts: under `fail_fast` a failed child aborts the rest, and under `any`
    /// a completed child does. Each child's step key is `<parent step key>/<key>`, or just
    /// `<key>` when the parent has none. Requires holding the run's lease.
    ///
    /// # Errors
    ///
    /// * [`EngineError::NotOwner`] when this engine does not hold the run's lease.
    /// * [`EngineError::TaskNotFound`], or [`EngineError::Refused`] when the parent has ended,
    ///   is finishing or is being aborted.
    /// * [`EngineError::Invalid`] for an empty list, an invalid key or a step key that exists.
    /// * [`EngineError::Storage`].
    pub async fn spawn_tasks(
        &self,
        run: &RunId,
        parent: TaskId,
        tasks: Vec<SpawnedTask>,
        join: JoinPolicy,
    ) -> Result<Vec<Spawned>, EngineError> {
        external::spawn_tasks(&self.core, run, parent, tasks, join).await
    }

    /// Admit `submission` as a child run of the live task `parent` of `run`. The child inherits
    /// the parent run's pinned policy (its own definition's retry default aside), so the
    /// parent's depth and descendant limits govern recursion; a policy the submission carries
    /// is ignored. A submission whose idempotency key names an existing run returns it.
    ///
    /// The child run is owned work of `parent`: the parent's `completing` hold waits for it to
    /// end, and aborting the parent (or its run) aborts the child run first, through an abort
    /// request on the child's line that needs no lease, whichever engine drives the child.
    ///
    /// # Errors
    ///
    /// * [`EngineError::RunNotFound`], [`EngineError::TaskNotFound`], or
    ///   [`EngineError::Refused`] when the parent has ended, is finishing or is being aborted,
    ///   or a limit would be exceeded.
    /// * As [`Self::submit`].
    pub async fn submit_child(
        &self,
        run: &RunId,
        parent: TaskId,
        submission: Submission,
    ) -> Result<Submitted, EngineError> {
        external::submit_child(&self.core, run, parent, submission).await
    }

    /// Run one scheduling pass. Phases reserved in the pass run to their next park or outcome.
    ///
    /// # Errors
    ///
    /// * [`EngineError::Storage`].
    pub async fn tick(&self) -> Result<TickReport, EngineError> {
        let _pass = self.pass.lock().await;
        scheduler::tick(&self.core).await
    }

    /// Run passes until one makes no progress. Due sleeps wake only when the clock has reached
    /// them.
    ///
    /// # Errors
    ///
    /// * [`EngineError::Storage`].
    /// * [`EngineError::Invalid`] when the pass bound is reached.
    pub async fn run_until_idle(&self) -> Result<TickReport, EngineError> {
        for _ in 0..self.core.config.max_idle_passes {
            let report = self.tick().await?;
            if !report.progressed() {
                return Ok(report);
            }
        }
        Err(EngineError::Invalid(
            "run_until_idle exceeded its pass bound".into(),
        ))
    }

    /// Drive owned and adoptable runs until `shutdown` resolves, then release every run lease.
    ///
    /// `shutdown` is polled after every pass, so a busy run does not delay it. The phases of the
    /// pass under way are finished first: an effect cut off halfway could not be told from one
    /// that never happened.
    ///
    /// While driving, a heartbeat renews owned leases on its own schedule, so a phase that
    /// runs longer than a lease's lifetime does not lose its run. Work that waits on the
    /// outside world for long should still not hold a phase open: commit an external handle
    /// as a memo, then park on a durable sleep and poll through the handle when woken.
    ///
    /// # Errors
    ///
    /// * [`EngineError::Storage`]. A failed pass returns at once, without releasing leases.
    pub async fn drive(
        &self,
        shutdown: impl std::future::Future<Output = ()>,
    ) -> Result<(), EngineError> {
        let driving = async {
            let mut shutdown = std::pin::pin!(shutdown);
            let mut commits = self.core.commits.subscribe();
            loop {
                let report = self.tick().await?;
                if report.progressed() {
                    if futures::poll!(shutdown.as_mut()).is_ready() {
                        return Ok(());
                    }
                    continue;
                }
                let renew_at = self
                    .core
                    .clock
                    .now()
                    .plus_millis((self.core.config.lease_ttl_ms / 3).max(1));
                let wake_at = report.next_wake.map_or(renew_at, |wake| wake.min(renew_at));
                tokio::select! {
                    () = &mut shutdown => return Ok::<(), EngineError>(()),
                    () = self.core.clock.sleep_until(wake_at) => {}
                    _ = commits.changed() => {}
                }
            }
        };
        tokio::select! {
            result = driving => result?,
            () = self.heartbeat() => {}
        }
        self.shutdown().await
    }

    /// Renew owned leases every third of their lifetime, forever. Storage failures are retried
    /// on the next beat; the scheduler reports them.
    async fn heartbeat(&self) {
        loop {
            let beat = self
                .core
                .clock
                .now()
                .plus_millis((self.core.config.lease_ttl_ms / 3).max(1));
            self.core.clock.sleep_until(beat).await;
            let _ = scheduler::renew_leases(&self.core).await;
        }
    }

    /// Release every run lease this engine holds, writing running tasks back as pending.
    ///
    /// # Errors
    ///
    /// * [`EngineError::Storage`].
    pub async fn shutdown(&self) -> Result<(), EngineError> {
        let _pass = self.pass.lock().await;
        scheduler::release_all(&self.core).await
    }

    /// Acquire a run's lease now if it is available.
    ///
    /// # Errors
    ///
    /// * [`EngineError::Storage`].
    pub async fn acquire(&self, run: &RunId) -> Result<bool, EngineError> {
        if self.core.owned_run(run).await.is_some() {
            return Ok(true);
        }
        let _pass = self.pass.lock().await;
        scheduler::acquire(&self.core, run).await
    }

    /// The runs this engine holds the lease of.
    pub async fn owned_runs(&self) -> Vec<RunId> {
        self.core.owned.lock().await.keys().cloned().collect()
    }

    /// Pin the runnable catalog entry `name` (and its package's valid members) in this engine's
    /// store, so a submission can reference it. See [`crate::catalog::register`].
    ///
    /// # Errors
    ///
    /// * As [`crate::catalog::register`].
    pub async fn register(
        &self,
        catalog: &bcode_workflow_models::Catalog,
        name: &str,
    ) -> Result<bcode_workflow_models::DefinitionRef, crate::catalog::RegisterError> {
        crate::catalog::register(&*self.core.storage, catalog, name, self.core.clock.now()).await
    }

    /// Read a run's header, tasks and projections. The graph shows the run's whole plan: steps
    /// that have not started are outlined around the live task nodes.
    ///
    /// # Errors
    ///
    /// * [`EngineError::RunNotFound`] and [`EngineError::Storage`].
    pub async fn inspect(&self, run: &RunId) -> Result<RunInspection, EngineError> {
        let snapshot = self
            .core
            .storage
            .snapshot(run)
            .await?
            .ok_or_else(|| EngineError::RunNotFound(run.clone()))?;
        let documents = self.core.storage.documents(run).await?;
        let definition = self
            .core
            .storage
            .definition(&snapshot.run.definition)
            .await?;
        let graph = projection::run_graph_with_definition(
            &snapshot.run.id,
            snapshot.run.head_seq,
            &snapshot.tasks,
            &documents,
            definition.as_ref(),
        );
        let tree = projection::task_tree(&snapshot.run.id, snapshot.run.head_seq, &snapshot.tasks);
        let outputs = self.core.storage.run_outputs(run).await?;
        Ok(RunInspection {
            run: snapshot.run,
            tasks: snapshot.tasks,
            graph,
            tree,
            outputs,
        })
    }

    /// Watch a run's commits with `seq > after`. Watchers only read.
    #[must_use]
    pub fn watch(&self, run: &RunId, after: u64) -> RunWatch {
        RunWatch::new(
            self.reader(),
            run.clone(),
            after,
            Some(self.core.commits.subscribe()),
            self.core.config.watch_poll,
        )
    }
}
