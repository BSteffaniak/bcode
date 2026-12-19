//! Row encoding and decoding, and the [`Txn`] implementation over a Switchy transaction.

use async_trait::async_trait;
use bcode_workflow_models::{
    Commit, DefinitionRef, DocumentId, DocumentRecord, IdempotencyKey, LeaseState, OutputRecord,
    RunId, RunRecord, SignalKey, SignalRecord, StepKey, TaskId, TaskRecord, Timestamp,
    TriggerCursor, Workflow,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use switchy_database::query::FilterableQuery as _;
use switchy_database::{Database, DatabaseTransaction, DatabaseValue, Row};

use super::schema::{
    COMMITS, DEFINITIONS, DOCUMENTS, OUTPUTS, RUN_OUTPUTS, RUNS, SIGNALS, SUBMISSIONS, TASKS,
};
use super::trigger_rows;
use crate::error::StorageError;
use crate::storage::StorageResult;
use crate::storage::apply::Txn;

pub fn int(value: u64) -> StorageResult<i64> {
    i64::try_from(value)
        .map_err(|_| StorageError::Encode(format!("{value} exceeds the SQLite integer range")))
}

pub fn encode<T: Serialize>(value: &T) -> StorageResult<String> {
    serde_json::to_string(value).map_err(|error| StorageError::Encode(error.to_string()))
}

pub fn decode<T: DeserializeOwned>(row: &Row, column: &str) -> StorageResult<T> {
    match row.get(column) {
        Some(DatabaseValue::String(text)) => Ok(serde_json::from_str(&text)?),
        _ => Err(StorageError::Corrupt(format!(
            "column {column} is not text"
        ))),
    }
}

pub fn decode_all<T: DeserializeOwned>(rows: &[Row], column: &str) -> StorageResult<Vec<T>> {
    rows.iter().map(|row| decode(row, column)).collect()
}

pub fn unsigned(row: &Row, column: &str) -> StorageResult<u64> {
    row.get(column)
        .and_then(|value| value.as_i64())
        .and_then(|value| u64::try_from(value).ok())
        .ok_or_else(|| StorageError::Corrupt(format!("column {column} is not an integer")))
}

fn optional_text(value: Option<&str>) -> DatabaseValue {
    value.map_or(DatabaseValue::Null, |value| {
        DatabaseValue::String(value.to_owned())
    })
}

pub async fn select_run(db: &dyn Database, run: &RunId) -> StorageResult<Option<RunRecord>> {
    db.select(RUNS)
        .columns(&["record_json"])
        .where_eq("run_id", run.as_str())
        .execute_first(db)
        .await?
        .map(|row| decode(&row, "record_json"))
        .transpose()
}

pub async fn select_task(
    db: &dyn Database,
    run: &RunId,
    task: TaskId,
) -> StorageResult<Option<TaskRecord>> {
    db.select(TASKS)
        .columns(&["record_json"])
        .where_eq("run_id", run.as_str())
        .where_eq("task_id", int(task.0)?)
        .execute_first(db)
        .await?
        .map(|row| decode(&row, "record_json"))
        .transpose()
}

pub async fn select_signal(
    db: &dyn Database,
    run: &RunId,
    task: TaskId,
    key: &SignalKey,
) -> StorageResult<Option<SignalRecord>> {
    db.select(SIGNALS)
        .columns(&["record_json"])
        .where_eq("run_id", run.as_str())
        .where_eq("task_id", int(task.0)?)
        .where_eq("signal", key.signal.as_str())
        .where_eq("signal_key", key.key.as_str())
        .execute_first(db)
        .await?
        .map(|row| decode(&row, "record_json"))
        .transpose()
}

pub async fn select_document(
    db: &dyn Database,
    run: &RunId,
    id: &DocumentId,
) -> StorageResult<Option<DocumentRecord>> {
    db.select(DOCUMENTS)
        .columns(&["record_json"])
        .where_eq("run_id", run.as_str())
        .where_eq("document_id", id.as_str())
        .execute_first(db)
        .await?
        .map(|row| decode(&row, "record_json"))
        .transpose()
}

pub async fn select_tasks(db: &dyn Database, run: &RunId) -> StorageResult<Vec<TaskRecord>> {
    let rows = db
        .select(TASKS)
        .columns(&["record_json"])
        .where_eq("run_id", run.as_str())
        .sort("task_id", switchy_database::query::SortDirection::Asc)
        .execute(db)
        .await?;
    decode_all(&rows, "record_json")
}

/// A Switchy transaction seen through the backend-independent [`Txn`] interface.
pub struct SqliteTxn {
    pub tx: Box<dyn DatabaseTransaction>,
    pub _writer: tokio::sync::OwnedMutexGuard<()>,
}

impl SqliteTxn {
    fn db(&self) -> &dyn Database {
        &*self.tx
    }
}

#[async_trait]
impl Txn for SqliteTxn {
    async fn run(&mut self, run: &RunId) -> StorageResult<Option<RunRecord>> {
        select_run(self.db(), run).await
    }

    async fn put_run(&mut self, run: &RunRecord, created: bool) -> StorageResult<()> {
        let db = self.db();
        let json = encode(run)?;
        let lease_owner = run.lease.as_ref().map(|lease| lease.owner.as_str());
        let lease_epoch = int(run.lease.as_ref().map_or(0, |lease| lease.epoch))?;
        if created {
            db.insert(RUNS)
                .value("run_id", run.id.as_str())
                .value("definition_name", run.definition.name.as_str())
                .value("definition_hash", run.definition.hash.as_str())
                .value("status", run.status.as_str())
                .value("root_run", run.root_run.as_str())
                .value(
                    "parent_run",
                    optional_text(run.parent.as_ref().map(|parent| parent.run_id.as_str())),
                )
                .value("depth", i64::from(run.depth))
                .value("priority", i64::from(run.policy.priority))
                .value("pool", optional_text(run.policy.pool.as_deref()))
                .value("created_at", int(run.created_at.0)?)
                .value("head_seq", int(run.head_seq)?)
                .value("lease_owner", optional_text(lease_owner))
                .value("lease_epoch", lease_epoch)
                .value("record_json", json)
                .execute(db)
                .await?;
        } else {
            db.update(RUNS)
                .value("status", run.status.as_str())
                .value("head_seq", int(run.head_seq)?)
                .value("lease_owner", optional_text(lease_owner))
                .value("lease_epoch", lease_epoch)
                .value("record_json", json)
                .where_eq("run_id", run.id.as_str())
                .execute(db)
                .await?;
        }
        Ok(())
    }

    async fn task(&mut self, run: &RunId, task: TaskId) -> StorageResult<Option<TaskRecord>> {
        select_task(self.db(), run, task).await
    }

    async fn put_task(&mut self, task: &TaskRecord, created: bool) -> StorageResult<()> {
        let db = self.db();
        let json = encode(task)?;
        if created {
            db.insert(TASKS)
                .value("run_id", task.run_id.as_str())
                .value("task_id", int(task.id.0)?)
                .value(
                    "owner_task_id",
                    task.owner
                        .map(|owner| int(owner.0))
                        .transpose()?
                        .map_or(DatabaseValue::Null, DatabaseValue::Int64),
                )
                .value("kind", task.kind.as_str())
                .value("status", task.status().as_str())
                .value(
                    "step_key",
                    optional_text(task.step_key.as_ref().map(StepKey::as_str)),
                )
                .value("revision", int(task.revision)?)
                .value("record_json", json)
                .execute(db)
                .await?;
        } else {
            db.update(TASKS)
                .value("status", task.status().as_str())
                .value("revision", int(task.revision)?)
                .value("record_json", json)
                .where_eq("run_id", task.run_id.as_str())
                .where_eq("task_id", int(task.id.0)?)
                .execute(db)
                .await?;
        }
        Ok(())
    }

    async fn signal(
        &mut self,
        run: &RunId,
        task: TaskId,
        key: &SignalKey,
    ) -> StorageResult<Option<SignalRecord>> {
        select_signal(self.db(), run, task, key).await
    }

    async fn put_signal(&mut self, signal: &SignalRecord, created: bool) -> StorageResult<()> {
        let db = self.db();
        let json = encode(signal)?;
        if created {
            db.insert(SIGNALS)
                .value("run_id", signal.run_id.as_str())
                .value("task_id", int(signal.task_id.0)?)
                .value("signal", signal.key.signal.as_str())
                .value("signal_key", signal.key.key.as_str())
                .value("state", signal.state.as_str())
                .value("revision", int(signal.revision)?)
                .value("record_json", json)
                .execute(db)
                .await?;
        } else {
            db.update(SIGNALS)
                .value("state", signal.state.as_str())
                .value("revision", int(signal.revision)?)
                .value("record_json", json)
                .where_eq("run_id", signal.run_id.as_str())
                .where_eq("task_id", int(signal.task_id.0)?)
                .where_eq("signal", signal.key.signal.as_str())
                .where_eq("signal_key", signal.key.key.as_str())
                .execute(db)
                .await?;
        }
        Ok(())
    }

    async fn document(
        &mut self,
        run: &RunId,
        id: &DocumentId,
    ) -> StorageResult<Option<DocumentRecord>> {
        select_document(self.db(), run, id).await
    }

    async fn put_document(
        &mut self,
        document: &DocumentRecord,
        created: bool,
    ) -> StorageResult<()> {
        let db = self.db();
        let json = encode(document)?;
        if created {
            db.insert(DOCUMENTS)
                .value("run_id", document.run_id.as_str())
                .value("document_id", document.id.as_str())
                .value("kind", document.kind.as_str())
                .value("retired", i64::from(document.retired))
                .value("revision", int(document.revision)?)
                .value("record_json", json)
                .execute(db)
                .await?;
        } else {
            db.update(DOCUMENTS)
                .value("retired", i64::from(document.retired))
                .value("revision", int(document.revision)?)
                .value("record_json", json)
                .where_eq("run_id", document.run_id.as_str())
                .where_eq("document_id", document.id.as_str())
                .execute(db)
                .await?;
        }
        Ok(())
    }

    async fn put_output(&mut self, output: &OutputRecord) -> StorageResult<()> {
        let db = self.db();
        let partition = output
            .partition_key
            .as_ref()
            .map_or("", |partition| partition.as_str());
        db.delete(OUTPUTS)
            .where_eq("definition_name", output.definition.name.as_str())
            .where_eq("step_key", output.step_key.as_str())
            .where_eq("partition_key", partition)
            .execute(db)
            .await?;
        db.insert(OUTPUTS)
            .value("definition_name", output.definition.name.as_str())
            .value("step_key", output.step_key.as_str())
            .value("partition_key", partition)
            .value("definition_hash", output.definition.hash.as_str())
            .value("run_id", output.run_id.as_str())
            .value("task_id", int(output.task_id.0)?)
            .value("content_hash", output.content_hash.as_str())
            .value("at", int(output.at.0)?)
            .value("record_json", encode(output)?)
            .execute(db)
            .await?;
        db.delete(RUN_OUTPUTS)
            .where_eq("run_id", output.run_id.as_str())
            .where_eq("task_id", int(output.task_id.0)?)
            .execute(db)
            .await?;
        db.insert(RUN_OUTPUTS)
            .value("run_id", output.run_id.as_str())
            .value("task_id", int(output.task_id.0)?)
            .value("step_key", output.step_key.as_str())
            .value("record_json", encode(output)?)
            .execute(db)
            .await?;
        Ok(())
    }

    async fn append_commit(&mut self, commit: &Commit) -> StorageResult<()> {
        let db = self.db();
        db.insert(COMMITS)
            .value("run_id", commit.run_id.as_str())
            .value("seq", int(commit.seq)?)
            .value("at", int(commit.at.0)?)
            .value("commit_json", encode(commit)?)
            .execute(db)
            .await?;
        Ok(())
    }

    async fn submission(&mut self, key: &IdempotencyKey) -> StorageResult<Option<RunId>> {
        let db = self.db();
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

    async fn put_submission(
        &mut self,
        key: &IdempotencyKey,
        run: &RunId,
        at: Timestamp,
    ) -> StorageResult<()> {
        let db = self.db();
        db.insert(SUBMISSIONS)
            .value("idempotency_key", key.as_str())
            .value("run_id", run.as_str())
            .value("created_at", int(at.0)?)
            .execute(db)
            .await?;
        Ok(())
    }

    async fn has_definition(&mut self, definition: &DefinitionRef) -> StorageResult<bool> {
        let db = self.db();
        Ok(db
            .select(DEFINITIONS)
            .columns(&["hash"])
            .where_eq("name", definition.name.as_str())
            .where_eq("hash", definition.hash.as_str())
            .execute_first(db)
            .await?
            .is_some())
    }

    async fn put_definition(
        &mut self,
        definition: &DefinitionRef,
        workflow: &Workflow,
        at: Timestamp,
    ) -> StorageResult<()> {
        let db = self.db();
        let existing = db
            .select(DEFINITIONS)
            .columns(&["ordinal"])
            .where_eq("name", definition.name.as_str())
            .execute(db)
            .await?;
        let mut ordinal = 0;
        for row in &existing {
            ordinal = ordinal.max(unsigned(row, "ordinal")?);
        }
        db.insert(DEFINITIONS)
            .value("name", definition.name.as_str())
            .value("hash", definition.hash.as_str())
            .value("ordinal", int(ordinal + 1)?)
            .value("pinned_at", int(at.0)?)
            .value("body_json", encode(workflow)?)
            .execute(db)
            .await?;
        Ok(())
    }

    async fn count_descendants(&mut self, root: &RunId) -> StorageResult<u64> {
        let db = self.db();
        let rows = db
            .select(RUNS)
            .columns(&["run_id"])
            .where_eq("root_run", root.as_str())
            .where_not_eq("run_id", root.as_str())
            .execute(db)
            .await?;
        Ok(rows.len() as u64)
    }

    async fn trigger_cursor(&mut self, binding: &str) -> StorageResult<Option<TriggerCursor>> {
        trigger_rows::select_cursor(self.db(), binding).await
    }

    async fn put_trigger_cursor(
        &mut self,
        cursor: &TriggerCursor,
        created: bool,
    ) -> StorageResult<()> {
        trigger_rows::put_cursor(self.db(), cursor, created).await
    }

    async fn trigger_lease(&mut self, binding: &str) -> StorageResult<Option<LeaseState>> {
        trigger_rows::select_lease(self.db(), binding).await
    }

    async fn put_trigger_lease(
        &mut self,
        binding: &str,
        lease: &LeaseState,
        created: bool,
    ) -> StorageResult<()> {
        trigger_rows::put_lease(self.db(), binding, lease, created).await
    }
}
