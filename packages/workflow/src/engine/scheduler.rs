//! One scheduling pass: lease upkeep, recovery, reconciliation and reservation.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use bcode_workflow_models::{
    CommitAuthor, CommitRecord, EffectClass, FailureClass, RunId, RunStatus, TaskError,
    TaskOutcome, TaskRecord, TaskState, TaskStatus, Timestamp,
};

use super::admission;
use super::assemble::{finalize, hold};
use super::core::{Core, OwnedRun};
use super::invocation::{Invocation, invoke};
use super::reconcile::{Input, Reconciled, reconcile};
use crate::error::{EngineError, Refusal};
use crate::registry::{Blocked, TaskKind};
use crate::storage::{Authority, CommitBatch, CommitOutcome, LeaseOutcome, RunQuery};

const ADOPT_PAGE: usize = 128;
const INBOX_PAGE: usize = 256;

/// What one scheduling pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TickReport {
    /// Commits this engine made during the pass.
    pub commits: u64,
    /// Tasks whose phases ran.
    pub invoked: usize,
    /// Tasks that cannot run with the registered kinds.
    pub blocked: usize,
    /// The earliest sleep deadline among owned runs.
    pub next_wake: Option<Timestamp>,
}

impl TickReport {
    /// Whether the pass changed anything.
    #[must_use]
    pub const fn progressed(&self) -> bool {
        self.commits > 0 || self.invoked > 0
    }
}

struct Candidate {
    owned: Arc<OwnedRun>,
    pending: Vec<TaskRecord>,
    live_children: BTreeMap<bcode_workflow_models::TaskId, bool>,
}

/// Run one scheduling pass. Phases reserved in the pass run to their next park or outcome
/// before it returns.
pub async fn tick(core: &Arc<Core>) -> Result<TickReport, EngineError> {
    let before = core.commit_count();
    maintain_leases(core).await?;
    let mut owned: Vec<Arc<OwnedRun>> = core.owned.lock().await.values().cloned().collect();
    owned.sort_by(|left, right| {
        right
            .run
            .policy
            .priority
            .cmp(&left.run.policy.priority)
            .then(left.run.created_at.cmp(&right.run.created_at))
            .then(left.run.id.cmp(&right.run.id))
    });
    let mut report = TickReport::default();
    let mut candidates = Vec::new();
    for run in owned {
        if let Some((candidate, next_wake)) = reconcile_run(core, run).await? {
            report.next_wake = match (report.next_wake, next_wake) {
                (Some(left), Some(right)) => Some(left.min(right)),
                (left, right) => left.or(right),
            };
            candidates.push(candidate);
        }
    }
    let invocations = reserve(core, candidates, &mut report).await?;
    report.invoked = invocations.len();
    futures::future::join_all(
        invocations
            .into_iter()
            .map(|invocation| invoke(Arc::clone(core), invocation)),
    )
    .await;
    report.commits = core.commit_count() - before;
    Ok(report)
}

async fn maintain_leases(core: &Arc<Core>) -> Result<(), EngineError> {
    renew_leases(core).await?;
    if core.config.adopt_runs {
        adopt_runs(core, core.clock.now()).await?;
    }
    Ok(())
}

/// Renew every owned lease last renewed a third of its lifetime ago or earlier. Runs whose
/// renewal is refused are no longer driven.
pub async fn renew_leases(core: &Core) -> Result<(), EngineError> {
    let now = core.clock.now();
    let owned: Vec<Arc<OwnedRun>> = core.owned.lock().await.values().cloned().collect();
    let interval = core.config.lease_ttl_ms / 3;
    for run in owned {
        if now.since(Timestamp(run.renewed_at.load(Ordering::SeqCst))) < interval {
            continue;
        }
        match core
            .storage
            .renew_lease(&run.run.id, &run.lease, now)
            .await?
        {
            LeaseOutcome::Held(_) => run.renewed_at.store(now.0, Ordering::SeqCst),
            LeaseOutcome::Refused(_) => core.forget(&run.run.id).await,
        }
    }
    Ok(())
}

async fn adopt_runs(core: &Arc<Core>, now: Timestamp) -> Result<(), EngineError> {
    let mut after = None;
    loop {
        let page = core
            .storage
            .runs(&RunQuery {
                status: Some(RunStatus::Active),
                after: after.clone(),
                limit: ADOPT_PAGE,
                ..RunQuery::default()
            })
            .await?;
        let full = page.len() == ADOPT_PAGE;
        after = page.last().map(|run| run.id.clone());
        for run in page {
            if core.owned.lock().await.contains_key(&run.id) {
                continue;
            }
            let available = run
                .lease
                .as_ref()
                .is_none_or(|lease| lease.is_available(now) || lease.owner == core.config.owner);
            if available {
                acquire(core, &run.id).await?;
            }
        }
        if !full {
            return Ok(());
        }
    }
}

/// The outcome a task cut off while running ends with, if it may not simply rerun: an
/// `unsafe` task cut off inside an effect fails as interrupted, and a task past the restart
/// limit faults.
fn recovery_outcome(task: &TaskRecord, restarts: u32, limit: Option<u32>) -> Option<TaskOutcome> {
    if task.effect == EffectClass::Unsafe && task.effect_open.is_some() && !task.aborting {
        return Some(TaskOutcome::Failed {
            error: TaskError::new(
                FailureClass::Ambiguous,
                "interrupted",
                format!(
                    "cut off during effect {}; not replayed",
                    task.effect_open.clone().unwrap_or_default()
                ),
            ),
        });
    }
    limit
        .filter(|limit| restarts > *limit)
        .map(|_| TaskOutcome::Faulted {
            error: TaskError::terminal(
                "restart_limit",
                format!("interrupted {restarts} times in a row"),
            ),
        })
}

/// Acquire a run's lease and recover tasks a crash cut off. Returns whether it is now owned.
pub async fn acquire(core: &Arc<Core>, run_id: &RunId) -> Result<bool, EngineError> {
    let now = core.clock.now();
    let lease = match core
        .storage
        .acquire_lease(run_id, &core.config.owner, now, core.config.lease_ttl_ms)
        .await?
    {
        LeaseOutcome::Held(lease) => lease,
        LeaseOutcome::Refused(_) => return Ok(false),
    };
    core.announce();
    let Some(snapshot) = core.storage.snapshot(run_id).await? else {
        return Ok(false);
    };
    let next_task = snapshot
        .tasks
        .iter()
        .map(|task| task.id.0)
        .max()
        .unwrap_or(0)
        + 1;
    let owned = Arc::new(OwnedRun::new(
        lease.clone(),
        snapshot.run.clone(),
        next_task,
        now,
    ));
    let mut records = Vec::new();
    let mut deliveries = Vec::new();
    let documents = core.storage.documents(run_id).await?;
    let recovering = snapshot
        .tasks
        .iter()
        .any(|task| matches!(task.state, TaskState::Running { .. }));
    let child_runs = if recovering {
        core.live_child_runs(&snapshot.run).await?
    } else {
        Vec::new()
    };
    let live_children = |id| {
        child_runs.iter().any(|child| child.owner == id)
            || snapshot
                .tasks
                .iter()
                .any(|task| task.owner == Some(id) && task.is_live())
    };
    for task in &snapshot.tasks {
        let TaskState::Running { checkpoint, wake } = &task.state else {
            continue;
        };
        let mut record = task.clone();
        record.revision += 1;
        let restarts = task.restarts + 1;
        let outcome = recovery_outcome(task, restarts, core.config.restart_limit);
        match outcome {
            Some(outcome) if live_children(task.id) => hold(&mut record, outcome),
            Some(outcome) => {
                let finalized = finalize(&mut record, outcome, now, &snapshot.run, &documents);
                records.extend(finalized.records);
                deliveries.extend(finalized.deliveries);
            }
            None => {
                record.restarts = restarts;
                record.state = TaskState::Pending {
                    checkpoint: checkpoint.clone(),
                    wake: wake.clone(),
                };
            }
        }
        records.insert(0, CommitRecord::Task(Box::new(record)));
    }
    if !records.is_empty() {
        let outcome = core
            .commit(CommitBatch {
                run_id: run_id.clone(),
                authority: Authority::Lease(lease),
                preconditions: Vec::new(),
                records,
                deliveries,
                at: now,
            })
            .await?;
        if !matches!(outcome, CommitOutcome::Stored { .. }) {
            return Ok(false);
        }
    }
    core.owned.lock().await.insert(run_id.clone(), owned);
    Ok(true)
}

/// Collect abort requests appended to the run's line since the last scan.
async fn read_inbox(
    core: &Core,
    owned: &OwnedRun,
) -> Result<Vec<(Option<bcode_workflow_models::TaskId>, Option<String>)>, EngineError> {
    let mut aborts = Vec::new();
    loop {
        let after = owned.inbox_seq.load(Ordering::SeqCst);
        let commits = core
            .storage
            .commits(&owned.run.id, after, INBOX_PAGE)
            .await?;
        let Some(last) = commits.last().map(|commit| commit.seq) else {
            return Ok(aborts);
        };
        for commit in &commits {
            if commit.author != CommitAuthor::External {
                continue;
            }
            for record in &commit.records {
                if let CommitRecord::AbortRequested { task, reason } = record {
                    aborts.push((*task, reason.clone()));
                }
            }
        }
        owned.inbox_seq.store(last, Ordering::SeqCst);
        if commits.len() < INBOX_PAGE {
            return Ok(aborts);
        }
    }
}

async fn reconcile_run(
    core: &Arc<Core>,
    owned: Arc<OwnedRun>,
) -> Result<Option<(Candidate, Option<Timestamp>)>, EngineError> {
    let run_id = owned.run.id.clone();
    let inbox_before = owned.inbox_seq.load(Ordering::SeqCst);
    let aborts = read_inbox(core, &owned).await?;
    let Some(snapshot) = core.storage.snapshot(&run_id).await? else {
        core.forget(&run_id).await;
        return Ok(None);
    };
    let still_ours = snapshot
        .run
        .lease
        .as_ref()
        .is_some_and(|lease| !lease.released && lease.token() == owned.lease);
    if !still_ours {
        core.forget(&run_id).await;
        return Ok(None);
    }
    if snapshot.run.status.is_terminal() {
        let now = core.clock.now();
        core.storage
            .release_lease(&run_id, &owned.lease, now)
            .await?;
        core.announce();
        core.forget(&run_id).await;
        return Ok(None);
    }
    let mut signals = BTreeMap::new();
    for task in &snapshot.tasks {
        if task.status() == TaskStatus::Sleeping {
            signals.insert(task.id, core.storage.signals(&run_id, task.id).await?);
        }
    }
    let documents = core.storage.documents(&run_id).await?;
    let input = Input {
        run: &snapshot.run,
        now: core.clock.now(),
        tasks: snapshot.tasks,
        signals,
        documents,
        aborts,
        child_runs: Vec::new(),
    };
    let draining = input.tasks.iter().any(owns_or_drains);
    let mut reconciled = reconcile(input.clone());
    if draining || reconciled.tasks.values().any(owns_or_drains) {
        let child_runs = core.live_child_runs(&snapshot.run).await?;
        if !child_runs.is_empty() {
            reconciled = reconcile(Input {
                child_runs,
                ..input
            });
        }
    }
    if !reconciled.records.is_empty() {
        let outcome = core
            .commit(CommitBatch {
                run_id: run_id.clone(),
                authority: Authority::Lease(owned.lease.clone()),
                preconditions: Vec::new(),
                records: std::mem::take(&mut reconciled.records),
                deliveries: std::mem::take(&mut reconciled.deliveries),
                at: core.clock.now(),
            })
            .await?;
        match outcome {
            CommitOutcome::Stored { .. } => {}
            CommitOutcome::Refused(Refusal::StaleLease { .. } | Refusal::RunEnded) => {
                core.forget(&run_id).await;
                return Ok(None);
            }
            CommitOutcome::Refused(_) => {
                owned.inbox_seq.store(inbox_before, Ordering::SeqCst);
                return Ok(None);
            }
        }
    }
    request_child_aborts(core, &owned, &reconciled).await?;
    let mut live_children = BTreeMap::new();
    for task in reconciled.tasks.values() {
        if let Some(owner) = task.owner {
            *live_children.entry(owner).or_insert(false) |= task.is_live();
        }
    }
    for owner in &reconciled.run_owners {
        live_children.insert(*owner, true);
    }
    let pending = reconciled
        .tasks
        .into_values()
        .filter(|task| task.status() == TaskStatus::Pending)
        .collect();
    Ok(Some((
        Candidate {
            owned,
            pending,
            live_children,
        },
        reconciled.next_wake,
    )))
}

/// Whether `task`'s live child runs matter to a pass: it is being aborted, or it holds its
/// outcome while owned work drains. Only then are the run's child runs read.
const fn owns_or_drains(task: &TaskRecord) -> bool {
    task.is_live() && (task.abort_requested || matches!(task.state, TaskState::Completing { .. }))
}

/// Append the abort requests of a committed pass to its child runs' lines. A child run needs no
/// lease for this, so its abort reaches it whichever engine drives it. Each request is sent once
/// per lease held; a restarted owner derives and sends it again, which the child ignores.
async fn request_child_aborts(
    core: &Core,
    owned: &OwnedRun,
    reconciled: &Reconciled,
) -> Result<(), EngineError> {
    for (child, reason) in &reconciled.run_aborts {
        if !owned.note_child_abort(child) {
            continue;
        }
        match admission::request_abort(core, child, None, Some(reason.clone())).await {
            Ok(()) | Err(EngineError::RunNotFound(_) | EngineError::Refused(Refusal::RunEnded)) => {
            }
            Err(error) => {
                owned.forget_child_abort(child);
                return Err(error);
            }
        }
    }
    Ok(())
}

enum Resolution {
    Run(Arc<dyn TaskKind>, Box<TaskRecord>),
    Blocked(Blocked),
}

fn resolve(core: &Core, task: &TaskRecord) -> Resolution {
    let kind = match core.registry.resolve(&task.kind, task.version) {
        Ok(kind) => kind,
        Err(blocked) => return Resolution::Blocked(blocked),
    };
    if task.version == kind.version() {
        return Resolution::Run(kind, Box::new(task.clone()));
    }
    let checkpoint = task.state.checkpoint().cloned().unwrap_or_default();
    match kind.migrate(task.version, task.input.clone(), checkpoint) {
        Some((input, checkpoint)) => {
            let mut migrated = task.clone();
            migrated.input = input;
            migrated.version = kind.version();
            migrated.state = TaskState::Pending {
                checkpoint,
                wake: task.state.wake().cloned(),
            };
            Resolution::Run(kind, Box::new(migrated))
        }
        None => Resolution::Blocked(Blocked::MigrationFailed),
    }
}

/// Settle an abort-marked task no registered kind can take: no task code runs, so effects it
/// started may remain uncleaned.
fn orphan(
    task: &TaskRecord,
    blocked: Blocked,
    now: Timestamp,
    run: &bcode_workflow_models::RunRecord,
    documents: &[bcode_workflow_models::DocumentRecord],
) -> super::assemble::Finalized {
    let mut record = task.clone();
    record.revision += 1;
    let mut finalized = finalize(
        &mut record,
        TaskOutcome::Orphaned {
            reason: blocked.reason().into(),
        },
        now,
        run,
        documents,
    );
    finalized
        .records
        .insert(0, CommitRecord::Task(Box::new(record)));
    finalized
}

async fn reserve(
    core: &Arc<Core>,
    candidates: Vec<Candidate>,
    report: &mut TickReport,
) -> Result<Vec<Invocation>, EngineError> {
    let now = core.clock.now();
    let mut pool_running: BTreeMap<String, u32> = BTreeMap::new();
    let mut invocations = Vec::new();
    for candidate in candidates {
        let run = &candidate.owned.run;
        let mut records = Vec::new();
        let mut deliveries = Vec::new();
        let mut reserved = Vec::new();
        let mut run_running = 0_u32;
        let mut documents = None;
        for task in candidate.pending {
            let has_live_children = candidate
                .live_children
                .get(&task.id)
                .copied()
                .unwrap_or(false);
            if task.abort_requested && has_live_children {
                continue;
            }
            let (kind, mut record) = match resolve(core, &task) {
                Resolution::Run(kind, record) => (kind, *record),
                Resolution::Blocked(blocked) => {
                    if task.abort_requested {
                        if documents.is_none() {
                            documents = Some(core.storage.documents(&run.id).await?);
                        }
                        let documents = documents.as_deref().unwrap_or_default();
                        let finalized = orphan(&task, blocked, now, run, documents);
                        records.extend(finalized.records);
                        deliveries.extend(finalized.deliveries);
                    } else {
                        report.blocked += 1;
                    }
                    continue;
                }
            };
            if run
                .policy
                .limits
                .max_concurrency
                .is_some_and(|limit| run_running >= limit)
            {
                continue;
            }
            if let Some(pool) = &run.policy.pool
                && let Some(limit) = core.config.pools.get(pool)
                && pool_running.get(pool).copied().unwrap_or(0) >= *limit
            {
                continue;
            }
            run_running += 1;
            if let Some(pool) = &run.policy.pool {
                *pool_running.entry(pool.clone()).or_default() += 1;
            }
            let TaskState::Pending { checkpoint, wake } = record.state.clone() else {
                continue;
            };
            record.state = TaskState::Running { checkpoint, wake };
            record.aborting = record.abort_requested;
            record.started_at.get_or_insert(now);
            record.revision = task.revision + 1;
            records.push(CommitRecord::Task(Box::new(record.clone())));
            reserved.push((kind, record));
        }
        if records.is_empty() {
            continue;
        }
        let outcome = core
            .commit(CommitBatch {
                run_id: run.id.clone(),
                authority: Authority::Lease(candidate.owned.lease.clone()),
                preconditions: Vec::new(),
                records,
                deliveries,
                at: now,
            })
            .await?;
        match outcome {
            CommitOutcome::Stored { .. } => {
                invocations.extend(reserved.into_iter().map(|(kind, record)| Invocation {
                    owned: Arc::clone(&candidate.owned),
                    kind,
                    record,
                }));
            }
            CommitOutcome::Refused(Refusal::StaleLease { .. } | Refusal::RunEnded) => {
                core.forget(&run.id).await;
            }
            CommitOutcome::Refused(_) => {}
        }
    }
    Ok(invocations)
}

/// Release every owned lease, writing running tasks back as pending without counting a
/// restart. Called between passes, when no phase is running.
pub async fn release_all(core: &Arc<Core>) -> Result<(), EngineError> {
    let owned: Vec<Arc<OwnedRun>> = core.owned.lock().await.values().cloned().collect();
    let now = core.clock.now();
    for run in owned {
        let tasks = core.storage.tasks(&run.run.id).await?;
        let records: Vec<CommitRecord> = tasks
            .into_iter()
            .filter_map(|mut task| match &task.state {
                TaskState::Running { checkpoint, wake } => {
                    task.state = TaskState::Pending {
                        checkpoint: checkpoint.clone(),
                        wake: wake.clone(),
                    };
                    task.revision += 1;
                    Some(CommitRecord::Task(Box::new(task)))
                }
                _ => None,
            })
            .collect();
        if !records.is_empty() {
            core.commit(CommitBatch {
                run_id: run.run.id.clone(),
                authority: Authority::Lease(run.lease.clone()),
                preconditions: Vec::new(),
                records,
                deliveries: Vec::new(),
                at: now,
            })
            .await?;
        }
        core.storage
            .release_lease(&run.run.id, &run.lease, now)
            .await?;
        core.announce();
        core.forget(&run.run.id).await;
    }
    Ok(())
}
