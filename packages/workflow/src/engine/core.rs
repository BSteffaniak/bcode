//! State shared by an engine, its scheduler and its runtimes.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bcode_workflow_models::{Lease, RunId, RunRecord, RunStatus, TaskId, Timestamp};
use tokio::sync::{Mutex, watch};

use super::EngineConfig;
use super::reconcile::ChildRun;
use crate::clock::Clock;
use crate::error::StorageError;
use crate::expr::ExpressionEvaluator;
use crate::registry::TaskRegistry;
use crate::storage::{CommitBatch, CommitOutcome, RunQuery, Storage};

/// Runs read per page when listing a run's child runs.
const CHILD_RUN_PAGE: usize = 256;
use crate::trigger::TriggerState;

/// A run this engine holds the lease of.
#[derive(Debug)]
pub struct OwnedRun {
    /// The lease token presented with every commit.
    pub lease: Lease,
    /// The run header at acquisition. Its immutable fields (definition, parent, policy) are
    /// what the runtime reads.
    pub run: RunRecord,
    next_task: AtomicU64,
    /// Commits up to this sequence number have been scanned for external abort requests.
    pub inbox_seq: AtomicU64,
    /// When the lease was last renewed.
    pub renewed_at: AtomicU64,
    /// Child runs whose abort this holder already requested.
    child_aborts: std::sync::Mutex<BTreeSet<RunId>>,
}

impl OwnedRun {
    pub const fn new(lease: Lease, run: RunRecord, next_task: u64, now: Timestamp) -> Self {
        Self {
            lease,
            run,
            next_task: AtomicU64::new(next_task),
            inbox_seq: AtomicU64::new(0),
            renewed_at: AtomicU64::new(now.0),
            child_aborts: std::sync::Mutex::new(BTreeSet::new()),
        }
    }

    /// Record that the abort of `child` is being requested; `false` when it already was.
    pub fn note_child_abort(&self, child: &RunId) -> bool {
        self.child_aborts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(child.clone())
    }

    /// Forget a request that failed, so the next pass sends it again.
    pub fn forget_child_abort(&self, child: &RunId) {
        self.child_aborts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(child);
    }

    /// Allocate a task identity. Identities are never reused; gaps are allowed.
    pub fn allocate(&self) -> TaskId {
        TaskId(self.next_task.fetch_add(1, Ordering::SeqCst))
    }
}

pub struct Core {
    pub storage: Arc<dyn Storage>,
    pub clock: Arc<dyn Clock>,
    pub registry: TaskRegistry,
    pub expressions: Arc<dyn ExpressionEvaluator>,
    pub config: EngineConfig,
    pub owned: Mutex<BTreeMap<RunId, Arc<OwnedRun>>>,
    pub commits: watch::Sender<u64>,
    pub triggers: TriggerState,
}

impl Core {
    /// Store a commit, announcing it to local watchers once stored.
    pub async fn commit(&self, batch: CommitBatch) -> Result<CommitOutcome, StorageError> {
        let outcome = self.storage.commit(batch).await?;
        if matches!(outcome, CommitOutcome::Stored { .. }) {
            self.announce();
        }
        Ok(outcome)
    }

    /// Wake local watchers and the driver.
    pub fn announce(&self) {
        self.commits.send_modify(|count| *count += 1);
    }

    /// The number of commits this engine has announced.
    pub fn commit_count(&self) -> u64 {
        *self.commits.borrow()
    }

    /// Stop driving a run whose lease this engine lost.
    pub async fn forget(&self, run: &RunId) {
        self.owned.lock().await.remove(run);
    }

    /// The live child runs admitted under tasks of `run`. They share its call tree.
    pub async fn live_child_runs(&self, run: &RunRecord) -> Result<Vec<ChildRun>, StorageError> {
        let mut children = Vec::new();
        let mut after = None;
        loop {
            let page = self
                .storage
                .runs(&RunQuery {
                    status: Some(RunStatus::Active),
                    root_run: Some(run.root_run.clone()),
                    after: after.clone(),
                    limit: CHILD_RUN_PAGE,
                    ..RunQuery::default()
                })
                .await?;
            let full = page.len() == CHILD_RUN_PAGE;
            after = page.last().map(|child| child.id.clone());
            children.extend(page.into_iter().filter_map(|child| {
                let parent = child.parent.as_ref()?;
                (parent.run_id == run.id).then(|| ChildRun {
                    owner: parent.task_id,
                    run: child.id.clone(),
                })
            }));
            if !full {
                return Ok(children);
            }
        }
    }

    /// The owned run, if this engine holds its lease.
    pub async fn owned_run(&self, run: &RunId) -> Option<Arc<OwnedRun>> {
        self.owned.lock().await.get(run).cloned()
    }
}

impl std::fmt::Debug for Core {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Core")
            .field("owner", &self.config.owner)
            .finish_non_exhaustive()
    }
}
