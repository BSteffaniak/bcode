//! State shared by an engine, its scheduler and its runtimes.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bcode_workflow_models::{Lease, RunId, RunRecord, TaskId, Timestamp};
use tokio::sync::{Mutex, watch};

use super::EngineConfig;
use crate::clock::Clock;
use crate::error::StorageError;
use crate::expr::ExpressionEvaluator;
use crate::registry::TaskRegistry;
use crate::storage::{CommitBatch, CommitOutcome, Storage};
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
}

impl OwnedRun {
    pub const fn new(lease: Lease, run: RunRecord, next_task: u64, now: Timestamp) -> Self {
        Self {
            lease,
            run,
            next_task: AtomicU64::new(next_task),
            inbox_seq: AtomicU64::new(0),
            renewed_at: AtomicU64::new(now.0),
        }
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
