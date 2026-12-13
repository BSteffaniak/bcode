//! In-memory storage for tests and embedding.
//!
//! Clones of a [`MemoryStorage`] share one store, so an engine can be dropped and another
//! opened over the same state to simulate a process restart.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use bcode_workflow_models::{
    Commit, DefinitionRef, DocumentId, DocumentRecord, IdempotencyKey, Lease, LeaseState,
    OutputRecord, OwnerId, PartitionKey, RunId, RunRecord, SignalKey, SignalRecord, StepKey,
    TaskId, TaskRecord, Timestamp, TriggerCursor, Workflow,
};
use tokio::sync::{Mutex, MutexGuard};

use super::apply::{self, Txn};
use super::triggers;
use super::{
    Admission, AdmitOutcome, AdvanceOutcome, CommitBatch, CommitOutcome, LeaseOutcome, OutputQuery,
    RunOrder, RunQuery, RunSnapshot, Storage, StorageReader, StorageResult, TriggerAdvance,
};

type OutputKey = (String, StepKey, Option<PartitionKey>);

#[derive(Debug, Default)]
struct RunEntry {
    record: Option<RunRecord>,
    commits: Vec<Commit>,
    tasks: BTreeMap<TaskId, TaskRecord>,
    signals: BTreeMap<(TaskId, SignalKey), SignalRecord>,
    documents: BTreeMap<DocumentId, DocumentRecord>,
    outputs: BTreeMap<TaskId, OutputRecord>,
}

#[derive(Debug, Default)]
struct State {
    runs: BTreeMap<RunId, RunEntry>,
    outputs: BTreeMap<OutputKey, OutputRecord>,
    submissions: BTreeMap<IdempotencyKey, RunId>,
    definitions: BTreeMap<DefinitionRef, (u64, Workflow)>,
    cursors: BTreeMap<String, TriggerCursor>,
    trigger_leases: BTreeMap<String, LeaseState>,
}

impl State {
    fn entry(&mut self, run: &RunId) -> &mut RunEntry {
        self.runs.entry(run.clone()).or_default()
    }
}

/// Reverses one write when a transaction is refused.
#[derive(Debug)]
enum Undo {
    Run(RunId, Option<RunRecord>),
    Task(RunId, TaskId, Option<TaskRecord>),
    Signal(RunId, TaskId, SignalKey, Option<SignalRecord>),
    Document(RunId, DocumentId, Option<DocumentRecord>),
    Output(OutputKey, Option<OutputRecord>),
    RunOutput(RunId, TaskId, Option<OutputRecord>),
    Commit(RunId),
    Submission(IdempotencyKey),
    Definition(DefinitionRef),
    Cursor(String, Option<TriggerCursor>),
    TriggerLease(String, Option<LeaseState>),
}

struct MemoryTxn<'a> {
    state: MutexGuard<'a, State>,
    undo: Vec<Undo>,
}

impl MemoryTxn<'_> {
    fn rollback(mut self) {
        while let Some(undo) = self.undo.pop() {
            let state = &mut *self.state;
            match undo {
                Undo::Run(run, previous) => match previous {
                    Some(record) => state.entry(&run).record = Some(record),
                    None => {
                        state.runs.remove(&run);
                    }
                },
                Undo::Task(run, id, previous) => {
                    let tasks = &mut state.entry(&run).tasks;
                    match previous {
                        Some(record) => tasks.insert(id, record),
                        None => tasks.remove(&id),
                    };
                }
                Undo::Signal(run, task, key, previous) => {
                    let signals = &mut state.entry(&run).signals;
                    match previous {
                        Some(record) => signals.insert((task, key), record),
                        None => signals.remove(&(task, key)),
                    };
                }
                Undo::Document(run, id, previous) => {
                    let documents = &mut state.entry(&run).documents;
                    match previous {
                        Some(record) => documents.insert(id, record),
                        None => documents.remove(&id),
                    };
                }
                Undo::Output(key, previous) => {
                    match previous {
                        Some(record) => state.outputs.insert(key, record),
                        None => state.outputs.remove(&key),
                    };
                }
                Undo::RunOutput(run, task, previous) => {
                    let outputs = &mut state.entry(&run).outputs;
                    match previous {
                        Some(record) => outputs.insert(task, record),
                        None => outputs.remove(&task),
                    };
                }
                Undo::Commit(run) => {
                    state.entry(&run).commits.pop();
                }
                Undo::Submission(key) => {
                    state.submissions.remove(&key);
                }
                Undo::Definition(definition) => {
                    state.definitions.remove(&definition);
                }
                Undo::Cursor(binding, previous) => {
                    match previous {
                        Some(cursor) => state.cursors.insert(binding, cursor),
                        None => state.cursors.remove(&binding),
                    };
                }
                Undo::TriggerLease(binding, previous) => {
                    match previous {
                        Some(lease) => state.trigger_leases.insert(binding, lease),
                        None => state.trigger_leases.remove(&binding),
                    };
                }
            }
        }
    }
}

#[async_trait]
impl Txn for MemoryTxn<'_> {
    async fn run(&mut self, run: &RunId) -> StorageResult<Option<RunRecord>> {
        Ok(self
            .state
            .runs
            .get(run)
            .and_then(|entry| entry.record.clone()))
    }

    async fn put_run(&mut self, run: &RunRecord, _created: bool) -> StorageResult<()> {
        let previous = self
            .state
            .runs
            .get(&run.id)
            .and_then(|entry| entry.record.clone());
        self.undo.push(Undo::Run(run.id.clone(), previous));
        self.state.entry(&run.id).record = Some(run.clone());
        Ok(())
    }

    async fn task(&mut self, run: &RunId, task: TaskId) -> StorageResult<Option<TaskRecord>> {
        Ok(self
            .state
            .runs
            .get(run)
            .and_then(|entry| entry.tasks.get(&task).cloned()))
    }

    async fn put_task(&mut self, task: &TaskRecord, _created: bool) -> StorageResult<()> {
        let previous = self
            .state
            .entry(&task.run_id)
            .tasks
            .insert(task.id, task.clone());
        self.undo
            .push(Undo::Task(task.run_id.clone(), task.id, previous));
        Ok(())
    }

    async fn signal(
        &mut self,
        run: &RunId,
        task: TaskId,
        key: &SignalKey,
    ) -> StorageResult<Option<SignalRecord>> {
        Ok(self
            .state
            .runs
            .get(run)
            .and_then(|entry| entry.signals.get(&(task, key.clone())).cloned()))
    }

    async fn put_signal(&mut self, signal: &SignalRecord, _created: bool) -> StorageResult<()> {
        let previous = self
            .state
            .entry(&signal.run_id)
            .signals
            .insert((signal.task_id, signal.key.clone()), signal.clone());
        self.undo.push(Undo::Signal(
            signal.run_id.clone(),
            signal.task_id,
            signal.key.clone(),
            previous,
        ));
        Ok(())
    }

    async fn document(
        &mut self,
        run: &RunId,
        id: &DocumentId,
    ) -> StorageResult<Option<DocumentRecord>> {
        Ok(self
            .state
            .runs
            .get(run)
            .and_then(|entry| entry.documents.get(id).cloned()))
    }

    async fn put_document(
        &mut self,
        document: &DocumentRecord,
        _created: bool,
    ) -> StorageResult<()> {
        let previous = self
            .state
            .entry(&document.run_id)
            .documents
            .insert(document.id.clone(), document.clone());
        self.undo.push(Undo::Document(
            document.run_id.clone(),
            document.id.clone(),
            previous,
        ));
        Ok(())
    }

    async fn put_output(&mut self, output: &OutputRecord) -> StorageResult<()> {
        let key = (
            output.definition.name.clone(),
            output.step_key.clone(),
            output.partition_key.clone(),
        );
        let previous = self.state.outputs.insert(key.clone(), output.clone());
        self.undo.push(Undo::Output(key, previous));
        let previous = self
            .state
            .entry(&output.run_id)
            .outputs
            .insert(output.task_id, output.clone());
        self.undo.push(Undo::RunOutput(
            output.run_id.clone(),
            output.task_id,
            previous,
        ));
        Ok(())
    }

    async fn append_commit(&mut self, commit: &Commit) -> StorageResult<()> {
        self.state
            .entry(&commit.run_id)
            .commits
            .push(commit.clone());
        self.undo.push(Undo::Commit(commit.run_id.clone()));
        Ok(())
    }

    async fn submission(&mut self, key: &IdempotencyKey) -> StorageResult<Option<RunId>> {
        Ok(self.state.submissions.get(key).cloned())
    }

    async fn put_submission(
        &mut self,
        key: &IdempotencyKey,
        run: &RunId,
        _at: Timestamp,
    ) -> StorageResult<()> {
        self.state.submissions.insert(key.clone(), run.clone());
        self.undo.push(Undo::Submission(key.clone()));
        Ok(())
    }

    async fn has_definition(&mut self, definition: &DefinitionRef) -> StorageResult<bool> {
        Ok(self.state.definitions.contains_key(definition))
    }

    async fn put_definition(
        &mut self,
        definition: &DefinitionRef,
        workflow: &Workflow,
        _at: Timestamp,
    ) -> StorageResult<()> {
        let ordinal = self.state.definitions.len() as u64 + 1;
        self.state
            .definitions
            .insert(definition.clone(), (ordinal, workflow.clone()));
        self.undo.push(Undo::Definition(definition.clone()));
        Ok(())
    }

    async fn count_descendants(&mut self, root: &RunId) -> StorageResult<u64> {
        Ok(self
            .state
            .runs
            .values()
            .filter_map(|entry| entry.record.as_ref())
            .filter(|run| run.root_run == *root && run.id != *root)
            .count() as u64)
    }

    async fn trigger_cursor(&mut self, binding: &str) -> StorageResult<Option<TriggerCursor>> {
        Ok(self.state.cursors.get(binding).cloned())
    }

    async fn put_trigger_cursor(
        &mut self,
        cursor: &TriggerCursor,
        _created: bool,
    ) -> StorageResult<()> {
        let previous = self
            .state
            .cursors
            .insert(cursor.binding.clone(), cursor.clone());
        self.undo
            .push(Undo::Cursor(cursor.binding.clone(), previous));
        Ok(())
    }

    async fn trigger_lease(&mut self, binding: &str) -> StorageResult<Option<LeaseState>> {
        Ok(self.state.trigger_leases.get(binding).cloned())
    }

    async fn put_trigger_lease(
        &mut self,
        binding: &str,
        lease: &LeaseState,
        _created: bool,
    ) -> StorageResult<()> {
        let previous = self
            .state
            .trigger_leases
            .insert(binding.to_owned(), lease.clone());
        self.undo
            .push(Undo::TriggerLease(binding.to_owned(), previous));
        Ok(())
    }
}

/// Shared in-memory storage.
#[derive(Debug, Clone, Default)]
pub struct MemoryStorage {
    state: Arc<Mutex<State>>,
}

impl MemoryStorage {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    async fn begin(&self) -> MemoryTxn<'_> {
        MemoryTxn {
            state: self.state.lock().await,
            undo: Vec::new(),
        }
    }
}

#[async_trait]
impl StorageReader for MemoryStorage {
    async fn run(&self, run: &RunId) -> StorageResult<Option<RunRecord>> {
        let state = self.state.lock().await;
        Ok(state.runs.get(run).and_then(|entry| entry.record.clone()))
    }

    async fn runs(&self, query: &RunQuery) -> StorageResult<Vec<RunRecord>> {
        let state = self.state.lock().await;
        let limit = if query.limit == 0 {
            usize::MAX
        } else {
            query.limit
        };
        let mut runs: Vec<RunRecord> = state
            .runs
            .values()
            .filter_map(|entry| entry.record.as_ref())
            .filter(|run| query.status.is_none_or(|status| run.status == status))
            .filter(|run| {
                query
                    .root_run
                    .as_ref()
                    .is_none_or(|root| run.root_run == *root)
            })
            .cloned()
            .collect();
        drop(state);
        match query.order {
            RunOrder::Identity => {
                runs.retain(|run| query.after.as_ref().is_none_or(|after| run.id > *after));
            }
            RunOrder::NewestFirst => {
                runs.sort_by(|a, b| {
                    b.created_at
                        .cmp(&a.created_at)
                        .then_with(|| b.id.cmp(&a.id))
                });
                if let Some(before) = &query.before {
                    runs.retain(|run| {
                        (run.created_at, &run.id) < (before.created_at, &before.run_id)
                    });
                }
            }
        }
        runs.truncate(limit);
        Ok(runs)
    }

    async fn submission(&self, key: &IdempotencyKey) -> StorageResult<Option<RunId>> {
        Ok(self.state.lock().await.submissions.get(key).cloned())
    }

    async fn definition(&self, definition: &DefinitionRef) -> StorageResult<Option<Workflow>> {
        Ok(self
            .state
            .lock()
            .await
            .definitions
            .get(definition)
            .map(|(_, workflow)| workflow.clone()))
    }

    async fn latest_definition(&self, name: &str) -> StorageResult<Option<DefinitionRef>> {
        Ok(self
            .state
            .lock()
            .await
            .definitions
            .iter()
            .filter(|(definition, _)| definition.name == name)
            .max_by_key(|(_, (ordinal, _))| *ordinal)
            .map(|(definition, _)| definition.clone()))
    }

    async fn commits(&self, run: &RunId, after: u64, limit: usize) -> StorageResult<Vec<Commit>> {
        let state = self.state.lock().await;
        Ok(state
            .runs
            .get(run)
            .map(|entry| {
                entry
                    .commits
                    .iter()
                    .filter(|commit| commit.seq > after)
                    .take(limit)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn snapshot(&self, run: &RunId) -> StorageResult<Option<RunSnapshot>> {
        let state = self.state.lock().await;
        Ok(state.runs.get(run).and_then(|entry| {
            entry.record.clone().map(|record| RunSnapshot {
                run: record,
                tasks: entry.tasks.values().cloned().collect(),
            })
        }))
    }

    async fn task(&self, run: &RunId, task: TaskId) -> StorageResult<Option<TaskRecord>> {
        let state = self.state.lock().await;
        Ok(state
            .runs
            .get(run)
            .and_then(|entry| entry.tasks.get(&task).cloned()))
    }

    async fn tasks(&self, run: &RunId) -> StorageResult<Vec<TaskRecord>> {
        let state = self.state.lock().await;
        Ok(state
            .runs
            .get(run)
            .map(|entry| entry.tasks.values().cloned().collect())
            .unwrap_or_default())
    }

    async fn children(&self, run: &RunId, owner: TaskId) -> StorageResult<Vec<TaskRecord>> {
        let state = self.state.lock().await;
        Ok(state
            .runs
            .get(run)
            .map(|entry| {
                entry
                    .tasks
                    .values()
                    .filter(|task| task.owner == Some(owner))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn signals(&self, run: &RunId, task: TaskId) -> StorageResult<Vec<SignalRecord>> {
        let state = self.state.lock().await;
        Ok(state
            .runs
            .get(run)
            .map(|entry| {
                entry
                    .signals
                    .iter()
                    .filter(|((owner, _), _)| *owner == task)
                    .map(|(_, signal)| signal.clone())
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn signal(
        &self,
        run: &RunId,
        task: TaskId,
        key: &SignalKey,
    ) -> StorageResult<Option<SignalRecord>> {
        let state = self.state.lock().await;
        Ok(state
            .runs
            .get(run)
            .and_then(|entry| entry.signals.get(&(task, key.clone())).cloned()))
    }

    async fn document(
        &self,
        run: &RunId,
        id: &DocumentId,
    ) -> StorageResult<Option<DocumentRecord>> {
        let state = self.state.lock().await;
        Ok(state
            .runs
            .get(run)
            .and_then(|entry| entry.documents.get(id).cloned()))
    }

    async fn documents(&self, run: &RunId) -> StorageResult<Vec<DocumentRecord>> {
        let state = self.state.lock().await;
        Ok(state
            .runs
            .get(run)
            .map(|entry| entry.documents.values().cloned().collect())
            .unwrap_or_default())
    }

    async fn outputs(&self, query: &OutputQuery) -> StorageResult<Vec<OutputRecord>> {
        let state = self.state.lock().await;
        Ok(state
            .outputs
            .iter()
            .filter(|((definition, step, partition), _)| {
                *definition == query.definition
                    && query.step_key.as_ref().is_none_or(|key| key == step)
                    && query
                        .partition_key
                        .as_ref()
                        .is_none_or(|key| partition.as_ref() == Some(key))
            })
            .map(|(_, output)| output.clone())
            .collect())
    }

    async fn run_outputs(&self, run: &RunId) -> StorageResult<Vec<OutputRecord>> {
        let state = self.state.lock().await;
        Ok(state
            .runs
            .get(run)
            .map(|entry| entry.outputs.values().cloned().collect())
            .unwrap_or_default())
    }

    async fn trigger_cursor(&self, binding: &str) -> StorageResult<Option<TriggerCursor>> {
        Ok(self.state.lock().await.cursors.get(binding).cloned())
    }

    async fn trigger_lease(&self, binding: &str) -> StorageResult<Option<LeaseState>> {
        Ok(self.state.lock().await.trigger_leases.get(binding).cloned())
    }
}

fn finish<O>(
    txn: MemoryTxn<'_>,
    outcome: StorageResult<O>,
    keep: impl FnOnce(&O) -> bool,
) -> StorageResult<O> {
    if !outcome.as_ref().is_ok_and(keep) {
        txn.rollback();
    }
    outcome
}

#[async_trait]
impl Storage for MemoryStorage {
    async fn admit(&self, admission: Admission) -> StorageResult<AdmitOutcome> {
        let mut txn = self.begin().await;
        let outcome = apply::admit(&mut txn, admission).await;
        finish(txn, outcome, |outcome| {
            matches!(
                outcome,
                AdmitOutcome::Admitted(_) | AdmitOutcome::Existing(_)
            )
        })
    }

    async fn commit(&self, batch: CommitBatch) -> StorageResult<CommitOutcome> {
        let mut txn = self.begin().await;
        let outcome = apply::commit(&mut txn, batch).await;
        finish(txn, outcome, |outcome| {
            matches!(outcome, CommitOutcome::Stored { .. })
        })
    }

    async fn acquire_lease(
        &self,
        run: &RunId,
        owner: &OwnerId,
        now: Timestamp,
        ttl_ms: u64,
    ) -> StorageResult<LeaseOutcome> {
        let mut txn = self.begin().await;
        let outcome = apply::acquire(&mut txn, run, owner, now, ttl_ms).await;
        finish(txn, outcome, |outcome| {
            matches!(outcome, LeaseOutcome::Held(_))
        })
    }

    async fn renew_lease(
        &self,
        run: &RunId,
        lease: &Lease,
        now: Timestamp,
    ) -> StorageResult<LeaseOutcome> {
        let mut txn = self.begin().await;
        let outcome = apply::renew(&mut txn, run, lease, now).await;
        finish(txn, outcome, |outcome| {
            matches!(outcome, LeaseOutcome::Held(_))
        })
    }

    async fn release_lease(
        &self,
        run: &RunId,
        lease: &Lease,
        now: Timestamp,
    ) -> StorageResult<LeaseOutcome> {
        let mut txn = self.begin().await;
        let outcome = apply::release(&mut txn, run, lease, now).await;
        finish(txn, outcome, |outcome| {
            matches!(outcome, LeaseOutcome::Held(_))
        })
    }

    async fn pin_definition(
        &self,
        definition: &DefinitionRef,
        workflow: &Workflow,
        at: Timestamp,
    ) -> StorageResult<bool> {
        let mut txn = self.begin().await;
        let outcome = apply::pin(&mut txn, definition, workflow, at).await;
        finish(txn, outcome, |_| true)
    }

    async fn advance_trigger_cursor(
        &self,
        advance: TriggerAdvance,
    ) -> StorageResult<AdvanceOutcome> {
        let mut txn = self.begin().await;
        let outcome = triggers::advance_alone(&mut txn, &advance).await;
        finish(txn, outcome, |outcome| {
            matches!(outcome, AdvanceOutcome::Advanced)
        })
    }

    async fn acquire_trigger_lease(
        &self,
        binding: &str,
        owner: &OwnerId,
        now: Timestamp,
        ttl_ms: u64,
    ) -> StorageResult<LeaseOutcome> {
        let mut txn = self.begin().await;
        let outcome = triggers::acquire(&mut txn, binding, owner, now, ttl_ms).await;
        finish(txn, outcome, |outcome| {
            matches!(outcome, LeaseOutcome::Held(_))
        })
    }

    async fn renew_trigger_lease(
        &self,
        binding: &str,
        lease: &Lease,
        now: Timestamp,
    ) -> StorageResult<LeaseOutcome> {
        let mut txn = self.begin().await;
        let outcome = triggers::touch(&mut txn, binding, lease, now, false).await;
        finish(txn, outcome, |outcome| {
            matches!(outcome, LeaseOutcome::Held(_))
        })
    }

    async fn release_trigger_lease(
        &self,
        binding: &str,
        lease: &Lease,
        now: Timestamp,
    ) -> StorageResult<LeaseOutcome> {
        let mut txn = self.begin().await;
        let outcome = triggers::touch(&mut txn, binding, lease, now, true).await;
        finish(txn, outcome, |outcome| {
            matches!(outcome, LeaseOutcome::Held(_))
        })
    }
}
