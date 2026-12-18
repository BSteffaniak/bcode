//! Backend-independent commit, admission and lease rules.
//!
//! Each backend implements [`Txn`] over one of its transactions. The rules here decide what a
//! write may do; a backend commits the transaction when they return a stored outcome and
//! rolls it back otherwise, so a refused write stores nothing.

use async_trait::async_trait;
use bcode_workflow_models::{
    Commit, CommitAuthor, CommitRecord, DefinitionRef, DocumentId, DocumentRecord, IdempotencyKey,
    Lease, LeaseState, OutputRecord, OwnerId, RunId, RunRecord, RunStatus, SignalKey, SignalRecord,
    TaskId, TaskRecord, Timestamp, TriggerCursor, Workflow,
};

use super::{
    Admission, AdmitOutcome, Authority, CommitBatch, CommitOutcome, LeaseOutcome, Precondition,
    StorageResult,
};
use crate::error::Refusal;

/// Primitive reads and writes inside one backend transaction. Reads observe earlier writes of
/// the same transaction.
#[async_trait]
pub trait Txn: Send {
    async fn run(&mut self, run: &RunId) -> StorageResult<Option<RunRecord>>;
    async fn put_run(&mut self, run: &RunRecord, created: bool) -> StorageResult<()>;
    async fn task(&mut self, run: &RunId, task: TaskId) -> StorageResult<Option<TaskRecord>>;
    async fn put_task(&mut self, task: &TaskRecord, created: bool) -> StorageResult<()>;
    async fn signal(
        &mut self,
        run: &RunId,
        task: TaskId,
        key: &SignalKey,
    ) -> StorageResult<Option<SignalRecord>>;
    async fn put_signal(&mut self, signal: &SignalRecord, created: bool) -> StorageResult<()>;
    async fn document(
        &mut self,
        run: &RunId,
        id: &DocumentId,
    ) -> StorageResult<Option<DocumentRecord>>;
    async fn put_document(&mut self, document: &DocumentRecord, created: bool)
    -> StorageResult<()>;
    async fn put_output(&mut self, output: &OutputRecord) -> StorageResult<()>;
    async fn append_commit(&mut self, commit: &Commit) -> StorageResult<()>;
    async fn submission(&mut self, key: &IdempotencyKey) -> StorageResult<Option<RunId>>;
    async fn put_submission(
        &mut self,
        key: &IdempotencyKey,
        run: &RunId,
        at: Timestamp,
    ) -> StorageResult<()>;
    async fn has_definition(&mut self, definition: &DefinitionRef) -> StorageResult<bool>;
    async fn put_definition(
        &mut self,
        definition: &DefinitionRef,
        workflow: &Workflow,
        at: Timestamp,
    ) -> StorageResult<()>;
    async fn count_descendants(&mut self, root: &RunId) -> StorageResult<u64>;
    async fn trigger_cursor(&mut self, binding: &str) -> StorageResult<Option<TriggerCursor>>;
    async fn put_trigger_cursor(
        &mut self,
        cursor: &TriggerCursor,
        created: bool,
    ) -> StorageResult<()>;
    async fn trigger_lease(&mut self, binding: &str) -> StorageResult<Option<LeaseState>>;
    async fn put_trigger_lease(
        &mut self,
        binding: &str,
        lease: &LeaseState,
        created: bool,
    ) -> StorageResult<()>;
}

fn revision_follows(stored: Option<u64>, next: u64) -> bool {
    stored.map_or(next == 1, |stored| stored.checked_add(1) == Some(next))
}

/// Pin a definition under its identity unless it is pinned. Returns whether it was new.
pub async fn pin<T: Txn + ?Sized>(
    txn: &mut T,
    definition: &DefinitionRef,
    workflow: &Workflow,
    at: Timestamp,
) -> StorageResult<bool> {
    if txn.has_definition(definition).await? {
        return Ok(false);
    }
    txn.put_definition(definition, workflow, at).await?;
    Ok(true)
}

/// Create a run with its first commit.
pub async fn admit<T: Txn + ?Sized>(
    txn: &mut T,
    admission: Admission,
) -> StorageResult<AdmitOutcome> {
    let Admission {
        mut run,
        workflow,
        root_task,
        max_descendants,
        trigger,
    } = admission;
    if let Some(advance) = &trigger
        && let Err(refusal) = super::triggers::advance(txn, advance).await?
    {
        return Ok(AdmitOutcome::Refused(refusal));
    }
    if let Some(key) = &run.idempotency_key
        && let Some(existing) = txn.submission(key).await?
    {
        return Ok(txn.run(&existing).await?.map_or(
            AdmitOutcome::Refused(Refusal::RunNotFound),
            AdmitOutcome::Existing,
        ));
    }
    if txn.run(&run.id).await?.is_some() {
        return Ok(AdmitOutcome::Refused(Refusal::Conflict(format!(
            "run {} exists",
            run.id
        ))));
    }
    if run.parent.is_some()
        && let Some(max) = max_descendants
    {
        let count = txn.count_descendants(&run.root_run).await?;
        if count >= max {
            return Ok(AdmitOutcome::Refused(Refusal::LimitExceeded(format!(
                "root run {} already has {count} descendant runs; the limit is {max}",
                run.root_run
            ))));
        }
    }
    if !txn.has_definition(&run.definition).await? {
        match &workflow {
            Some(workflow) => {
                txn.put_definition(&run.definition, workflow, run.created_at)
                    .await?;
            }
            None => {
                return Ok(AdmitOutcome::Refused(Refusal::NotPermitted(format!(
                    "definition {} is not pinned",
                    run.definition
                ))));
            }
        }
    }
    if root_task.revision != 1 || root_task.run_id != run.id {
        return Ok(AdmitOutcome::Refused(Refusal::Conflict(
            "root task must be a new task of the run".into(),
        )));
    }
    let mut records = vec![CommitRecord::Task(Box::new(root_task.clone()))];
    if let Some(lease) = &run.lease {
        records.push(CommitRecord::LeaseAcquired {
            owner: lease.owner.clone(),
            epoch: lease.epoch,
        });
    }
    run.head_seq = 1;
    txn.put_run(&run, true).await?;
    txn.put_task(&root_task, true).await?;
    txn.append_commit(&Commit {
        run_id: run.id.clone(),
        seq: 1,
        at: run.created_at,
        author: CommitAuthor::Admission,
        records,
    })
    .await?;
    if let Some(key) = &run.idempotency_key {
        txn.put_submission(key, &run.id, run.created_at).await?;
    }
    Ok(AdmitOutcome::Admitted(run))
}

const fn external_permitted(record: &CommitRecord) -> bool {
    matches!(
        record,
        CommitRecord::Signal(_)
            | CommitRecord::AbortRequested { .. }
            | CommitRecord::SessionDetached
    )
}

fn lease_matches(run: &RunRecord, lease: &Lease) -> bool {
    run.lease.as_ref().is_some_and(|state| {
        !state.released && state.owner == lease.owner && state.epoch == lease.epoch
    })
}

fn current_lease(run: &RunRecord) -> Option<Lease> {
    run.lease
        .as_ref()
        .filter(|state| !state.released)
        .map(LeaseState::token)
}

/// Append a commit and apply it to projections.
pub async fn commit<T: Txn + ?Sized>(
    txn: &mut T,
    batch: CommitBatch,
) -> StorageResult<CommitOutcome> {
    let CommitBatch {
        run_id,
        authority,
        preconditions,
        records,
        deliveries,
        at,
    } = batch;
    let Some(mut run) = txn.run(&run_id).await? else {
        return Ok(CommitOutcome::Refused(Refusal::RunNotFound));
    };
    let author = match &authority {
        Authority::Lease(lease) => {
            if !lease_matches(&run, lease) {
                return Ok(CommitOutcome::Refused(Refusal::StaleLease {
                    current: current_lease(&run),
                }));
            }
            CommitAuthor::Owner {
                owner: lease.owner.clone(),
                epoch: lease.epoch,
            }
        }
        Authority::External => {
            if let Some(record) = records.iter().find(|record| !external_permitted(record)) {
                return Ok(CommitOutcome::Refused(Refusal::NotPermitted(format!(
                    "external commits may not write {record:?}"
                ))));
            }
            CommitAuthor::External
        }
    };
    let detach_only = !records.is_empty()
        && records
            .iter()
            .all(|record| matches!(record, CommitRecord::SessionDetached));
    if run.status.is_terminal() && !detach_only {
        return Ok(CommitOutcome::Refused(Refusal::RunEnded));
    }
    if records.iter().any(|record| {
        matches!(
            record,
            CommitRecord::LeaseAcquired { .. } | CommitRecord::LeaseReleased { .. }
        )
    }) {
        return Ok(CommitOutcome::Refused(Refusal::NotPermitted(
            "lease records are written only by lease operations".into(),
        )));
    }
    for precondition in &preconditions {
        match precondition {
            Precondition::RunActive => {}
            Precondition::TaskLive(task) => match txn.task(&run_id, *task).await? {
                None => return Ok(CommitOutcome::Refused(Refusal::TaskNotFound(*task))),
                Some(record) if !record.is_live() => {
                    return Ok(CommitOutcome::Refused(Refusal::TaskNotLive(*task)));
                }
                Some(_) => {}
            },
        }
    }
    for record in &records {
        if let Some(refusal) = apply_record(txn, &mut run, record, at).await? {
            return Ok(CommitOutcome::Refused(refusal));
        }
    }
    let seq = run.head_seq + 1;
    run.head_seq = seq;
    txn.put_run(&run, false).await?;
    txn.append_commit(&Commit {
        run_id: run_id.clone(),
        seq,
        at,
        author,
        records,
    })
    .await?;
    for delivery in deliveries {
        deliver(txn, delivery, at).await?;
    }
    Ok(CommitOutcome::Stored { seq })
}

async fn apply_record<T: Txn + ?Sized>(
    txn: &mut T,
    run: &mut RunRecord,
    record: &CommitRecord,
    at: Timestamp,
) -> StorageResult<Option<Refusal>> {
    match record {
        CommitRecord::Task(task) => {
            if task.run_id != run.id {
                return Ok(Some(Refusal::Conflict(format!(
                    "task {} of another run",
                    crate::models::task_label(task.id)
                ))));
            }
            let stored = txn.task(&run.id, task.id).await?;
            if stored.as_ref().is_some_and(|stored| !stored.is_live()) {
                return Ok(Some(Refusal::Conflict(format!(
                    "task {} is terminal",
                    crate::models::task_label(task.id)
                ))));
            }
            if !revision_follows(stored.as_ref().map(|stored| stored.revision), task.revision) {
                return Ok(Some(Refusal::Conflict(format!(
                    "task {}",
                    crate::models::task_label(task.id)
                ))));
            }
            txn.put_task(task, stored.is_none()).await?;
        }
        CommitRecord::Signal(signal) => {
            if signal.run_id != run.id {
                return Ok(Some(Refusal::Conflict("signal of another run".into())));
            }
            let stored = txn.signal(&run.id, signal.task_id, &signal.key).await?;
            if let Some(stored) = &stored
                && signal.revision == 1
            {
                return Ok(Some(Refusal::SignalExists(stored.state)));
            }
            if !revision_follows(
                stored.as_ref().map(|stored| stored.revision),
                signal.revision,
            ) {
                return Ok(Some(Refusal::Conflict(format!("signal {}", signal.key))));
            }
            txn.put_signal(signal, stored.is_none()).await?;
        }
        CommitRecord::Document(document) => {
            if document.run_id != run.id {
                return Ok(Some(Refusal::Conflict("document of another run".into())));
            }
            let stored = txn.document(&run.id, &document.id).await?;
            if stored.as_ref().is_some_and(|stored| stored.retired) {
                return Ok(Some(Refusal::Conflict(format!(
                    "document {} is retired",
                    document.id
                ))));
            }
            if !revision_follows(
                stored.as_ref().map(|stored| stored.revision),
                document.revision,
            ) {
                return Ok(Some(Refusal::Conflict(format!("document {}", document.id))));
            }
            txn.put_document(document, stored.is_none()).await?;
        }
        CommitRecord::Output(output) => {
            txn.put_output(output).await?;
        }
        CommitRecord::RunStatus { status } => {
            run.status = *status;
            if status.is_terminal() {
                run.ended_at = Some(at);
            }
        }
        CommitRecord::SessionDetached => {
            run.session = None;
        }
        CommitRecord::PlanEdited(_)
        | CommitRecord::AbortRequested { .. }
        | CommitRecord::LeaseAcquired { .. }
        | CommitRecord::LeaseReleased { .. } => {}
    }
    Ok(None)
}

async fn deliver<T: Txn + ?Sized>(
    txn: &mut T,
    delivery: SignalRecord,
    at: Timestamp,
) -> StorageResult<()> {
    let Some(mut target) = txn.run(&delivery.run_id).await? else {
        return Ok(());
    };
    if target.status.is_terminal() {
        return Ok(());
    }
    let live = txn
        .task(&delivery.run_id, delivery.task_id)
        .await?
        .is_some_and(|task| task.is_live());
    if !live
        || txn
            .signal(&delivery.run_id, delivery.task_id, &delivery.key)
            .await?
            .is_some()
    {
        return Ok(());
    }
    let delivery = SignalRecord {
        revision: 1,
        ..delivery
    };
    txn.put_signal(&delivery, true).await?;
    let seq = target.head_seq + 1;
    target.head_seq = seq;
    txn.put_run(&target, false).await?;
    txn.append_commit(&Commit {
        run_id: target.id.clone(),
        seq,
        at,
        author: CommitAuthor::External,
        records: vec![CommitRecord::Signal(delivery)],
    })
    .await
}

/// Acquire a run's lease.
pub async fn acquire<T: Txn + ?Sized>(
    txn: &mut T,
    run_id: &RunId,
    owner: &OwnerId,
    now: Timestamp,
    ttl_ms: u64,
) -> StorageResult<LeaseOutcome> {
    let Some(mut run) = txn.run(run_id).await? else {
        return Ok(LeaseOutcome::Refused(Refusal::RunNotFound));
    };
    if run.status != RunStatus::Active {
        return Ok(LeaseOutcome::Refused(Refusal::RunEnded));
    }
    let epoch = match &run.lease {
        None => 1,
        Some(state) if state.is_available(now) || state.owner == *owner => state.epoch + 1,
        Some(state) => {
            return Ok(LeaseOutcome::Refused(Refusal::LeaseBusy {
                holder: state.token(),
            }));
        }
    };
    run.lease = Some(LeaseState {
        owner: owner.clone(),
        epoch,
        heartbeat_at: now,
        ttl_ms,
        released: false,
    });
    let seq = run.head_seq + 1;
    run.head_seq = seq;
    txn.put_run(&run, false).await?;
    txn.append_commit(&Commit {
        run_id: run_id.clone(),
        seq,
        at: now,
        author: CommitAuthor::Owner {
            owner: owner.clone(),
            epoch,
        },
        records: vec![CommitRecord::LeaseAcquired {
            owner: owner.clone(),
            epoch,
        }],
    })
    .await?;
    Ok(LeaseOutcome::Held(Lease {
        owner: owner.clone(),
        epoch,
    }))
}

/// Renew a lease's heartbeat.
pub async fn renew<T: Txn + ?Sized>(
    txn: &mut T,
    run_id: &RunId,
    lease: &Lease,
    now: Timestamp,
) -> StorageResult<LeaseOutcome> {
    let Some(mut run) = txn.run(run_id).await? else {
        return Ok(LeaseOutcome::Refused(Refusal::RunNotFound));
    };
    if !lease_matches(&run, lease) {
        return Ok(LeaseOutcome::Refused(Refusal::StaleLease {
            current: current_lease(&run),
        }));
    }
    if let Some(state) = &mut run.lease {
        state.heartbeat_at = now;
    }
    txn.put_run(&run, false).await?;
    Ok(LeaseOutcome::Held(lease.clone()))
}

/// Release a lease.
pub async fn release<T: Txn + ?Sized>(
    txn: &mut T,
    run_id: &RunId,
    lease: &Lease,
    now: Timestamp,
) -> StorageResult<LeaseOutcome> {
    let Some(mut run) = txn.run(run_id).await? else {
        return Ok(LeaseOutcome::Refused(Refusal::RunNotFound));
    };
    if !lease_matches(&run, lease) {
        return Ok(LeaseOutcome::Refused(Refusal::StaleLease {
            current: current_lease(&run),
        }));
    }
    if let Some(state) = &mut run.lease {
        state.released = true;
    }
    let seq = run.head_seq + 1;
    run.head_seq = seq;
    txn.put_run(&run, false).await?;
    txn.append_commit(&Commit {
        run_id: run_id.clone(),
        seq,
        at: now,
        author: CommitAuthor::Owner {
            owner: lease.owner.clone(),
            epoch: lease.epoch,
        },
        records: vec![CommitRecord::LeaseReleased {
            owner: lease.owner.clone(),
            epoch: lease.epoch,
        }],
    })
    .await?;
    Ok(LeaseOutcome::Held(lease.clone()))
}
