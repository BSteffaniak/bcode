//! Test support for engines and for components built on them, such as script runtimes.
//!
//! Reopenable stores on both backends, crash injection, and the daemon's JSON bridge to plugins
//! that serve the generated workflow contracts ([`bridge_contract_call`]).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use async_trait::async_trait;
use bcode_workflow_models::{
    Commit, DefinitionRef, DocumentId, DocumentRecord, IdempotencyKey, Lease, LeaseState,
    OutputRecord, OwnerId, RunId, RunRecord, SignalKey, SignalRecord, TaskId, TaskRecord,
    Timestamp, TriggerCursor, Workflow,
};

use crate::error::StorageError;
use crate::storage::{
    Admission, AdmitOutcome, AdvanceOutcome, CommitBatch, CommitOutcome, LeaseOutcome,
    MemoryStorage, OutputQuery, RunQuery, RunSnapshot, SqliteStorage, Storage, StorageReader,
    StorageResult, TriggerAdvance,
};

/// A storage backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// [`MemoryStorage`].
    Memory,
    /// [`SqliteStorage`] in a temporary directory.
    Sqlite,
}

/// A store that can be reopened, as after a process restart.
#[derive(Debug, Clone)]
pub struct Store {
    /// The current handle.
    pub storage: Arc<dyn Storage>,
    memory: Option<MemoryStorage>,
    path: Option<PathBuf>,
    _dir: Option<Arc<tempfile::TempDir>>,
}

impl Store {
    /// A new, empty store.
    ///
    /// # Panics
    ///
    /// * When the temporary directory or database cannot be created.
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
    ///
    /// # Panics
    ///
    /// * When the database cannot be reopened.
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
    /// Wrap `inner`, dying at write number `budget`.
    #[must_use]
    pub fn new(inner: Arc<dyn Storage>, budget: i64, mode: CrashMode) -> Self {
        Self {
            inner,
            budget: AtomicI64::new(budget),
            mode,
            crashed: AtomicBool::new(false),
        }
    }

    /// Whether the simulated crash happened.
    #[must_use]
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
    async fn run_outputs(&self, run: &RunId) -> StorageResult<Vec<OutputRecord>> {
        self.check_alive()?;
        self.inner.run_outputs(run).await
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

/// Serve a [`PluginCall`](crate::PluginCall) as the daemon bridges a generated contract's call.
///
/// The JSON request becomes the operation's checked frame, `serve` answers it with the response
/// frame (or the plugin's service error), and the response is read back as JSON.
///
/// # Errors
///
/// * The plugin's service error, `unsupported_operation` for an operation outside the
///   contracts, or a transport error for a request or response the contract does not describe.
pub fn bridge_contract_call(
    call: &crate::PluginCall,
    serve: impl FnOnce(Vec<u8>) -> Result<Vec<u8>, crate::PluginCallError>,
) -> Result<serde_json::Value, crate::PluginCallError> {
    use bcode_workflow_models::contract::{runtime, step, template, trigger};
    use bmux_plugin_sdk::TypedServiceEndpoint as _;
    let operation = call.operation.as_str();
    if call.interface_id == step::INTERFACE_ID.as_str() {
        if operation == step::client::DescribeEndpoint::OPERATION.as_str() {
            return bridge::<step::client::DescribeEndpoint>(&call.payload, serve);
        }
        if operation == step::client::RunEndpoint::OPERATION.as_str() {
            return bridge::<step::client::RunEndpoint>(&call.payload, serve);
        }
        if operation == step::client::AbortEndpoint::OPERATION.as_str() {
            return bridge::<step::client::AbortEndpoint>(&call.payload, serve);
        }
    }
    if call.interface_id == runtime::INTERFACE_ID.as_str()
        && operation == runtime::client::DescribeEndpoint::OPERATION.as_str()
    {
        return bridge::<runtime::client::DescribeEndpoint>(&call.payload, serve);
    }
    if call.interface_id == template::INTERFACE_ID.as_str()
        && operation == template::client::DescribeEndpoint::OPERATION.as_str()
    {
        return bridge::<template::client::DescribeEndpoint>(&call.payload, serve);
    }
    if call.interface_id == trigger::INTERFACE_ID.as_str() {
        if operation == trigger::client::DescribeEndpoint::OPERATION.as_str() {
            return bridge::<trigger::client::DescribeEndpoint>(&call.payload, serve);
        }
        if operation == trigger::client::PollEndpoint::OPERATION.as_str() {
            return bridge::<trigger::client::PollEndpoint>(&call.payload, serve);
        }
    }
    Err(crate::PluginCallError::Service {
        code: "unsupported_operation".to_owned(),
        message: format!("{} has no operation {operation}", call.interface_id),
    })
}

fn bridge<E>(
    payload: &serde_json::Value,
    serve: impl FnOnce(Vec<u8>) -> Result<Vec<u8>, crate::PluginCallError>,
) -> Result<serde_json::Value, crate::PluginCallError>
where
    E: bmux_plugin_sdk::TypedServiceEndpoint,
    E::Request: serde::de::DeserializeOwned,
    E::Response: serde::Serialize,
{
    let transport =
        |error: &dyn std::fmt::Display| crate::PluginCallError::Transport(error.to_string());
    let request: E::Request =
        serde_json::from_value(payload.clone()).map_err(|error| transport(&error))?;
    let frame = bmux_plugin_sdk::encode_service_message(&request)
        .and_then(|message| {
            bmux_plugin_sdk::service_contract::encode(
                E::INTERFACE_ID.as_str(),
                E::SERVICE_CONTRACT,
                &message,
            )
        })
        .map_err(|error| transport(&error))?;
    let response = serve(frame)?;
    let response: E::Response = bmux_plugin_sdk::service_contract::decode_response(&response)
        .and_then(bmux_plugin_sdk::decode_service_message)
        .map_err(|error| transport(&error))?;
    serde_json::to_value(response).map_err(|error| transport(&error))
}
