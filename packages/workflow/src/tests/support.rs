//! Test fixtures: stores on both backends, crash injection, engines and workflow builders.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use async_trait::async_trait;
use bcode_workflow_models::{
    Commit, CommitRecord, DefinitionRef, DocumentId, DocumentRecord, IdempotencyKey, Lease,
    LeaseState, OutputRecord, OwnerId, PluginStep, RunId, RunRecord, RunStatus, SignalKey,
    SignalRecord, Step, StepKind, Submission, TaskId, TaskRecord, Timestamp, TriggerCursor,
    Workflow,
};
use serde_json::Value;

use super::kinds::{World, test_registry};
use crate::clock::ManualClock;
use crate::error::StorageError;
use crate::storage::{
    Admission, AdmitOutcome, AdvanceOutcome, CommitBatch, CommitOutcome, LeaseOutcome,
    MemoryStorage, OutputQuery, RunQuery, RunSnapshot, SqliteStorage, Storage, StorageReader,
    StorageResult, TriggerAdvance,
};
use crate::{Engine, EngineConfig};

pub const START: Timestamp = Timestamp(1_000_000);
pub const TTL: u64 = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Memory,
    Sqlite,
}

/// A store that can be reopened, as after a process restart.
#[derive(Debug, Clone)]
pub struct Store {
    pub storage: Arc<dyn Storage>,
    memory: Option<MemoryStorage>,
    path: Option<PathBuf>,
    _dir: Option<Arc<tempfile::TempDir>>,
}

impl Store {
    pub async fn new(backend: Backend) -> Self {
        match backend {
            Backend::Memory => {
                let memory = MemoryStorage::new();
                Self {
                    storage: Arc::new(memory.clone()),
                    memory: Some(memory),
                    path: None,
                    _dir: None,
                }
            }
            Backend::Sqlite => {
                let dir = tempfile::tempdir().expect("tempdir");
                let path = dir.path().join("workflows.db");
                let storage = SqliteStorage::open(&path).await.expect("open sqlite");
                Self {
                    storage: Arc::new(storage),
                    memory: None,
                    path: Some(path),
                    _dir: Some(Arc::new(dir)),
                }
            }
        }
    }

    /// Open the same durable state through a new handle.
    pub async fn reopen(&self) -> Self {
        match (&self.memory, &self.path) {
            (Some(memory), _) => Self {
                storage: Arc::new(memory.clone()),
                ..self.clone()
            },
            (None, Some(path)) => Self {
                storage: Arc::new(SqliteStorage::open(path).await.expect("reopen sqlite")),
                ..self.clone()
            },
            (None, None) => unreachable!("a store has a backend"),
        }
    }
}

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

/// When a [`CrashStorage`] simulates the process dying relative to the failing write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashMode {
    /// The write is lost.
    BeforeStore,
    /// The write is stored, but the caller never learns of it.
    AfterStore,
}

/// Storage that dies at the `budget`-th write: that write and everything after fail.
#[derive(Debug)]
pub struct CrashStorage {
    inner: Arc<dyn Storage>,
    budget: AtomicI64,
    mode: CrashMode,
    crashed: AtomicBool,
}

impl CrashStorage {
    pub fn new(inner: Arc<dyn Storage>, budget: i64, mode: CrashMode) -> Self {
        Self {
            inner,
            budget: AtomicI64::new(budget),
            mode,
            crashed: AtomicBool::new(false),
        }
    }

    pub fn crashed(&self) -> bool {
        self.crashed.load(Ordering::SeqCst)
    }

    fn dead() -> StorageError {
        StorageError::Unavailable("simulated crash".into())
    }

    fn check_alive(&self) -> StorageResult<()> {
        if self.crashed() {
            Err(Self::dead())
        } else {
            Ok(())
        }
    }

    /// Whether this write is the one that dies.
    fn spend(&self) -> StorageResult<bool> {
        self.check_alive()?;
        let left = self.budget.fetch_sub(1, Ordering::SeqCst) - 1;
        if left <= 0 {
            self.crashed.store(true, Ordering::SeqCst);
            return Ok(true);
        }
        Ok(false)
    }

    async fn write<O, F>(&self, write: F) -> StorageResult<O>
    where
        F: std::future::Future<Output = StorageResult<O>> + Send,
    {
        if self.spend()? {
            if self.mode == CrashMode::AfterStore {
                let _ = write.await;
            }
            return Err(Self::dead());
        }
        write.await
    }
}

#[async_trait]
impl StorageReader for CrashStorage {
    async fn run(&self, run: &RunId) -> StorageResult<Option<RunRecord>> {
        self.check_alive()?;
        self.inner.run(run).await
    }
    async fn runs(&self, query: &RunQuery) -> StorageResult<Vec<RunRecord>> {
        self.check_alive()?;
        self.inner.runs(query).await
    }
    async fn submission(&self, key: &IdempotencyKey) -> StorageResult<Option<RunId>> {
        self.check_alive()?;
        self.inner.submission(key).await
    }
    async fn definition(&self, definition: &DefinitionRef) -> StorageResult<Option<Workflow>> {
        self.check_alive()?;
        self.inner.definition(definition).await
    }
    async fn latest_definition(&self, name: &str) -> StorageResult<Option<DefinitionRef>> {
        self.check_alive()?;
        self.inner.latest_definition(name).await
    }
    async fn commits(&self, run: &RunId, after: u64, limit: usize) -> StorageResult<Vec<Commit>> {
        self.check_alive()?;
        self.inner.commits(run, after, limit).await
    }
    async fn snapshot(&self, run: &RunId) -> StorageResult<Option<RunSnapshot>> {
        self.check_alive()?;
        self.inner.snapshot(run).await
    }
    async fn task(&self, run: &RunId, task: TaskId) -> StorageResult<Option<TaskRecord>> {
        self.check_alive()?;
        self.inner.task(run, task).await
    }
    async fn tasks(&self, run: &RunId) -> StorageResult<Vec<TaskRecord>> {
        self.check_alive()?;
        self.inner.tasks(run).await
    }
    async fn children(&self, run: &RunId, owner: TaskId) -> StorageResult<Vec<TaskRecord>> {
        self.check_alive()?;
        self.inner.children(run, owner).await
    }
    async fn signals(&self, run: &RunId, task: TaskId) -> StorageResult<Vec<SignalRecord>> {
        self.check_alive()?;
        self.inner.signals(run, task).await
    }
    async fn signal(
        &self,
        run: &RunId,
        task: TaskId,
        key: &SignalKey,
    ) -> StorageResult<Option<SignalRecord>> {
        self.check_alive()?;
        self.inner.signal(run, task, key).await
    }
    async fn document(
        &self,
        run: &RunId,
        id: &DocumentId,
    ) -> StorageResult<Option<DocumentRecord>> {
        self.check_alive()?;
        self.inner.document(run, id).await
    }
    async fn documents(&self, run: &RunId) -> StorageResult<Vec<DocumentRecord>> {
        self.check_alive()?;
        self.inner.documents(run).await
    }
    async fn outputs(&self, query: &OutputQuery) -> StorageResult<Vec<OutputRecord>> {
        self.check_alive()?;
        self.inner.outputs(query).await
    }
    async fn trigger_cursor(&self, binding: &str) -> StorageResult<Option<TriggerCursor>> {
        self.check_alive()?;
        self.inner.trigger_cursor(binding).await
    }
    async fn trigger_lease(&self, binding: &str) -> StorageResult<Option<LeaseState>> {
        self.check_alive()?;
        self.inner.trigger_lease(binding).await
    }
}

#[async_trait]
impl Storage for CrashStorage {
    async fn admit(&self, admission: Admission) -> StorageResult<AdmitOutcome> {
        self.write(self.inner.admit(admission)).await
    }
    async fn pin_definition(
        &self,
        definition: &DefinitionRef,
        workflow: &Workflow,
        at: Timestamp,
    ) -> StorageResult<bool> {
        self.write(self.inner.pin_definition(definition, workflow, at))
            .await
    }
    async fn commit(&self, batch: CommitBatch) -> StorageResult<CommitOutcome> {
        self.write(self.inner.commit(batch)).await
    }
    async fn acquire_lease(
        &self,
        run: &RunId,
        owner: &OwnerId,
        now: Timestamp,
        ttl_ms: u64,
    ) -> StorageResult<LeaseOutcome> {
        self.write(self.inner.acquire_lease(run, owner, now, ttl_ms))
            .await
    }
    async fn renew_lease(
        &self,
        run: &RunId,
        lease: &Lease,
        now: Timestamp,
    ) -> StorageResult<LeaseOutcome> {
        self.write(self.inner.renew_lease(run, lease, now)).await
    }
    async fn release_lease(
        &self,
        run: &RunId,
        lease: &Lease,
        now: Timestamp,
    ) -> StorageResult<LeaseOutcome> {
        self.write(self.inner.release_lease(run, lease, now)).await
    }
    async fn advance_trigger_cursor(
        &self,
        advance: TriggerAdvance,
    ) -> StorageResult<AdvanceOutcome> {
        self.write(self.inner.advance_trigger_cursor(advance)).await
    }
    async fn acquire_trigger_lease(
        &self,
        binding: &str,
        owner: &OwnerId,
        now: Timestamp,
        ttl_ms: u64,
    ) -> StorageResult<LeaseOutcome> {
        self.write(
            self.inner
                .acquire_trigger_lease(binding, owner, now, ttl_ms),
        )
        .await
    }
    async fn renew_trigger_lease(
        &self,
        binding: &str,
        lease: &Lease,
        now: Timestamp,
    ) -> StorageResult<LeaseOutcome> {
        self.write(self.inner.renew_trigger_lease(binding, lease, now))
            .await
    }
    async fn release_trigger_lease(
        &self,
        binding: &str,
        lease: &Lease,
        now: Timestamp,
    ) -> StorageResult<LeaseOutcome> {
        self.write(self.inner.release_trigger_lease(binding, lease, now))
            .await
    }
}
