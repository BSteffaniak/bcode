//! `SQLite` storage through Switchy's typed query and schema APIs.
//!
//! Every write runs in one immediate transaction, so several engines, in one process or many,
//! can share a database file: `SQLite` serializes their writers, and lease fencing inside each
//! transaction decides which of them may drive a run.

mod rows;
mod schema;
mod trigger_rows;

use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bcode_workflow_models::{
    Commit, DefinitionRef, DocumentId, DocumentRecord, IdempotencyKey, Lease, LeaseState,
    OutputRecord, OwnerId, RunId, RunRecord, SignalKey, SignalRecord, TaskId, TaskRecord,
    Timestamp, TriggerCursor, Workflow,
};
use switchy_database::query::{FilterableQuery as _, SortDirection, where_and, where_eq, where_lt};
use switchy_database::{Database, DatabaseValue, SqliteJournalMode, TransactionMode};
use switchy_database_connection::{SqliteAccess, SqliteOpenOptions, open_sqlite_rusqlite};

use self::rows::{SqliteTxn, decode, decode_all, int};
use self::schema::{
    COMMITS, DEFINITIONS, DOCUMENTS, OUTPUTS, RUN_OUTPUTS, RUNS, SIGNALS, SUBMISSIONS, TASKS,
};
use super::{
    Admission, AdmitOutcome, AdvanceOutcome, CommitBatch, CommitOutcome, LeaseOutcome, OutputQuery,
    RunOrder, RunQuery, RunSnapshot, Storage, StorageReader, StorageResult, TriggerAdvance,
};
use super::{apply, triggers};
use crate::error::StorageError;

/// The largest page a single query returns.
const MAX_PAGE: usize = 1 << 30;

/// Pooled connections, so reads proceed while a transaction is open.
const CONNECTIONS: usize = 4;

/// Workflow storage in a `SQLite` database.
#[derive(Debug, Clone)]
pub struct SqliteStorage {
    db: Arc<dyn Database>,
    /// Serializes this handle's write transactions so they queue asynchronously instead of
    /// blocking a thread in `SQLite`'s busy handler while another of them is open.
    writer: Arc<tokio::sync::Mutex<()>>,
}

impl SqliteStorage {
    /// Open or create the store at `path`, creating its schema when absent.
    ///
    /// # Errors
    ///
    /// * The file cannot be opened or created.
    /// * The store was written by an unsupported schema version.
    pub async fn open(path: &Path) -> StorageResult<Self> {
        let options = |connections| SqliteOpenOptions {
            access: SqliteAccess::ReadWriteCreate,
            allow_uri: false,
            busy_timeout: Duration::from_secs(30),
            foreign_keys: true,
            connections,
        };
        // Write-ahead logging is a persistent property of the file; set it through a
        // single-connection owner, then open the pool used for normal access.
        let owner = open_sqlite_rusqlite(path, &options(NonZeroUsize::MIN))
            .map_err(|error| StorageError::Database(error.to_string()))?;
        owner.sqlite_journal_mode(SqliteJournalMode::Wal).await?;
        owner.close().await?;
        drop(owner);
        let connections = NonZeroUsize::new(CONNECTIONS).unwrap_or(NonZeroUsize::MIN);
        let db = open_sqlite_rusqlite(path, &options(connections))
            .map_err(|error| StorageError::Database(error.to_string()))?;
        Self::from_database(Arc::new(db)).await
    }

    /// Use an open database, creating the schema when absent.
    ///
    /// # Errors
    ///
    /// * The database fails.
    /// * The store was written by an unsupported schema version.
    pub async fn from_database(db: Arc<dyn Database>) -> StorageResult<Self> {
        schema::initialize(&*db).await?;
        Ok(Self {
            db,
            writer: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    async fn begin(&self) -> StorageResult<SqliteTxn> {
        let guard = Arc::clone(&self.writer).lock_owned().await;
        Ok(SqliteTxn {
            _writer: guard,
            tx: self
                .db
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?,
        })
    }

    async fn finish<O>(
        txn: SqliteTxn,
        outcome: StorageResult<O>,
        keep: impl FnOnce(&O) -> bool,
    ) -> StorageResult<O> {
        if outcome.as_ref().is_ok_and(keep) {
            txn.tx.commit().await?;
        } else {
            txn.tx.rollback().await?;
        }
        outcome
    }
}

#[async_trait]
impl StorageReader for SqliteStorage {
    async fn run(&self, run: &RunId) -> StorageResult<Option<RunRecord>> {
        rows::select_run(&*self.db, run).await
    }

    async fn runs(&self, query: &RunQuery) -> StorageResult<Vec<RunRecord>> {
        let db = &*self.db;
        let mut select = db.select(RUNS).columns(&["record_json"]);
        if let Some(status) = query.status {
            select = select.where_eq("status", status.as_str());
        }
        if let Some(root) = &query.root_run {
            select = select.where_eq("root_run", root.as_str());
        }
        match query.order {
            RunOrder::Identity => {
                select = select.sort("run_id", SortDirection::Asc);
                if let Some(after) = &query.after {
                    select = select.where_gt("run_id", after.as_str());
                }
            }
            RunOrder::NewestFirst => {
                select = select
                    .sort("created_at", SortDirection::Desc)
                    .sort("run_id", SortDirection::Desc);
                if let Some(before) = &query.before {
                    let created = int(before.created_at.0)?;
                    select = select.where_or(vec![
                        Box::new(where_lt("created_at", created)),
                        Box::new(where_and(vec![
                            Box::new(where_eq("created_at", created)),
                            Box::new(where_lt("run_id", before.run_id.as_str())),
                        ])),
                    ]);
                }
            }
        }
        if query.limit > 0 {
            select = select.limit(query.limit.min(MAX_PAGE));
        }
        let rows = select.execute(db).await?;
        decode_all(&rows, "record_json")
    }

    async fn submission(&self, key: &IdempotencyKey) -> StorageResult<Option<RunId>> {
        let db = &*self.db;
        Ok(db
            .select(SUBMISSIONS)
            .columns(&["run_id"])
            .where_eq("idempotency_key", key.as_str())
            .execute_first(db)
            .await?
            .and_then(|row| match row.get("run_id") {
                Some(DatabaseValue::String(run)) => Some(RunId::from(run)),
                _ => None,
            }))
    }

    async fn definition(&self, definition: &DefinitionRef) -> StorageResult<Option<Workflow>> {
        let db = &*self.db;
        db.select(DEFINITIONS)
            .columns(&["body_json"])
            .where_eq("name", definition.name.as_str())
            .where_eq("hash", definition.hash.as_str())
            .execute_first(db)
            .await?
            .map(|row| decode(&row, "body_json"))
            .transpose()
    }

    async fn latest_definition(&self, name: &str) -> StorageResult<Option<DefinitionRef>> {
        let db = &*self.db;
        let row = db
            .select(DEFINITIONS)
            .columns(&["hash"])
            .where_eq("name", name)
            .sort("ordinal", SortDirection::Desc)
            .limit(1)
            .execute_first(db)
            .await?;
        Ok(row.and_then(|row| match row.get("hash") {
            Some(DatabaseValue::String(hash)) => Some(DefinitionRef::new(name, hash)),
            _ => None,
        }))
    }

    async fn commits(&self, run: &RunId, after: u64, limit: usize) -> StorageResult<Vec<Commit>> {
        let db = &*self.db;
        let rows = db
            .select(COMMITS)
            .columns(&["commit_json"])
            .where_eq("run_id", run.as_str())
            .where_gt("seq", int(after)?)
            .sort("seq", SortDirection::Asc)
            .limit(limit.clamp(1, MAX_PAGE))
            .execute(db)
            .await?;
        decode_all(&rows, "commit_json")
    }

    async fn snapshot(&self, run: &RunId) -> StorageResult<Option<RunSnapshot>> {
        let tx = self
            .db
            .begin_transaction_with_mode(TransactionMode::Deferred)
            .await?;
        let record = rows::select_run(&*tx, run).await;
        let tasks = rows::select_tasks(&*tx, run).await;
        tx.rollback().await?;
        let Some(record) = record? else {
            return Ok(None);
        };
        Ok(Some(RunSnapshot {
            run: record,
            tasks: tasks?,
        }))
    }

    async fn task(&self, run: &RunId, task: TaskId) -> StorageResult<Option<TaskRecord>> {
        rows::select_task(&*self.db, run, task).await
    }

    async fn tasks(&self, run: &RunId) -> StorageResult<Vec<TaskRecord>> {
        rows::select_tasks(&*self.db, run).await
    }

    async fn children(&self, run: &RunId, owner: TaskId) -> StorageResult<Vec<TaskRecord>> {
        let db = &*self.db;
        let rows = db
            .select(TASKS)
            .columns(&["record_json"])
            .where_eq("run_id", run.as_str())
            .where_eq("owner_task_id", int(owner.0)?)
            .sort("task_id", SortDirection::Asc)
            .execute(db)
            .await?;
        decode_all(&rows, "record_json")
    }

    async fn signals(&self, run: &RunId, task: TaskId) -> StorageResult<Vec<SignalRecord>> {
        let db = &*self.db;
        let rows = db
            .select(SIGNALS)
            .columns(&["record_json"])
            .where_eq("run_id", run.as_str())
            .where_eq("task_id", int(task.0)?)
            .sort("signal", SortDirection::Asc)
            .sort("signal_key", SortDirection::Asc)
            .execute(db)
            .await?;
        decode_all(&rows, "record_json")
    }

    async fn signal(
        &self,
        run: &RunId,
        task: TaskId,
        key: &SignalKey,
    ) -> StorageResult<Option<SignalRecord>> {
        rows::select_signal(&*self.db, run, task, key).await
    }

    async fn document(
        &self,
        run: &RunId,
        id: &DocumentId,
    ) -> StorageResult<Option<DocumentRecord>> {
        rows::select_document(&*self.db, run, id).await
    }

    async fn documents(&self, run: &RunId) -> StorageResult<Vec<DocumentRecord>> {
        let db = &*self.db;
        let rows = db
            .select(DOCUMENTS)
            .columns(&["record_json"])
            .where_eq("run_id", run.as_str())
            .sort("document_id", SortDirection::Asc)
            .execute(db)
            .await?;
        decode_all(&rows, "record_json")
    }

    async fn outputs(&self, query: &OutputQuery) -> StorageResult<Vec<OutputRecord>> {
        let db = &*self.db;
        let mut select = db
            .select(OUTPUTS)
            .columns(&["record_json"])
            .where_eq("definition_name", query.definition.as_str())
            .sort("step_key", SortDirection::Asc)
            .sort("partition_key", SortDirection::Asc);
        if let Some(step) = &query.step_key {
            select = select.where_eq("step_key", step.as_str());
        }
        if let Some(partition) = &query.partition_key {
            select = select.where_eq("partition_key", partition.as_str());
        }
        let rows = select.execute(db).await?;
        decode_all(&rows, "record_json")
    }

    async fn run_outputs(&self, run: &RunId) -> StorageResult<Vec<OutputRecord>> {
        let db = &*self.db;
        let rows = db
            .select(RUN_OUTPUTS)
            .columns(&["record_json"])
            .where_eq("run_id", run.as_str())
            .sort("task_id", SortDirection::Asc)
            .execute(db)
            .await?;
        decode_all(&rows, "record_json")
    }

    async fn trigger_cursor(&self, binding: &str) -> StorageResult<Option<TriggerCursor>> {
        trigger_rows::select_cursor(&*self.db, binding).await
    }

    async fn trigger_lease(&self, binding: &str) -> StorageResult<Option<LeaseState>> {
        trigger_rows::select_lease(&*self.db, binding).await
    }
}

#[async_trait]
impl Storage for SqliteStorage {
    async fn admit(&self, admission: Admission) -> StorageResult<AdmitOutcome> {
        let mut txn = self.begin().await?;
        let outcome = apply::admit(&mut txn, admission).await;
        Self::finish(txn, outcome, |outcome| {
            matches!(
                outcome,
                AdmitOutcome::Admitted(_) | AdmitOutcome::Existing(_)
            )
        })
        .await
    }

    async fn commit(&self, batch: CommitBatch) -> StorageResult<CommitOutcome> {
        let mut txn = self.begin().await?;
        let outcome = apply::commit(&mut txn, batch).await;
        Self::finish(txn, outcome, |outcome| {
            matches!(outcome, CommitOutcome::Stored { .. })
        })
        .await
    }

    async fn acquire_lease(
        &self,
        run: &RunId,
        owner: &OwnerId,
        now: Timestamp,
        ttl_ms: u64,
    ) -> StorageResult<LeaseOutcome> {
        let mut txn = self.begin().await?;
        let outcome = apply::acquire(&mut txn, run, owner, now, ttl_ms).await;
        Self::finish(txn, outcome, |outcome| {
            matches!(outcome, LeaseOutcome::Held(_))
        })
        .await
    }

    async fn renew_lease(
        &self,
        run: &RunId,
        lease: &Lease,
        now: Timestamp,
    ) -> StorageResult<LeaseOutcome> {
        let mut txn = self.begin().await?;
        let outcome = apply::renew(&mut txn, run, lease, now).await;
        Self::finish(txn, outcome, |outcome| {
            matches!(outcome, LeaseOutcome::Held(_))
        })
        .await
    }

    async fn release_lease(
        &self,
        run: &RunId,
        lease: &Lease,
        now: Timestamp,
    ) -> StorageResult<LeaseOutcome> {
        let mut txn = self.begin().await?;
        let outcome = apply::release(&mut txn, run, lease, now).await;
        Self::finish(txn, outcome, |outcome| {
            matches!(outcome, LeaseOutcome::Held(_))
        })
        .await
    }

    async fn pin_definition(
        &self,
        definition: &DefinitionRef,
        workflow: &Workflow,
        at: Timestamp,
    ) -> StorageResult<bool> {
        let mut txn = self.begin().await?;
        let outcome = apply::pin(&mut txn, definition, workflow, at).await;
        Self::finish(txn, outcome, |_| true).await
    }

    async fn advance_trigger_cursor(
        &self,
        advance: TriggerAdvance,
    ) -> StorageResult<AdvanceOutcome> {
        let mut txn = self.begin().await?;
        let outcome = triggers::advance_alone(&mut txn, &advance).await;
        Self::finish(txn, outcome, |outcome| {
            matches!(outcome, AdvanceOutcome::Advanced)
        })
        .await
    }

    async fn acquire_trigger_lease(
        &self,
        binding: &str,
        owner: &OwnerId,
        now: Timestamp,
        ttl_ms: u64,
    ) -> StorageResult<LeaseOutcome> {
        let mut txn = self.begin().await?;
        let outcome = triggers::acquire(&mut txn, binding, owner, now, ttl_ms).await;
        Self::finish(txn, outcome, |outcome| {
            matches!(outcome, LeaseOutcome::Held(_))
        })
        .await
    }

    async fn renew_trigger_lease(
        &self,
        binding: &str,
        lease: &Lease,
        now: Timestamp,
    ) -> StorageResult<LeaseOutcome> {
        let mut txn = self.begin().await?;
        let outcome = triggers::touch(&mut txn, binding, lease, now, false).await;
        Self::finish(txn, outcome, |outcome| {
            matches!(outcome, LeaseOutcome::Held(_))
        })
        .await
    }

    async fn release_trigger_lease(
        &self,
        binding: &str,
        lease: &Lease,
        now: Timestamp,
    ) -> StorageResult<LeaseOutcome> {
        let mut txn = self.begin().await?;
        let outcome = triggers::touch(&mut txn, binding, lease, now, true).await;
        Self::finish(txn, outcome, |outcome| {
            matches!(outcome, LeaseOutcome::Held(_))
        })
        .await
    }
}
