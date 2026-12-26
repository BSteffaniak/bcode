//! Coordination for detached, reconnectable session migration operations.

use bcode_session_models::{
    SessionId, SessionMigrationProgress, SessionMigrationStage, SessionOpenFailureKind,
    SessionOpenOperationId, SessionOpenOperationSnapshot, SessionOpenTerminalOutcome,
};
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, watch};

const DEFAULT_TERMINAL_RETENTION: Duration = Duration::from_mins(10);
const DEFAULT_MAX_TERMINAL_OPERATIONS: usize = 128;
const DEFAULT_PROGRESS_UNIT_INTERVAL: u64 = 1024 * 1024;

/// Throttled publisher for one reconnectable migration operation.
#[derive(Debug, Clone)]
pub struct SessionMigrationProgressReporter {
    operation: Arc<SessionMigrationOperation>,
    last_reported: Arc<StdMutex<Option<(SessionMigrationStage, u64)>>>,
}

impl SessionMigrationProgressReporter {
    /// Create a reporter for one detached operation.
    #[must_use]
    pub fn new(operation: Arc<SessionMigrationOperation>) -> Self {
        Self {
            operation,
            last_reported: Arc::new(StdMutex::new(None)),
        }
    }

    /// Return the stable operation identity used by backup and receipt evidence.
    #[must_use]
    pub fn operation_id(&self) -> SessionOpenOperationId {
        self.operation.snapshot().operation_id
    }

    /// Publish one update, throttling intermediate determinate progress within a stage to steps of
    /// at least 1,048,576 units, whatever the unit.
    pub fn publish(&self, update: SessionMigrationProgress) {
        if let (Some(completed), Some(total)) = (update.completed_units, update.total_units) {
            let boundary = completed == 0 || completed == total;
            let should_publish = self.last_reported.lock().map_or(boundary, |mut last| {
                let publish = boundary
                    || last.is_none_or(|(last_stage, last_completed)| {
                        last_stage != update.stage
                            || completed.saturating_sub(last_completed)
                                >= DEFAULT_PROGRESS_UNIT_INTERVAL
                    });
                if publish {
                    *last = Some((update.stage, completed));
                }
                publish
            });
            if !should_publish {
                return;
            }
        }
        self.operation.publish_progress(update);
    }

    /// Publish an indeterminate migration stage.
    pub fn stage(&self, stage: SessionMigrationStage, message: impl Into<String>) {
        self.publish(SessionMigrationProgress {
            stage,
            completed_units: None,
            total_units: None,
            unit: None,
            message: message.into(),
        });
    }

    /// Publish the retained verified backup path.
    pub fn backup_verified(&self, path: std::path::PathBuf) {
        self.operation.publish_backup_path(path);
    }
}

/// One detached session migration operation with reconnectable snapshots.
#[derive(Debug)]
pub struct SessionMigrationOperation {
    snapshots: watch::Sender<SessionOpenOperationSnapshot>,
    publication: std::sync::Mutex<()>,
    completed_at: Mutex<Option<Instant>>,
    history: std::sync::Mutex<Vec<SessionOpenOperationSnapshot>>,
    retry_after_completion: std::sync::atomic::AtomicBool,
}

impl SessionMigrationOperation {
    fn new(snapshot: SessionOpenOperationSnapshot) -> Self {
        Self {
            snapshots: watch::channel(snapshot).0,
            publication: std::sync::Mutex::new(()),
            completed_at: Mutex::new(None),
            history: std::sync::Mutex::new(Vec::new()),
            retry_after_completion: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Permit fresh admission after this runner settles a safe pre-mutation cancellation.
    /// Active work remains joinable until its terminal acknowledgement is published.
    pub fn retry_after_completion(&self) {
        self.retry_after_completion
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Return the latest published snapshot.
    #[must_use]
    pub fn snapshot(&self) -> SessionOpenOperationSnapshot {
        self.snapshots.borrow().clone()
    }

    /// Subscribe to future snapshots while retaining the latest value.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<SessionOpenOperationSnapshot> {
        self.snapshots.subscribe()
    }

    /// Publish one complete operation snapshot.
    pub fn publish(&self, snapshot: SessionOpenOperationSnapshot) {
        if let Ok(mut history) = self.history.lock() {
            history.push(snapshot.clone());
        }
        self.snapshots.send_replace(snapshot);
    }

    /// Return all snapshots captured by operation instrumentation.
    #[must_use]
    pub fn history(&self) -> Vec<SessionOpenOperationSnapshot> {
        self.history.lock().map_or_else(
            |_| Vec::new(),
            |history| {
                let mut snapshots = history.clone();
                let current = self.snapshot();
                if snapshots
                    .last()
                    .is_none_or(|snapshot| snapshot.revision != current.revision)
                {
                    snapshots.push(current);
                }
                snapshots
            },
        )
    }

    /// Publish monotonic progress unless the operation is already terminal.
    ///
    /// An update from an earlier stage, or with lower or missing `completed_units` within the
    /// current stage, is dropped.
    pub fn publish_progress(&self, progress: SessionMigrationProgress) {
        let Ok(_publication) = self.publication.lock() else {
            return;
        };
        let current = self.snapshot();
        if current.outcome.is_some() || progress.stage < current.progress.stage {
            return;
        }
        if progress.stage == current.progress.stage
            && progress.completed_units < current.progress.completed_units
        {
            return;
        }
        let mut next = current;
        next.revision = next.revision.saturating_add(1);
        next.progress = progress;
        self.publish(next);
    }

    /// Retain the verified backup path on subsequent and terminal snapshots.
    pub fn publish_backup_path(&self, backup_path: std::path::PathBuf) {
        let Ok(_publication) = self.publication.lock() else {
            return;
        };
        let mut next = self.snapshot();
        if next.outcome.is_some() {
            return;
        }
        next.revision = next.revision.saturating_add(1);
        next.backup_path = Some(backup_path);
        self.publish(next);
    }

    async fn complete(&self, outcome: SessionOpenTerminalOutcome) {
        {
            // The outcome must be published even when a run panicked while publishing progress.
            let _publication = self
                .publication
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut snapshot = self.snapshot();
            snapshot.revision = snapshot.revision.saturating_add(1);
            snapshot.outcome = Some(outcome);
            self.publish(snapshot);
        }
        *self.completed_at.lock().await = Some(Instant::now());
    }

    async fn completed_at(&self) -> Option<Instant> {
        *self.completed_at.lock().await
    }

    fn is_terminal(&self) -> bool {
        self.snapshots.borrow().outcome.is_some()
    }
}

/// Per-session registry for detached migration operations.
#[derive(Debug, Clone)]
pub struct SessionMigrationOperations {
    entries: Arc<Mutex<BTreeMap<SessionId, Arc<SessionMigrationOperation>>>>,
    terminal_retention: Duration,
    max_terminal_operations: usize,
}

impl Default for SessionMigrationOperations {
    fn default() -> Self {
        Self::new(DEFAULT_TERMINAL_RETENTION, DEFAULT_MAX_TERMINAL_OPERATIONS)
    }
}

impl SessionMigrationOperations {
    /// Create a registry with explicit terminal retention bounds.
    #[must_use]
    pub fn new(terminal_retention: Duration, max_terminal_operations: usize) -> Self {
        Self {
            entries: Arc::new(Mutex::new(BTreeMap::new())),
            terminal_retention,
            max_terminal_operations,
        }
    }

    /// Start detached work or join the reusable operation for the same session.
    ///
    /// A finished operation, even a failed one, is reused until it is pruned, unless it failed
    /// with `OwnedByOtherDaemon` or called
    /// [`SessionMigrationOperation::retry_after_completion`]. If `run` panics, the operation ends
    /// as failed with `MigrationFailed`.
    ///
    /// # Panics
    ///
    /// Panics if new work must be started outside a Tokio runtime.
    pub async fn start_or_join<F, Fut>(
        &self,
        initial: SessionOpenOperationSnapshot,
        run: F,
    ) -> Arc<SessionMigrationOperation>
    where
        F: FnOnce(Arc<SessionMigrationOperation>) -> Fut + Send + 'static,
        Fut: Future<Output = SessionOpenTerminalOutcome> + Send + 'static,
    {
        self.start_or_join_with_admission(initial, run).await.0
    }

    /// Start or join shared work and report whether this caller supplied the admitted runner.
    ///
    /// A joined caller must not cancel work owned by the admitted caller. The joined operation may
    /// already have finished, even as failed; see [`Self::start_or_join`].
    ///
    /// # Panics
    ///
    /// Panics if new work must be started outside a Tokio runtime.
    pub async fn start_or_join_with_admission<F, Fut>(
        &self,
        initial: SessionOpenOperationSnapshot,
        run: F,
    ) -> (Arc<SessionMigrationOperation>, bool)
    where
        F: FnOnce(Arc<SessionMigrationOperation>) -> Fut + Send + 'static,
        Fut: Future<Output = SessionOpenTerminalOutcome> + Send + 'static,
    {
        self.prune().await;
        let session_id = initial.session_id;
        let operation = {
            let mut entries = self.entries.lock().await;
            if let Some(existing) = entries.get(&session_id)
                && should_reuse_operation(&existing.snapshot())
                && !(existing.is_terminal()
                    && existing
                        .retry_after_completion
                        .load(std::sync::atomic::Ordering::Acquire))
            {
                return (Arc::clone(existing), false);
            }
            let operation = Arc::new(SessionMigrationOperation::new(initial));
            entries.insert(session_id, Arc::clone(&operation));
            operation
        };
        let task_operation = Arc::clone(&operation);
        tokio::spawn(async move {
            // A task of its own contains a panic, both in creating the future and in polling it.
            let run_operation = Arc::clone(&task_operation);
            let outcome = tokio::spawn(async move { run(run_operation).await })
                .await
                .unwrap_or_else(|error| SessionOpenTerminalOutcome::Failed {
                    kind: SessionOpenFailureKind::MigrationFailed,
                    message: format!("session preparation stopped unexpectedly: {error}"),
                    backup_path: task_operation.snapshot().backup_path,
                });
            let terminal_stage = if matches!(outcome, SessionOpenTerminalOutcome::Ready) {
                SessionMigrationStage::Complete
            } else {
                SessionMigrationStage::Failed
            };
            task_operation.publish_progress(SessionMigrationProgress {
                stage: terminal_stage,
                completed_units: None,
                total_units: None,
                unit: None,
                message: if matches!(outcome, SessionOpenTerminalOutcome::Ready) {
                    "Session storage is ready".to_owned()
                } else {
                    "Session preparation failed".to_owned()
                },
            });
            task_operation.complete(outcome).await;
        });
        (operation, true)
    }

    /// Return an operation only when session and operation identities both match.
    pub async fn get(
        &self,
        session_id: SessionId,
        operation_id: SessionOpenOperationId,
    ) -> Option<Arc<SessionMigrationOperation>> {
        self.prune().await;
        self.entries
            .lock()
            .await
            .get(&session_id)
            .filter(|operation| operation.snapshot().operation_id == operation_id)
            .cloned()
    }

    /// Return whether one session currently has a running migration operation.
    pub async fn is_active(&self, session_id: SessionId) -> bool {
        self.entries
            .lock()
            .await
            .get(&session_id)
            .is_some_and(|operation| !operation.is_terminal())
    }

    /// Count currently running operations.
    pub async fn active_count(&self) -> usize {
        self.entries
            .lock()
            .await
            .values()
            .filter(|operation| !operation.is_terminal())
            .count()
    }

    async fn prune(&self) {
        let now = Instant::now();
        let snapshot = self
            .entries
            .lock()
            .await
            .iter()
            .map(|(session_id, operation)| (*session_id, Arc::clone(operation)))
            .collect::<Vec<_>>();
        let mut completed = Vec::new();
        for (session_id, operation) in snapshot {
            if operation.is_terminal()
                && let Some(completed_at) = operation.completed_at().await
            {
                completed.push((session_id, completed_at));
            }
        }
        completed.sort_by_key(|(_, completed_at)| *completed_at);
        let overflow = completed.len().saturating_sub(self.max_terminal_operations);
        let mut remove = completed
            .iter()
            .filter(|(_, completed_at)| {
                now.duration_since(*completed_at) >= self.terminal_retention
            })
            .map(|(session_id, _)| *session_id)
            .collect::<Vec<_>>();
        remove.extend(
            completed
                .iter()
                .take(overflow)
                .map(|(session_id, _)| *session_id),
        );
        remove.sort_unstable();
        remove.dedup();
        let mut entries = self.entries.lock().await;
        for session_id in remove {
            if entries
                .get(&session_id)
                .is_some_and(|operation| operation.is_terminal())
            {
                entries.remove(&session_id);
            }
        }
    }
}

const fn should_reuse_operation(snapshot: &SessionOpenOperationSnapshot) -> bool {
    !matches!(
        snapshot.outcome.as_ref(),
        Some(SessionOpenTerminalOutcome::Failed {
            kind: SessionOpenFailureKind::OwnedByOtherDaemon,
            ..
        })
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_session_models::{
        SessionMigrationProgress, SessionMigrationStage, SessionOpenFailureKind,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn snapshot(session_id: SessionId) -> SessionOpenOperationSnapshot {
        SessionOpenOperationSnapshot {
            operation_id: SessionOpenOperationId::new(),
            revision: 0,
            session_id,
            source_writer_epoch: Some(3),
            target_writer_epoch: 4,
            progress: SessionMigrationProgress {
                stage: SessionMigrationStage::WaitingForOwnership,
                completed_units: None,
                total_units: None,
                unit: None,
                message: "Waiting for exclusive ownership".to_owned(),
            },
            outcome: None,
            backup_path: None,
        }
    }

    #[tokio::test]
    async fn admission_acknowledges_only_the_runner_and_joins_foreground_work() {
        let operations = SessionMigrationOperations::default();
        let id = SessionId::new();
        let blocker = Arc::new(tokio::sync::Notify::new());
        let runner_blocker = blocker.clone();
        let (first, admitted) = operations
            .start_or_join_with_admission(snapshot(id), move |_| async move {
                runner_blocker.notified().await;
                SessionOpenTerminalOutcome::Ready
            })
            .await;
        assert!(admitted);
        let (joined, admitted) = operations
            .start_or_join_with_admission(snapshot(id), |_| async move {
                panic!("joined runner must never execute")
            })
            .await;
        assert!(!admitted);
        assert!(Arc::ptr_eq(&first, &joined));
        assert!(operations.is_active(id).await);
        let mut receiver = first.subscribe();
        blocker.notify_one();
        receiver
            .wait_for(|snapshot| snapshot.outcome.is_some())
            .await
            .expect("terminal acknowledgement");
        assert!(!operations.is_active(id).await);
    }

    #[tokio::test]
    async fn safe_cancellation_is_joined_until_acknowledged_then_allows_retry() {
        let operations = SessionMigrationOperations::default();
        let id = SessionId::new();
        let blocker = Arc::new(tokio::sync::Notify::new());
        let task_blocker = blocker.clone();
        let first = operations
            .start_or_join(snapshot(id), move |operation| async move {
                operation.retry_after_completion();
                task_blocker.notified().await;
                SessionOpenTerminalOutcome::Failed {
                    kind: SessionOpenFailureKind::MigrationFailed,
                    backup_path: None,
                    message: "cancelled before mutation".to_owned(),
                }
            })
            .await;
        let (joined, admitted) = operations
            .start_or_join_with_admission(snapshot(id), |_| async { panic!("still active") })
            .await;
        assert!(!admitted);
        assert!(Arc::ptr_eq(&first, &joined));
        let mut updates = first.subscribe();
        blocker.notify_one();
        updates
            .wait_for(|snapshot| snapshot.outcome.is_some())
            .await
            .expect("acknowledged");
        let (retried, admitted) = operations
            .start_or_join_with_admission(snapshot(id), |_| async {
                SessionOpenTerminalOutcome::Ready
            })
            .await;
        assert!(admitted);
        assert!(!Arc::ptr_eq(&first, &retried));
    }

    #[test]
    fn progress_reporter_throttles_intermediate_updates_and_preserves_boundaries() {
        let operation = Arc::new(SessionMigrationOperation::new(snapshot(SessionId::new())));
        let reporter = SessionMigrationProgressReporter::new(Arc::clone(&operation));
        for completed in [
            0,
            1,
            DEFAULT_PROGRESS_UNIT_INTERVAL - 1,
            DEFAULT_PROGRESS_UNIT_INTERVAL,
        ] {
            reporter.publish(SessionMigrationProgress {
                stage: SessionMigrationStage::CopyingBackup,
                completed_units: Some(completed),
                total_units: Some(DEFAULT_PROGRESS_UNIT_INTERVAL * 2),
                unit: Some(bcode_session_models::SessionMigrationProgressUnit::Bytes),
                message: completed.to_string(),
            });
        }
        reporter.publish(SessionMigrationProgress {
            stage: SessionMigrationStage::CopyingBackup,
            completed_units: Some(DEFAULT_PROGRESS_UNIT_INTERVAL * 2),
            total_units: Some(DEFAULT_PROGRESS_UNIT_INTERVAL * 2),
            unit: Some(bcode_session_models::SessionMigrationProgressUnit::Bytes),
            message: "complete".to_owned(),
        });
        let completed = operation
            .history()
            .into_iter()
            .filter_map(|snapshot| snapshot.progress.completed_units)
            .collect::<Vec<_>>();
        assert_eq!(
            completed,
            [
                0,
                DEFAULT_PROGRESS_UNIT_INTERVAL,
                DEFAULT_PROGRESS_UNIT_INTERVAL * 2
            ]
        );
        assert_eq!(reporter.operation_id(), operation.snapshot().operation_id);
    }

    #[tokio::test]
    async fn concurrent_starts_join_one_running_operation() {
        let operations = SessionMigrationOperations::default();
        let session_id = SessionId::new();
        let initial = snapshot(session_id);
        let operation_id = initial.operation_id;
        let runs = Arc::new(AtomicUsize::new(0));
        let blocker = Arc::new(tokio::sync::Notify::new());
        let first_runs = Arc::clone(&runs);
        let first_blocker = Arc::clone(&blocker);
        let first = operations
            .start_or_join(initial, move |_| async move {
                first_runs.fetch_add(1, Ordering::SeqCst);
                first_blocker.notified().await;
                SessionOpenTerminalOutcome::Ready
            })
            .await;
        let second_runs = Arc::clone(&runs);
        let second = operations
            .start_or_join(snapshot(session_id), move |_| async move {
                second_runs.fetch_add(1, Ordering::SeqCst);
                SessionOpenTerminalOutcome::Failed {
                    kind: SessionOpenFailureKind::MigrationFailed,
                    message: "must not run".to_owned(),
                    backup_path: None,
                }
            })
            .await;
        assert_eq!(first.snapshot().operation_id, operation_id);
        assert_eq!(second.snapshot().operation_id, operation_id);
        tokio::task::yield_now().await;
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        blocker.notify_one();
        let mut receiver = first.subscribe();
        receiver
            .wait_for(|snapshot| snapshot.outcome.is_some())
            .await
            .expect("terminal snapshot");
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn completed_owner_block_does_not_poison_retry() {
        let operations = SessionMigrationOperations::default();
        let session_id = SessionId::new();
        let blocked = operations
            .start_or_join(snapshot(session_id), |_| async {
                SessionOpenTerminalOutcome::Failed {
                    kind: SessionOpenFailureKind::OwnedByOtherDaemon,
                    message: "owned".to_owned(),
                    backup_path: None,
                }
            })
            .await;
        let mut receiver = blocked.subscribe();
        receiver
            .wait_for(|snapshot| snapshot.outcome.is_some())
            .await
            .expect("blocked terminal");
        let retry = operations
            .start_or_join(snapshot(session_id), |_| async {
                SessionOpenTerminalOutcome::Ready
            })
            .await;
        assert_ne!(
            retry.snapshot().operation_id,
            blocked.snapshot().operation_id
        );
    }

    async fn assert_ends_as_failed(
        operations: &SessionMigrationOperations,
        operation: &SessionMigrationOperation,
    ) {
        let mut receiver = operation.subscribe();
        let terminal = tokio::time::timeout(
            Duration::from_secs(10),
            receiver.wait_for(|snapshot| snapshot.outcome.is_some()),
        )
        .await
        .expect("a panicked run must not leave its operation waiting")
        .expect("terminal snapshot")
        .clone();
        assert!(matches!(
            terminal.outcome,
            Some(SessionOpenTerminalOutcome::Failed {
                kind: SessionOpenFailureKind::MigrationFailed,
                ..
            })
        ));
        assert_eq!(terminal.progress.stage, SessionMigrationStage::Failed);
        assert_eq!(operations.active_count().await, 0);
    }

    #[tokio::test]
    async fn a_panic_while_running_ends_the_operation_as_failed() {
        let operations = SessionMigrationOperations::default();
        let backup = std::path::PathBuf::from("/backup");
        let expected = backup.clone();
        let operation = operations
            .start_or_join(snapshot(SessionId::new()), |operation| async move {
                operation.publish_backup_path(backup);
                tokio::task::yield_now().await;
                panic!("run failed")
            })
            .await;
        assert_ends_as_failed(&operations, &operation).await;
        assert_eq!(operation.snapshot().backup_path, Some(expected));
    }

    #[tokio::test]
    async fn a_panic_before_the_first_poll_ends_the_operation_as_failed() {
        fn run(
            _operation: Arc<SessionMigrationOperation>,
        ) -> std::future::Ready<SessionOpenTerminalOutcome> {
            panic!("run was never created")
        }
        let operations = SessionMigrationOperations::default();
        let operation = operations
            .start_or_join(snapshot(SessionId::new()), run)
            .await;
        assert_ends_as_failed(&operations, &operation).await;
    }

    #[tokio::test]
    async fn pruning_is_bounded_and_never_removes_running_operations() {
        let operations = SessionMigrationOperations::new(Duration::ZERO, 1);
        let blocker = Arc::new(tokio::sync::Notify::new());
        let running_id = SessionId::new();
        let running_blocker = Arc::clone(&blocker);
        let running = operations
            .start_or_join(snapshot(running_id), move |_| async move {
                running_blocker.notified().await;
                SessionOpenTerminalOutcome::Ready
            })
            .await;
        for _ in 0..3 {
            let session_id = SessionId::new();
            let operation = operations
                .start_or_join(snapshot(session_id), |_| async {
                    SessionOpenTerminalOutcome::Ready
                })
                .await;
            let mut receiver = operation.subscribe();
            receiver
                .wait_for(|snapshot| snapshot.outcome.is_some())
                .await
                .expect("terminal snapshot");
        }
        assert!(
            operations
                .get(running_id, running.snapshot().operation_id)
                .await
                .is_some()
        );
        blocker.notify_one();
    }
}
