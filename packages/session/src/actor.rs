//! Session actor, handle, and snapshot plumbing.
pub mod harness;
pub mod managed_tool;

#[cfg(test)]
#[path = "milestone/actor_tests.rs"]
mod milestone_actor_tests;

#[cfg(test)]
mod child_transition_notification_tests {
    use super::*;

    #[tokio::test]
    async fn permission_batch_actor_dropped_reply_still_commits_complete_set() {
        let root = tempfile::tempdir().unwrap();
        let manager = crate::SessionManager::persistent(root.path()).unwrap();
        let session = manager
            .create_session(None, root.path().into())
            .await
            .unwrap();
        let handle = manager.session_handle(session.id).await.unwrap();
        let (reply, receiver) = oneshot::channel();
        handle
            .commands
            .send(SessionCommand::ResolvePermissionBatch {
                permission_ids: vec!["first".into(), "second".into()],
                approved: true,
                activity_timestamp_ms: 10,
                reply,
            })
            .await
            .unwrap();
        drop(receiver);
        // The actor mailbox barrier observes completion even though its reply was abandoned.
        let history = handle.history().await.unwrap();
        let decisions = history
            .iter()
            .filter(|event| {
                matches!(
                    event.kind,
                    SessionEventKind::PermissionResolved { approved: true, .. }
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(decisions.len(), 2);
        assert_eq!(decisions[1].sequence, decisions[0].sequence + 1);
    }

    /// A sender may hold a slot of the mailbox when the actor ends, and fill it only afterwards.
    #[tokio::test]
    async fn a_command_sent_while_the_actor_ends_is_answered() {
        let manager = crate::SessionManager::default();
        let session = manager
            .create_session(None, std::env::current_dir().unwrap())
            .await
            .unwrap();
        let handle = manager.session_handle(session.id).await.unwrap();
        let slot = handle.commands.reserve().await.unwrap();
        handle.shutdown().await.unwrap();
        handle.commands.closed().await;

        let (reply, receiver) = oneshot::channel();
        slot.send(SessionCommand::Summary(reply));
        // The handle keeps the mailbox alive, so only the actor can drop the command.
        let answer = tokio::time::timeout(std::time::Duration::from_secs(30), receiver)
            .await
            .expect("the ended actor drops the command");
        assert!(answer.is_err());
    }

    #[tokio::test]
    async fn cancelled_child_transition_reply_still_notifies_once() {
        let root = tempfile::tempdir().unwrap();
        let manager = crate::SessionManager::persistent(root.path()).unwrap();
        let parent = manager
            .create_session(None, root.path().into())
            .await
            .unwrap();
        let handle = manager.session_handle(parent.id).await.unwrap();
        let child = SessionId::new();
        let mut notifications = manager.subscribe_mutations();
        for published in [false, true] {
            // On this current-thread runtime the mailbox enqueue completes without
            // yielding; abandon the reply before the actor can process the command.
            let (reply, receiver) = oneshot::channel();
            handle
                .commands
                .send(SessionCommand::RecordChildTransition {
                    child,
                    title: None,
                    published,
                    activity_timestamp_ms: manager.next_activity_timestamp_ms(),
                    mutations: manager.mutation_tx.clone(),
                    reply,
                })
                .await
                .unwrap();
            drop(receiver);
            // The actor's next command is a barrier after the abandoned request.
            handle
                .record_child_transition(
                    child,
                    None,
                    published,
                    manager.next_activity_timestamp_ms(),
                    manager.mutation_tx.clone(),
                )
                .await
                .unwrap();
            let notification = notifications.try_recv().expect("committed notification");
            assert_eq!(notification.session_id, parent.id);
            assert_eq!(notification.summary.id, parent.id);
            assert!(if published {
                matches!(notification.event.kind, SessionEventKind::SessionChildPublished { child_id, .. } if child_id == child)
            } else {
                matches!(notification.event.kind, SessionEventKind::SessionChildLinked { child_id } if child_id == child)
            });
            assert!(matches!(
                notifications.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ));
        }
        let events = manager.session_history(parent.id).await.unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event.kind,
                    SessionEventKind::SessionChildLinked { child_id } if child_id == child
                ))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event.kind,
                    SessionEventKind::SessionChildPublished { child_id, .. } if child_id == child
                ))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn rejected_child_transition_does_not_notify() {
        let root = tempfile::tempdir().unwrap();
        let manager = crate::SessionManager::persistent_with_metrics_and_lease_owner(
            root.path(),
            bcode_metrics::MetricsRegistry::default(),
            crate::lease::SessionLeaseOwnerContext {
                daemon_instance_id: Some("notification-requester".into()),
                build_fingerprint: Some("notification-test-build".into()),
                ..crate::lease::SessionLeaseOwnerContext::default()
            },
        )
        .unwrap();
        let parent = manager
            .create_session(None, root.path().into())
            .await
            .unwrap();
        let handle = manager.session_handle(parent.id).await.unwrap();
        handle.release_idle_resources().await.unwrap();
        let foreign = crate::SessionManager::persistent_with_metrics_and_lease_owner(
            root.path(),
            bcode_metrics::MetricsRegistry::default(),
            crate::lease::SessionLeaseOwnerContext {
                daemon_instance_id: Some("notification-foreign-owner".into()),
                build_fingerprint: Some("notification-test-build".into()),
                ..crate::lease::SessionLeaseOwnerContext::default()
            },
        )
        .unwrap();
        let foreign_handle = foreign.session_handle(parent.id).await.unwrap();
        let _ownership = foreign_handle
            .acquire_ownership(SessionOwnershipKind::RuntimeWork)
            .await
            .unwrap();
        let mut notifications = manager.subscribe_mutations();
        for published in [false, true] {
            assert!(
                handle
                    .record_child_transition(
                        SessionId::new(),
                        None,
                        published,
                        manager.next_activity_timestamp_ms(),
                        manager.mutation_tx.clone(),
                    )
                    .await
                    .is_err()
            );
            assert!(matches!(
                notifications.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ));
        }
        assert!(
            !foreign
                .session_history(parent.id)
                .await
                .unwrap()
                .iter()
                .any(|event| matches!(
                    event.kind,
                    SessionEventKind::SessionChildLinked { .. }
                        | SessionEventKind::SessionChildPublished { .. }
                ))
        );
    }
}

mod milestone;
#[cfg(test)]
mod read_connection_tests;
mod turn_continuation;

use super::{
    Arc, ClientId, Instant, PathBuf, ProjectionWindow, ProjectionWindowRequest, SessionAttachment,
    SessionError, SessionEvent, SessionEventKind, SessionEventProvenance, SessionInputHistoryEntry,
    SessionLiveEvent, SessionLiveEventKind, SessionLoadStatusKind, SessionState,
    SessionStoreExecutor, SessionSummary, elapsed_ms, input_history_from_events,
    model_context_events_from_history, state::LiveTextStreamKey, usize_to_u64,
};
use crate::db::{MaterializedProjection, SessionDb, SessionDbError};
use crate::db_user_input_history::InputHistoryLimits;
use crate::lease::SessionLeaseGuard;
use bcode_metrics::MetricsContext;
use bcode_session_models::{
    ProjectionWindowAnchor, SessionHistoryAroundQuery, SessionHistoryCursor,
    SessionHistoryDirection, SessionHistoryPage, SessionHistoryQuery, SessionHistoryWindow,
    SessionId, SessionInputHistoryPage, SessionInspectionPage, SessionInspectionQuery, WorkId,
};
use std::collections::BTreeMap;
use std::sync::RwLock;
use tokio::sync::{broadcast, mpsc, oneshot};

/// Read access never shares ownership of the actor's cached connection. An unowned actor
/// opens a private connection whose lifetime ends with the read, without checkpointing close.
enum SessionDatabaseRead<'a> {
    Borrowed(&'a SessionDb),
    Scoped(SessionDb),
}

impl std::ops::Deref for SessionDatabaseRead<'_> {
    type Target = SessionDb;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Borrowed(db) => db,
            Self::Scoped(db) => db,
        }
    }
}

const SESSION_DATABASE_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// How far `updated_at_ms` may drift before an activity-only change rewrites `manifest.json`.
const MANIFEST_ACTIVITY_REFRESH_INTERVAL_MS: u64 = 5_000;

/// The subset of a session summary that `manifest.json` exists to cache.
///
/// `display` covers every field a picker or catalog fallback renders; `updated_at_ms` is tracked
/// separately so pure activity ticks can be coalesced instead of rewriting the file per event.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ManifestSummaryIdentity {
    display: SessionSummary,
    updated_at_ms: u64,
}

impl ManifestSummaryIdentity {
    fn from_summary(summary: &SessionSummary) -> Self {
        let mut display = summary.clone();
        display.client_count = 0;
        display.updated_at_ms = 0;
        Self {
            display,
            updated_at_ms: summary.updated_at_ms,
        }
    }
}
const MAX_ACTIVE_TEXT_STREAM_KEYS: usize = 32;
const MAX_ACTIVE_TEXT_STREAM_TOMBSTONES: usize = 64;
const MAX_ACTIVE_TEXT_STREAM_BYTES_PER_KEY: usize = 256 * 1024;
const MAX_ACTIVE_TEXT_STREAM_BYTES_PER_SESSION: usize = 1024 * 1024;

fn bounded_text_suffix(text: &str, max_bytes: usize) -> (&str, usize) {
    if text.len() <= max_bytes {
        return (text, 0);
    }
    let mut start = text.len().saturating_sub(max_bytes);
    while !text.is_char_boundary(start) {
        start = start.saturating_add(1);
    }
    (&text[start..], start)
}

const fn append_rejection_metric(error: &SessionDbError) -> &'static str {
    match error {
        SessionDbError::WriterIncompatible { .. } => {
            "session.actor.append_event.rejected.writer_incompatible_total"
        }
        SessionDbError::RequiresStorageFeatures { .. } => {
            "session.actor.append_event.rejected.requires_storage_features_total"
        }
        SessionDbError::ModelContextProjectionStale { .. }
        | SessionDbError::ProjectionStale { .. } => {
            "session.actor.append_event.rejected.projection_stale_total"
        }
        SessionDbError::ModelContextProjectionVersion { .. }
        | SessionDbError::ProjectionIncompatible { .. } => {
            "session.actor.append_event.rejected.projection_incompatible_total"
        }
        SessionDbError::InvalidCanonicalAppendSequence { .. }
        | SessionDbError::InvalidCanonicalSequence { .. } => {
            "session.actor.append_event.rejected.canonical_sequence_total"
        }
        SessionDbError::TransientContribution { .. } => {
            "session.actor.append_event.rejected.transient_contribution_total"
        }
        SessionDbError::Connection(_)
        | SessionDbError::Database(_)
        | SessionDbError::Migration(_)
        | SessionDbError::Io(_)
        | SessionDbError::Lease(_)
        | SessionDbError::Serialize(_)
        | SessionDbError::PersistedEvent(_)
        | SessionDbError::InvalidCompactionMarker { .. }
        | SessionDbError::InvalidData(_)
        | SessionDbError::InvalidRow { .. }
        | SessionDbError::LogNotEmptied
        | SessionDbError::MigrationHistoryIncompatible { .. }
        | SessionDbError::HistoryReadLimitExceeded { .. } => {
            "session.actor.append_event.rejected.storage_error_total"
        }
    }
}

fn record_append_rejection_metrics(
    metrics: &bcode_metrics::MetricsRegistry,
    result: &Result<(), SessionDbError>,
) {
    if let Err(error) = result {
        metrics.increment_counter("session.actor.append_event.rejected_total");
        metrics.increment_counter(append_rejection_metric(error));
    }
}

#[derive(Debug, Clone)]
pub struct SessionHandle {
    commands: mpsc::Sender<SessionCommand>,
    snapshot: Arc<RwLock<SessionSnapshot>>,
    activity_notifications: Arc<RwLock<Option<tokio::sync::broadcast::Sender<SessionId>>>>,
}

/// Categories of server work that can keep a persistent session owned after clients detach.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SessionOwnershipKind {
    /// A prompt, skill, or compaction command accepted for later execution.
    QueuedCommand,
    /// Runtime work that can access or mutate canonical session state.
    RuntimeWork,
    /// A plugin invocation that can still publish canonical session results.
    PluginInvocation,
}

impl SessionOwnershipKind {
    const fn label(self) -> &'static str {
        match self {
            Self::QueuedCommand => "queued_command",
            Self::RuntimeWork => "runtime_work",
            Self::PluginInvocation => "plugin_invocation",
        }
    }
}

/// Snapshot of ownership blockers currently registered with one session actor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionOwnershipSnapshot {
    /// Number of clients attached to the actor.
    pub attached_clients: usize,
    /// Long-lived ownership guards grouped by category.
    pub guards: BTreeMap<SessionOwnershipKind, u64>,
    /// Whether a session database handle could not be proven closed during release.
    ///
    /// This is never a reason to withhold a release attempt; it records that an otherwise
    /// quiescent release could not complete because the backend connection stayed open.
    pub database_handle_retained: bool,
}

/// Outcome of releasing one actor's cached session database handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DatabaseRelease {
    /// The handle was closed, proven terminal, and dropped.
    Released,
    /// No cached handle was held.
    AlreadyReleased,
    /// The connection could not be proven closed, so the handle is still held.
    Retained,
}

/// Result of an atomic quiescent ownership-release attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionOwnershipRelease {
    /// Runtime ownership and cached database resources were released.
    Released,
    /// The actor did not own the persistent session.
    AlreadyUnowned,
    /// Clients or typed guards still require runtime ownership, or the database stayed open.
    Blocked(SessionOwnershipSnapshot),
}

impl SessionOwnershipSnapshot {
    /// Return whether no client or long-lived activity currently requires ownership.
    #[must_use]
    pub fn is_quiescent(&self) -> bool {
        self.attached_clients == 0 && self.guards.values().all(|count| *count == 0)
    }
}

/// Cloneable hold that keeps one persistent session's compatibility lease alive.
///
/// Dropping the final clone notifies the actor, which serially reevaluates quiescent release.
#[derive(Debug, Clone)]
pub struct SessionOwnershipGuard {
    _inner: Arc<SessionOwnershipGuardInner>,
}

#[derive(Debug)]
struct SessionOwnershipGuardInner {
    releases: mpsc::UnboundedSender<OwnershipRelease>,
    kind: SessionOwnershipKind,
    lease: Option<Arc<SessionLeaseGuard>>,
}

#[derive(Debug)]
struct OwnershipRelease {
    kind: SessionOwnershipKind,
    lease: Option<Arc<SessionLeaseGuard>>,
}

impl Drop for SessionOwnershipGuardInner {
    fn drop(&mut self) {
        let _ = self.releases.send(OwnershipRelease {
            kind: self.kind,
            lease: self.lease.take(),
        });
    }
}

impl SessionHandle {
    #[must_use]
    pub fn new(
        state: SessionState,
        store: Option<SessionStoreExecutor>,
        lease: Option<SessionLeaseGuard>,
    ) -> Self {
        Self::new_with_db(state, store, lease, None)
    }

    /// Create a handle whose actor starts with an already-open session database.
    ///
    /// Loading a persistent session validates storage compatibility, readiness, and projected
    /// state through one database handle; passing that handle along lets the actor's first write
    /// reuse it instead of opening the file again. Turso opens take an exclusive file lock, so
    /// every avoided reopen is also one fewer window in which a concurrent daemon can collide.
    #[must_use]
    pub(crate) fn new_with_db(
        state: SessionState,
        store: Option<SessionStoreExecutor>,
        lease: Option<SessionLeaseGuard>,
        db: Option<SessionDb>,
    ) -> Self {
        let snapshot = Arc::new(RwLock::new(SessionSnapshot::from_state(
            &state,
            lease.is_some(),
        )));
        let (commands, receiver) = mpsc::channel(256);
        let (ownership_releases, ownership_release_receiver) = mpsc::unbounded_channel();
        let activity_notifications = Arc::new(RwLock::new(None));
        let actor = SessionActor {
            activity_notifications: Arc::clone(&activity_notifications),
            state,
            store,
            lease: lease.map(Arc::new),
            ownership_guards: BTreeMap::new(),
            db_write_ready: db.is_some(),
            db_close_failed: false,
            db,
            last_manifest_summary: None,
            memory_usage_timestamps: BTreeMap::new(),
            pending_original_usage: None,
            memory_canonical_usage: BTreeMap::new(),
            memory_original_usage: BTreeMap::new(),
            pending_usage_cost: None,
            memory_pending_by_turn: BTreeMap::new(),
            memory_pending_submissions: BTreeMap::new(),
            memory_running_turns: std::collections::BTreeSet::new(),
            memory_queue_visible: BTreeMap::new(),
            memory_queue_by_turn: BTreeMap::new(),
            memory_recovery_operations: BTreeMap::new(),
            memory_submissions: BTreeMap::new(),
            memory_started_work: BTreeMap::new(),
            memory_usage: bcode_session_models::SessionUsageSummary::default(),
            memory_usage_requests: BTreeMap::new(),
            commands: receiver,
            ownership_releases,
            ownership_release_receiver,
            snapshot: Arc::clone(&snapshot),
        };
        tokio::spawn(actor.run());
        Self {
            commands,
            snapshot,
            activity_notifications,
        }
    }

    #[must_use]
    pub(crate) fn with_activity_notifications(
        self,
        sender: tokio::sync::broadcast::Sender<SessionId>,
    ) -> Self {
        *self
            .activity_notifications
            .write()
            .expect("activity notification lock") = Some(sender);
        self
    }

    pub fn snapshot(&self) -> SessionSnapshot {
        self.snapshot
            .read()
            .expect("session snapshot lock poisoned")
            .clone()
    }

    async fn send<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<T>) -> SessionCommand,
    ) -> Result<T, SessionError> {
        let (reply, receiver) = oneshot::channel();
        self.commands
            .send(build(reply))
            .await
            .map_err(|_| SessionError::NotFound(self.snapshot().summary.id))?;
        receiver
            .await
            .map_err(|_| SessionError::NotFound(self.snapshot().summary.id))
    }

    pub async fn set_composer_draft(
        &self,
        text: String,
        updated_at_ms: u64,
    ) -> Result<(), SessionError> {
        self.send(|reply| SessionCommand::SetComposerDraft {
            text,
            updated_at_ms,
            reply,
        })
        .await?
    }

    pub async fn composer_draft(&self) -> Result<Option<String>, SessionError> {
        self.send(SessionCommand::ComposerDraft).await?
    }

    /// Queue, remove, or list native input held until the native agent can take it.
    pub async fn native_input_queue(
        &self,
        change: NativeInputQueueChange,
    ) -> Result<Vec<bcode_session_models::external_harness::QueuedNativeInput>, SessionError> {
        self.send(|reply| SessionCommand::NativeInputQueue { change, reply })
            .await?
    }

    /// Validate that the next append can begin on the actor-owned database connection.
    ///
    /// # Errors
    ///
    /// Returns a session database error when the writer contract or required projections are not
    /// ready for the next append.
    pub async fn validate_write_readiness(&self) -> Result<(), SessionError> {
        self.send(SessionCommand::ValidateWriteReadiness).await?
    }

    /// Reload persisted state through the actor's cached database and validate append readiness.
    ///
    /// # Errors
    ///
    /// Returns a session database error when the session is unowned, the writer contract or
    /// required projections are not ready, or the session-state projection is stale.
    pub(crate) async fn reload_state_and_validate_write_readiness(
        &self,
    ) -> Result<(), SessionError> {
        self.send(SessionCommand::ReloadStateAndValidateWriteReadiness)
            .await?
    }

    /// Compute bounded session health through the actor's cached database handle.
    ///
    /// # Errors
    ///
    /// Returns an error when the session database does not exist or cannot be opened; the caller
    /// then falls back to its own probe.
    pub(crate) async fn health(&self, root: PathBuf) -> Result<super::SessionHealth, SessionError> {
        self.send(|reply| SessionCommand::Health { root, reply })
            .await?
    }

    /// Session-owned repricing of facts; the caller supplies pure model-catalog valuation.
    /// The call is explicit maintenance and serialized with canonical writes.
    ///
    /// # Errors
    ///
    /// Returns an error if ownership, storage, valuation, or commit validation fails.
    pub async fn renormalize_usage(
        &self,
        range: bcode_session_models::SessionCostRange,
        normalize: UsageNormalizer,
    ) -> Result<(u64, bcode_session_models::SessionUsageSummary), SessionError> {
        self.send(|reply| SessionCommand::RenormalizeUsage {
            range,
            normalize,
            reply,
        })
        .await?
    }

    pub async fn reprice_usage(
        &self,
        range: bcode_session_models::SessionCostRange,
        price: UsagePricer,
    ) -> Result<(u64, bcode_session_models::SessionUsageSummary), SessionError> {
        self.send(|reply| SessionCommand::RepriceUsage {
            range,
            price,
            reply,
        })
        .await?
    }

    pub async fn append_usage_with_cost(
        &self,
        kind: SessionEventKind,
        cost: bcode_session_models::SessionCostEstimate,
        original: Option<bcode_session_models::OriginalUsage>,
        activity_timestamp_ms: u64,
    ) -> Result<SessionEvent, SessionError> {
        self.send(|reply| SessionCommand::AppendUsage {
            kind,
            cost,
            original,
            activity_timestamp_ms,
            reply,
        })
        .await?
    }

    pub async fn append_permission_batch_resolved(
        &self,
        permission_ids: Vec<String>,
        approved: bool,
        activity_timestamp_ms: u64,
    ) -> Result<Vec<SessionEvent>, SessionError> {
        self.send(|reply| SessionCommand::ResolvePermissionBatch {
            permission_ids,
            approved,
            activity_timestamp_ms,
            reply,
        })
        .await?
    }

    pub(crate) async fn append_events(
        &self,
        events: Vec<(SessionEventKind, Option<SessionEventProvenance>)>,
        activity_timestamp_ms: u64,
    ) -> Result<Vec<SessionEvent>, SessionError> {
        self.send(|reply| SessionCommand::AppendEvents {
            events,
            activity_timestamp_ms,
            reply,
        })
        .await?
    }

    pub(crate) async fn harness_submission_evidence(
        &self,
        submission_id: String,
        attempt_id: String,
    ) -> Result<
        Option<(
            bcode_session_models::ExternalHarnessOwner,
            bcode_harness_models::HarnessObservationPage,
        )>,
        SessionError,
    > {
        self.send(|reply| SessionCommand::HarnessSubmissionEvidence {
            submission_id,
            attempt_id,
            reply,
        })
        .await?
    }

    pub(crate) async fn harness_submission_acceptance(
        &self,
        submission_id: String,
        attempt_id: String,
    ) -> Result<Option<bcode_harness_models::HarnessObservation>, SessionError> {
        self.send(|reply| SessionCommand::HarnessSubmissionAcceptance {
            submission_id,
            attempt_id,
            reply,
        })
        .await?
    }
    pub(crate) async fn harness_retained_request(
        &self,
        request: bcode_session_models::ExternalHarnessRequest,
    ) -> Result<Option<bcode_session_models::ExternalHarnessClaim>, SessionError> {
        self.send(|reply| SessionCommand::HarnessRetainedRequest {
            request: Box::new(request),
            reply,
        })
        .await?
    }
    pub(crate) async fn harness_snapshot(
        &self,
    ) -> Result<Option<bcode_session_models::ExternalHarnessState>, SessionError> {
        self.send(SessionCommand::HarnessSnapshot).await?
    }
    pub(crate) async fn harness_history(
        &self,
        after: Option<String>,
        limit: u16,
    ) -> Result<bcode_harness_models::HarnessObservationPage, SessionError> {
        self.send(|reply| SessionCommand::HarnessHistory {
            after,
            limit,
            reply,
        })
        .await?
    }
    pub(crate) async fn harness_operation(
        &self,
        owner: bcode_session_models::ExternalHarnessOwner,
        action: harness::HarnessAction,
        timestamp: u64,
    ) -> Result<harness::HarnessResult, SessionError> {
        self.send(|reply| SessionCommand::HarnessOperation {
            owner,
            action,
            timestamp,
            reply,
        })
        .await?
    }

    pub(crate) async fn managed_tool_action(
        &self,
        owner: bcode_session_models::ExternalHarnessOwner,
        action: managed_tool::Action,
        timestamp: u64,
    ) -> Result<managed_tool::Reply, SessionError> {
        self.send(|reply| SessionCommand::ManagedTool {
            owner,
            action,
            timestamp,
            reply,
        })
        .await?
    }

    pub(crate) async fn external_backend_page(
        &self,
        query: bcode_session_models::external_backend::ExternalBackendQuery,
    ) -> Result<bcode_session_models::external_backend::ExternalBackendPage, SessionError> {
        self.send(|reply| SessionCommand::ExternalBackendPage { query, reply })
            .await?
    }

    pub(crate) async fn external_backend_binding(
        &self,
    ) -> Result<Option<SessionEvent>, SessionError> {
        self.send(|reply| SessionCommand::ExternalBackendBinding { reply })
            .await?
    }

    pub async fn append_event(
        &self,
        kind: SessionEventKind,
        activity_timestamp_ms: u64,
    ) -> Result<SessionEvent, SessionError> {
        self.send(|reply| SessionCommand::AppendEvent {
            kind,
            provenance: None,
            activity_timestamp_ms,
            reply,
        })
        .await?
    }

    /// Record one exact child transition through the canonical parent writer.
    pub(crate) async fn record_child_transition(
        &self,
        child: SessionId,
        title: Option<String>,
        published: bool,
        activity_timestamp_ms: u64,
        mutations: broadcast::Sender<crate::SessionMutationCommitted>,
    ) -> Result<Option<SessionEvent>, SessionError> {
        self.send(|reply| SessionCommand::RecordChildTransition {
            child,
            title,
            published,
            activity_timestamp_ms,
            mutations,
            reply,
        })
        .await?
    }

    pub async fn commit_durable_interaction(
        &self,
        operation: bcode_session_models::DurableInteractionOperation,
        activity_timestamp_ms: u64,
        mutations: broadcast::Sender<crate::SessionMutationCommitted>,
        guard: Arc<dyn crate::DurableInteractionCommitGuard>,
    ) -> Result<bcode_session_models::DurableInteractionReceipt, SessionError> {
        self.send(|reply| SessionCommand::CommitDurableInteraction {
            operation,
            activity_timestamp_ms,
            mutations,
            guard,
            reply,
        })
        .await?
    }

    pub async fn durable_interaction(
        &self,
        key: bcode_session_models::DurableInteractionKey,
    ) -> Result<Option<bcode_session_models::DurableInteractionRecord>, SessionError> {
        self.send(|reply| SessionCommand::DurableInteraction { key, reply })
            .await?
    }

    pub async fn durable_interaction_source(
        &self,
        invocation_id: String,
        exchange_id: String,
    ) -> Result<crate::DurableInteractionFacts, SessionError> {
        self.send(|reply| SessionCommand::DurableInteractionSource {
            invocation_id,
            exchange_id,
            reply,
        })
        .await?
    }

    pub async fn durable_interaction_exchange_facts(
        &self,
        invocation_sequence: u64,
        exchange_id: String,
    ) -> Result<crate::DurableInteractionFacts, SessionError> {
        self.send(|reply| SessionCommand::DurableInteractionExchangeFacts {
            invocation_sequence,
            exchange_id,
            reply,
        })
        .await?
    }

    pub async fn durable_interaction_facts(
        &self,
        invocation_sequence: u64,
        exchange_sequence: u64,
    ) -> Result<crate::DurableInteractionFacts, SessionError> {
        self.send(|reply| SessionCommand::DurableInteractionFacts {
            invocation_sequence,
            exchange_sequence,
            reply,
        })
        .await?
    }

    pub async fn durable_interaction_operation(
        &self,
        key: bcode_session_models::DurableInteractionKey,
        operation_id: String,
    ) -> Result<Option<crate::DurableInteractionOperationRecord>, SessionError> {
        self.send(|reply| SessionCommand::DurableInteractionOperation {
            key,
            operation_id,
            reply,
        })
        .await?
    }

    pub async fn durable_interaction_for_invocation(
        &self,
        invocation_id: String,
    ) -> Result<Option<bcode_session_models::DurableInteractionRecord>, SessionError> {
        self.send(|reply| SessionCommand::DurableInteractionForInvocation {
            invocation_id,
            reply,
        })
        .await?
    }

    pub async fn durable_interaction_page(
        &self,
        query: bcode_session_models::DurableInteractionQuery,
    ) -> Result<bcode_session_models::DurableInteractionPage, SessionError> {
        self.send(|reply| SessionCommand::DurableInteractionPage { query, reply })
            .await?
    }

    pub async fn append_event_at_generation(
        &self,
        kind: SessionEventKind,
        expected_generation: u64,
        activity_timestamp_ms: u64,
    ) -> Result<SessionEvent, SessionError> {
        self.append_with_guard(
            kind,
            AppendGuard::Generation(expected_generation),
            activity_timestamp_ms,
        )
        .await
    }

    pub(crate) async fn append_with_guard(
        &self,
        kind: SessionEventKind,
        guard: AppendGuard,
        activity_timestamp_ms: u64,
    ) -> Result<SessionEvent, SessionError> {
        self.send(|reply| SessionCommand::GuardedAppend {
            kind,
            guard,
            activity_timestamp_ms,
            reply,
        })
        .await?
    }

    pub async fn append_event_with_provenance(
        &self,
        kind: SessionEventKind,
        provenance: Option<SessionEventProvenance>,
        activity_timestamp_ms: u64,
    ) -> Result<SessionEvent, SessionError> {
        self.send(|reply| SessionCommand::AppendEvent {
            kind,
            provenance,
            activity_timestamp_ms,
            reply,
        })
        .await?
    }

    pub async fn append_tool_invocation_result(
        &self,
        record: bcode_session_models::ToolInvocationResultRecord,
        activity_timestamp_ms: u64,
    ) -> Result<SessionEvent, SessionError> {
        self.send(|reply| SessionCommand::AppendToolInvocationResult {
            record,
            activity_timestamp_ms,
            reply,
        })
        .await?
    }

    pub(crate) async fn submission_queue_status(
        &self,
    ) -> Result<bcode_session_models::SubmissionQueueStatus, SessionError> {
        self.send(|reply| SessionCommand::SubmissionQueueStatus { reply })
            .await?
    }

    pub(crate) async fn check_submission_recovery_retry(
        &self,
        kind: SessionEventKind,
    ) -> Result<Option<bcode_session_models::SubmissionRecoveryResult>, SessionError> {
        self.send(|reply| SessionCommand::SubmissionRecoveryRetry {
            kind: Box::new(kind),
            reply,
        })
        .await?
    }

    pub(crate) async fn recover_submission(
        &self,
        kind: SessionEventKind,
        timestamp_ms: u64,
    ) -> Result<(bcode_session_models::SubmissionRecord, Option<SessionEvent>), SessionError> {
        self.send(|reply| SessionCommand::SubmissionMutation {
            mutation: SubmissionMutation::Recover(Box::new(kind)),
            timestamp_ms,
            reply,
        })
        .await?
    }

    pub async fn turn_receipt(
        &self,
        producer: String,
        idempotency_key: String,
    ) -> Result<Option<bcode_session_models::TurnReceipt>, SessionError> {
        self.send(|reply| SessionCommand::TurnReceipt {
            producer,
            idempotency_key,
            reply,
        })
        .await?
    }

    /// Durably accept input without making it model-visible. Exact retries are idempotent.
    /// # Errors
    /// Returns storage, ownership, or conflicting identity errors.
    pub async fn accept_submission(
        &self,
        submission: bcode_session_models::PromptSubmission,
        timestamp_ms: u64,
    ) -> Result<(bcode_session_models::SubmissionRecord, Option<SessionEvent>), SessionError> {
        self.send(|reply| SessionCommand::SubmissionMutation {
            mutation: SubmissionMutation::Accept(Box::new(submission)),
            timestamp_ms,
            reply,
        })
        .await?
    }

    /// Activate accepted input into its pre-resolved turn at the current conversation position.
    /// The runtime must call this only at a compatible safe provider boundary.
    /// # Errors
    /// Returns an error for missing, cancelled, conflicting or terminal-target submissions.
    pub async fn activate_submission(
        &self,
        id: bcode_session_models::SubmissionId,
        timestamp_ms: u64,
    ) -> Result<(bcode_session_models::SubmissionRecord, Option<SessionEvent>), SessionError> {
        self.send(|reply| SessionCommand::SubmissionMutation {
            mutation: SubmissionMutation::Activate(id),
            timestamp_ms,
            reply,
        })
        .await?
    }

    /// Cancel unactivated input. Activated input requires normal turn cancellation instead.
    /// # Errors
    /// Returns ownership, storage or conflicting transition errors.
    pub async fn cancel_submission(
        &self,
        id: bcode_session_models::SubmissionId,
        timestamp_ms: u64,
    ) -> Result<(bcode_session_models::SubmissionRecord, Option<SessionEvent>), SessionError> {
        self.send(|reply| SessionCommand::SubmissionMutation {
            mutation: SubmissionMutation::Cancel(id),
            timestamp_ms,
            reply,
        })
        .await?
    }

    /// Exact bounded lookup independent of the visible history window.
    /// # Errors
    /// Returns storage or stale projection errors.
    pub async fn submission(
        &self,
        id: bcode_session_models::SubmissionId,
    ) -> Result<Option<bcode_session_models::SubmissionRecord>, SessionError> {
        self.send(|reply| SessionCommand::SubmissionLookup { id, reply })
            .await?
    }

    /// Bounded pending page ordered by acceptance, capped at 256 records.
    /// # Errors
    /// Returns storage or stale projection errors.
    pub async fn pending_submissions(
        &self,
        after: Option<u64>,
        limit: usize,
    ) -> Result<Vec<bcode_session_models::SubmissionRecord>, SessionError> {
        self.send(|reply| SessionCommand::PendingSubmissions {
            after,
            limit,
            reply,
        })
        .await?
    }

    pub async fn started_work_submissions(
        &self,
    ) -> Result<Vec<bcode_session_models::SubmissionRecord>, SessionError> {
        self.send(|reply| SessionCommand::StartedWorkSubmissions { reply })
            .await?
    }

    pub async fn resolved_submissions(
        &self,
        before: Option<u64>,
        limit: usize,
    ) -> Result<Vec<bcode_session_models::SubmissionRecord>, SessionError> {
        self.send(|reply| SessionCommand::ResolvedSubmissions {
            before,
            limit,
            reply,
        })
        .await?
    }

    pub async fn pending_submissions_for_turn(
        &self,
        turn_id: bcode_session_models::TurnId,
        after: Option<u64>,
        limit: usize,
    ) -> Result<Vec<bcode_session_models::SubmissionRecord>, SessionError> {
        self.send(|reply| SessionCommand::PendingSubmissionsForTurn {
            turn_id,
            after,
            limit,
            reply,
        })
        .await?
    }
    pub async fn observe_submission_context(
        &self,
        id: bcode_session_models::SubmissionId,
        issue: bcode_session_models::SubmissionContextIssue,
        timestamp_ms: u64,
    ) -> Result<(bcode_session_models::SubmissionRecord, Option<SessionEvent>), SessionError> {
        self.send(|reply| SessionCommand::SubmissionMutation {
            mutation: SubmissionMutation::Observe(id, issue),
            timestamp_ms,
            reply,
        })
        .await?
    }
    pub async fn admit_queued_turn(
        &self,
        client_id: ClientId,
        text: String,
        admission: bcode_session_models::TurnAdmissionMetadata,
        descriptor: Option<bcode_session_models::SubmissionExecutionDescriptor>,
        timestamp_ms: u64,
    ) -> Result<TurnAdmissionResult, SessionError> {
        self.send(|reply| SessionCommand::AdmitQueuedTurn {
            client_id,
            text,
            admission: Box::new(admission),
            descriptor: descriptor.map(Box::new),
            timestamp_ms,
            reply,
        })
        .await?
    }

    pub async fn append_user_message(
        &self,
        client_id: ClientId,
        text: String,
        admission: bcode_session_models::TurnAdmissionMetadata,
        activity_timestamp_ms: u64,
    ) -> Result<TurnAdmissionResult, SessionError> {
        self.send(|reply| SessionCommand::AppendUserMessage {
            client_id,
            text,
            admission,
            activity_timestamp_ms,
            reply,
        })
        .await?
    }

    pub async fn attach(
        &self,
        client_id: ClientId,
        mode: AttachMode,
    ) -> Result<SessionAttachment, SessionError> {
        let (reply, receiver) = oneshot::channel();
        let queued_at = Instant::now();
        self.commands
            .send(SessionCommand::Attach {
                client_id,
                mode,
                queued_at,
                reply,
            })
            .await
            .map_err(|_| SessionError::NotFound(self.snapshot().summary.id))?;
        receiver
            .await
            .map_err(|_| SessionError::NotFound(self.snapshot().summary.id))?
    }

    #[cfg(test)]
    pub async fn cancel_attach_before_reply(
        &self,
        client_id: ClientId,
        mode: AttachMode,
    ) -> Result<(), SessionError> {
        let (reply, receiver) = oneshot::channel();
        self.commands
            .send(SessionCommand::Attach {
                client_id,
                mode,
                queued_at: Instant::now(),
                reply,
            })
            .await
            .map_err(|_| SessionError::NotFound(self.snapshot().summary.id))?;
        drop(receiver);
        let _summary = self.summary().await?;
        Ok(())
    }

    pub async fn subscribe_events(&self) -> Result<SessionEventReceivers, SessionError> {
        self.send(SessionCommand::SubscribeEvents).await?
    }

    pub(crate) async fn subscribe_events_bounded(
        &self,
        limits: bcode_session_models::SessionObservationSourceLimits,
    ) -> Result<crate::BoundedSessionEventSubscription, SessionError> {
        self.send(|reply| SessionCommand::SubscribeEventsBounded { limits, reply })
            .await?
    }

    pub async fn detach(&self, client_id: ClientId) -> Result<bool, SessionError> {
        self.send(|reply| SessionCommand::Detach { client_id, reply })
            .await?
    }

    pub(crate) async fn observed_child_page(
        &self,
        after: Option<SessionId>,
        limit: usize,
    ) -> Result<(Vec<SessionId>, bool), SessionError> {
        self.send(|reply| SessionCommand::ObservedChildPage {
            after,
            limit,
            reply,
        })
        .await?
    }

    pub(crate) async fn observed_child_receipt(
        &self,
        child: SessionId,
    ) -> Result<Option<bool>, SessionError> {
        self.send(|reply| SessionCommand::ObservedChildReceipt { child, reply })
            .await?
    }

    /// Read bounded canonical metadata through this actor's owned connection.
    /// This does not acquire ownership, repair projections, or close the runtime database.
    pub(crate) async fn observed_summary(
        &self,
    ) -> Result<(SessionSummary, Vec<SessionEvent>), SessionError> {
        self.send(SessionCommand::ObservedSummary).await?
    }

    pub async fn summary(&self) -> Result<SessionSummary, SessionError> {
        self.send(SessionCommand::Summary).await
    }

    pub async fn working_directory(&self) -> Result<PathBuf, SessionError> {
        self.send(SessionCommand::WorkingDirectory).await
    }

    /// Return the complete durable event history.
    ///
    /// This method performs a full canonical event read and is reserved for explicit
    /// export/debug/history commands. Normal runtime flows must use bounded history pages,
    /// projection windows, or typed read models instead.
    pub async fn history(&self) -> Result<Vec<SessionEvent>, SessionError> {
        self.send(SessionCommand::History).await?
    }

    pub async fn projection_history_page_with_decode_budget(
        &self,
        request: ProjectionWindowRequest,
        budget: crate::persisted::EventDecodeBudget,
    ) -> Result<crate::ProjectionHistoryPage, crate::InitialObservationPageError> {
        self.send(|reply| SessionCommand::InitialProjectionHistory {
            request,
            budget,
            reply,
        })
        .await
        .map_err(crate::InitialObservationPageError::from)?
    }

    pub async fn history_page_with_decode_budget(
        &self,
        query: SessionHistoryQuery,
        budget: crate::persisted::EventDecodeBudget,
    ) -> Result<
        (SessionHistoryPage, crate::persisted::EventDecodeBudget),
        crate::InitialObservationPageError,
    > {
        self.send(|reply| SessionCommand::HistoryPageWithDecodeBudget {
            query,
            budget,
            reply,
        })
        .await
        .map_err(crate::InitialObservationPageError::from)?
    }

    pub async fn history_page(
        &self,
        query: SessionHistoryQuery,
    ) -> Result<SessionHistoryPage, SessionError> {
        self.send(|reply| SessionCommand::HistoryPage {
            query,
            fail_fast: false,
            reply,
        })
        .await?
    }

    /// Read a history page, or fail at once when another process has the database open.
    pub(crate) async fn try_history_page(
        &self,
        query: SessionHistoryQuery,
    ) -> Result<SessionHistoryPage, SessionError> {
        self.send(|reply| SessionCommand::HistoryPage {
            query,
            fail_fast: true,
            reply,
        })
        .await?
    }

    pub async fn history_around(
        &self,
        query: SessionHistoryAroundQuery,
    ) -> Result<SessionHistoryWindow, SessionError> {
        self.send(|reply| SessionCommand::HistoryAround { query, reply })
            .await?
    }

    pub async fn usage_page(
        &self,
        query: bcode_session_models::SessionUsageQuery,
    ) -> Result<bcode_session_models::SessionUsagePage, SessionError> {
        self.send(|reply| SessionCommand::UsagePage { query, reply })
            .await?
    }

    /// Read the bounded card-band projection without changing ownership.
    pub(crate) async fn glance_projection(
        &self,
    ) -> Result<bcode_session_models::SessionGlanceProjection, SessionError> {
        self.send(|reply| SessionCommand::GlanceProjection { reply })
            .await?
    }

    pub async fn commit_compaction_checkpoint(
        &self,
        request: crate::CompactionCheckpointCommit,
        timestamp_ms: u64,
    ) -> Result<SessionEvent, SessionError> {
        self.send(|reply| SessionCommand::CommitCompactionCheckpoint {
            request,
            timestamp_ms,
            reply,
        })
        .await?
    }

    pub async fn restart_compaction_checkpoint(
        &self,
        request: crate::CompactionCheckpointRestart,
        timestamp_ms: u64,
    ) -> Result<SessionEvent, SessionError> {
        self.send(|reply| SessionCommand::RestartCompactionCheckpoint {
            request,
            timestamp_ms,
            reply,
        })
        .await?
    }

    pub async fn compaction_checkpoint(
        &self,
        key: String,
    ) -> Result<Option<SessionEvent>, SessionError> {
        self.send(|reply| SessionCommand::CompactionCheckpoint { key, reply })
            .await?
    }

    pub async fn turn_evidence(&self, turn_id: String) -> Result<Vec<SessionEvent>, SessionError> {
        self.send(|reply| SessionCommand::TurnEvidence { turn_id, reply })
            .await?
    }

    /// Inspect secret-safe compaction evidence. At most three bounded index ranges of
    /// `limit + 1` metadata rows and `limit` payloads are read, with 2 MiB aggregate physical
    /// and decoded payload admission plus structural limits.
    ///
    /// Ephemeral sessions binary-seek the inclusive cursor and examine at most `limit`
    /// borrowed events, including unrelated events, with the same aggregate structural
    /// allowance. No repair or replay is performed.
    ///
    /// # Errors
    /// Returns storage/allowance errors; malformed or oversized evidence is a degraded page.
    pub async fn compaction_inspection_page(
        &self,
        query: bcode_session_models::SessionCompactionInspectionQuery,
    ) -> Result<bcode_session_models::SessionCompactionInspectionPage, SessionError> {
        self.send(|reply| SessionCommand::CompactionInspectionPage { query, reply })
            .await?
    }

    pub async fn inspection_page(
        &self,
        query: SessionInspectionQuery,
    ) -> Result<SessionInspectionPage, SessionError> {
        self.send(|reply| SessionCommand::InspectionPage { query, reply })
            .await?
    }

    pub async fn projection_window(
        &self,
        request: ProjectionWindowRequest,
    ) -> Result<ProjectionWindow, SessionError> {
        self.send(|reply| SessionCommand::ProjectionWindowFromIndex { request, reply })
            .await?
    }

    pub async fn events_range(
        &self,
        start_sequence: u64,
        end_sequence: u64,
        max_events: usize,
    ) -> Result<Vec<SessionEvent>, SessionError> {
        self.send(|reply| SessionCommand::EventsRange {
            start_sequence,
            end_sequence,
            max_events,
            reply,
        })
        .await?
    }

    pub async fn latest_event_of_type(
        &self,
        event_type: &'static str,
    ) -> Result<Option<SessionEvent>, SessionError> {
        self.send(|reply| SessionCommand::LatestEventOfType { event_type, reply })
            .await?
    }

    pub async fn input_history(&self) -> Result<Vec<SessionInputHistoryEntry>, SessionError> {
        self.send(SessionCommand::InputHistory).await?
    }

    pub async fn input_history_page(
        &self,
        before_sequence: Option<u64>,
        limit: usize,
    ) -> Result<Vec<SessionInputHistoryEntry>, SessionError> {
        self.send(|reply| SessionCommand::InputHistoryPage {
            before_sequence,
            limit,
            reply,
        })
        .await?
    }

    pub async fn input_history_before(
        &self,
        before: u64,
    ) -> Result<SessionInputHistoryPage, SessionError> {
        self.send(|reply| SessionCommand::InputHistoryBefore { before, reply })
            .await?
    }

    pub async fn current_context_epoch(&self) -> Result<u64, SessionError> {
        self.send(SessionCommand::CurrentContextEpoch).await?
    }

    pub async fn current_context_occupancy(
        &self,
    ) -> Result<Option<bcode_session_models::RequestContextOccupancy>, SessionError> {
        self.send(SessionCommand::CurrentRequestContextOccupancy)
            .await?
    }

    /// Capture context and canonical tail in one serialized actor operation.
    /// # Errors
    /// Returns storage or projection errors.
    pub async fn activated_conversation_snapshot(
        &self,
    ) -> Result<bcode_session_models::ActivatedConversationSnapshot, SessionError> {
        self.send(SessionCommand::ActivatedConversationSnapshot)
            .await?
    }

    pub async fn model_context_events(&self) -> Result<Vec<SessionEvent>, SessionError> {
        self.send(SessionCommand::ModelContextEvents).await?
    }

    pub async fn interrupted_recovery_work(
        &self,
    ) -> Result<crate::InterruptedRecoveryWork, SessionError> {
        self.send(SessionCommand::InterruptedRecoveryWork).await?
    }

    pub async fn active_tool_runs(&self) -> Result<Vec<crate::db::ToolRun>, SessionError> {
        self.send(SessionCommand::ActiveToolRuns).await?
    }

    pub async fn runtime_work_by_ids(
        &self,
        ids: Vec<WorkId>,
        max_bytes: usize,
    ) -> Result<Vec<crate::db::RuntimeWorkProjection>, SessionError> {
        self.send(|reply| SessionCommand::RuntimeWorkByIds {
            ids,
            max_bytes,
            reply,
        })
        .await?
    }

    pub(crate) async fn runtime_work_history(
        &self,
        limit: usize,
    ) -> Result<Vec<crate::db::RuntimeWorkProjection>, SessionError> {
        self.send(|reply| SessionCommand::RuntimeWorkHistory { limit, reply })
            .await?
    }

    pub(crate) async fn plugin_status_note_events(
        &self,
        plugin_id: String,
        note_id: String,
    ) -> Result<Vec<SessionEvent>, SessionError> {
        self.send(|reply| SessionCommand::PluginStatusNoteEvents {
            plugin_id,
            note_id,
            reply,
        })
        .await?
    }

    pub(crate) async fn finalized_artifact_reference(
        &self,
        artifact_id: String,
        reference_key: String,
    ) -> Result<Option<crate::db::FinalizedArtifactReference>, SessionError> {
        self.send(|reply| SessionCommand::FinalizedArtifactReference {
            artifact_id,
            reference_key,
            reply,
        })
        .await?
    }

    pub async fn active_runtime_work(
        &self,
    ) -> Result<Vec<crate::db::RuntimeWorkProjection>, SessionError> {
        self.active_runtime_work_with_policy(false).await
    }

    pub(crate) async fn active_runtime_work_with_policy(
        &self,
        fail_fast: bool,
    ) -> Result<Vec<crate::db::RuntimeWorkProjection>, SessionError> {
        let queued = bcode_metrics::startup::phase("session.active_work.mailbox_wait");
        self.send(|reply| SessionCommand::ActiveRuntimeWork {
            reply,
            queued,
            fail_fast,
        })
        .await?
    }

    pub(crate) async fn model_revision(&self) -> Result<u64, SessionError> {
        self.send(SessionCommand::ModelRevision).await?
    }

    pub async fn current_runtime_selection(
        &self,
    ) -> Result<crate::SessionRuntimeSelection, SessionError> {
        self.send(SessionCommand::CurrentRuntimeSelection).await
    }

    pub async fn current_model_selection(
        &self,
    ) -> Result<(Option<String>, Option<String>), SessionError> {
        self.send(SessionCommand::CurrentModelSelection).await
    }

    pub async fn current_reasoning_selection(
        &self,
    ) -> Result<(Option<String>, Option<String>), SessionError> {
        self.send(SessionCommand::CurrentReasoningSelection).await
    }

    /// Return the reasoning selection remembered for one provider/model pair, when present.
    ///
    /// # Errors
    ///
    /// Returns an error when the session actor is unavailable.
    pub async fn remembered_reasoning_for_model(
        &self,
        scope: bcode_session_models::ModelScopeKey,
    ) -> Result<Option<crate::state::RememberedReasoning>, SessionError> {
        self.send(|reply| SessionCommand::RememberedReasoningForModel { scope, reply })
            .await
    }

    pub async fn current_agent_selection(&self) -> Result<Option<String>, SessionError> {
        self.send(SessionCommand::CurrentAgentSelection).await
    }

    pub async fn active_skill_activations(
        &self,
    ) -> Result<BTreeMap<bcode_skill_models::SkillId, u64>, SessionError> {
        self.send(SessionCommand::ActiveSkills).await?
    }

    pub async fn last_model_choice(&self) -> Result<Option<SessionEvent>, SessionError> {
        self.send(SessionCommand::LastModelChoice).await?
    }

    pub async fn set_current_agent(&self, agent_id: String) -> Result<(), SessionError> {
        self.send(|reply| SessionCommand::SetCurrentAgent { agent_id, reply })
            .await?
    }

    pub async fn save_current_agent(&self) -> Result<(), SessionError> {
        self.send(SessionCommand::SaveCurrentAgent).await?
    }

    pub async fn publish_live_event(
        &self,
        event: SessionLiveEventKind,
    ) -> Result<Option<SessionLiveEvent>, SessionError> {
        self.send(|reply| SessionCommand::PublishLive { event, reply })
            .await
    }

    pub async fn release_idle_resources(&self) -> Result<bool, SessionError> {
        self.send(SessionCommand::ReleaseIdleResources).await
    }

    pub async fn release_database_resources(&self) -> Result<bool, SessionError> {
        self.send(SessionCommand::ReleaseDatabaseResources).await
    }

    pub async fn acquire_ownership(
        &self,
        kind: SessionOwnershipKind,
    ) -> Result<SessionOwnershipGuard, SessionError> {
        self.send(|reply| SessionCommand::AcquireOwnership { kind, reply })
            .await?
    }

    pub async fn ownership_snapshot(&self) -> Result<SessionOwnershipSnapshot, SessionError> {
        self.send(SessionCommand::OwnershipSnapshot).await
    }

    pub async fn release_ownership_if_quiescent(
        &self,
    ) -> Result<SessionOwnershipRelease, SessionError> {
        self.send(SessionCommand::ReleaseOwnershipIfQuiescent).await
    }

    pub async fn adopt_lease(&self, lease: SessionLeaseGuard) -> Result<(), SessionError> {
        self.send(|reply| SessionCommand::AdoptLease {
            lease: Arc::new(lease),
            reply,
        })
        .await
    }

    pub fn client_count(&self) -> usize {
        self.snapshot().summary.client_count
    }

    pub async fn shutdown(&self) -> Result<(), SessionError> {
        self.send(SessionCommand::Shutdown).await
    }
}

#[derive(Debug, Clone)]
pub enum AttachMode {
    Full,
    Recent { limit: usize },
    ProjectionWindow { history: Vec<SessionEvent> },
}

type SessionEventReceivers = (
    SessionSummary,
    broadcast::Receiver<SessionEvent>,
    broadcast::Receiver<SessionLiveEvent>,
);

#[derive(Debug)]
pub struct TurnAdmissionResult {
    pub admission: bcode_session_models::TurnAdmission,
    pub events: Vec<SessionEvent>,
}

pub type UsagePricer = Arc<
    dyn Fn(&bcode_session_models::SessionTokenUsage) -> bcode_session_models::SessionCostEstimate
        + Send
        + Sync,
>;
/// Offline normalization/valuation supplied by the application, outside write transactions.
pub type UsageNormalizer = Arc<
    dyn Fn(
            bcode_session_models::SessionUsageSource,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<bcode_session_models::SessionUsageValuation, String>,
                    > + Send,
            >,
        > + Send
        + Sync,
>;

enum SubmissionMutation {
    Recover(Box<SessionEventKind>),
    Observe(
        bcode_session_models::SubmissionId,
        bcode_session_models::SubmissionContextIssue,
    ),
    Accept(Box<bcode_session_models::PromptSubmission>),
    Activate(bcode_session_models::SubmissionId),
    Cancel(bcode_session_models::SubmissionId),
}

/// A change to a session's held native input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeInputQueueChange {
    /// Hold this input.
    Queue(bcode_session_models::external_harness::QueuedNativeInput),
    /// Hold the input with this submission identity under new identities, in its place.
    Renew {
        submission_id: String,
        new_submission_id: String,
        new_attempt_id: String,
    },
    /// Hold `input` instead of the input with this submission identity, in its place.
    ///
    /// When that one is not held any more, nothing changes. When history has a delivery of it that
    /// was not refused as busy, the agent has it or may have it: it is not held any more, and
    /// `input` is not held either.
    Replace {
        submission_id: String,
        input: bcode_session_models::external_harness::QueuedNativeInput,
    },
    /// Stop holding the input with this submission identity.
    Remove(String),
    /// Settle the input with this submission identity by the delivery that history has of it:
    /// one that the native agent refused as busy stays in its place under the new identities, as
    /// for [`Self::Renew`], and any other is not held any more. Without a delivery nothing changes.
    SettleRecorded {
        submission_id: String,
        new_submission_id: String,
        new_attempt_id: String,
    },
    /// Change nothing; report what is held.
    List,
}

/// State version that must still match before appending events.
pub enum AppendGuard {
    Generation(u64),
    ModelRevision(u64),
}

enum SessionCommand {
    ModelRevision(oneshot::Sender<Result<u64, SessionError>>),
    CompleteInteractionContinuation {
        interaction: Box<bcode_session_models::DurableInteractionOperation>,
        settlement: bcode_session_models::TurnContinuationSettlement,
        guard: Arc<dyn crate::DurableInteractionCommitGuard>,
        timestamp: u64,
        mutations: broadcast::Sender<crate::SessionMutationCommitted>,
        reply: oneshot::Sender<
            Result<bcode_session_models::InteractionContinuationReceipt, SessionError>,
        >,
    },
    CommitTurnContinuation {
        operation: Box<bcode_session_models::TurnContinuationOperation>,
        guard: Arc<dyn crate::DurableInteractionCommitGuard>,
        timestamp: u64,
        mutations: broadcast::Sender<crate::SessionMutationCommitted>,
        reply: oneshot::Sender<Result<bcode_session_models::TurnContinuationReceipt, SessionError>>,
    },
    ReadTurnContinuation {
        key: bcode_session_models::TurnContinuationKey,
        revision: u64,
        reply: oneshot::Sender<Result<bcode_session_models::TurnContinuationRecord, SessionError>>,
    },
    TurnContinuationOperation {
        key: bcode_session_models::TurnContinuationKey,
        operation_id: String,
        reply: oneshot::Sender<
            Result<Option<bcode_session_models::TurnContinuationOperationRecord>, SessionError>,
        >,
    },
    DurableInteractionSource {
        invocation_id: String,
        exchange_id: String,
        reply: oneshot::Sender<Result<crate::DurableInteractionFacts, SessionError>>,
    },
    DurableInteractionExchangeFacts {
        invocation_sequence: u64,
        exchange_id: String,
        reply: oneshot::Sender<Result<crate::DurableInteractionFacts, SessionError>>,
    },
    DurableInteractionFacts {
        invocation_sequence: u64,
        exchange_sequence: u64,
        reply: oneshot::Sender<Result<crate::DurableInteractionFacts, SessionError>>,
    },
    DurableInteractionOperation {
        key: bcode_session_models::DurableInteractionKey,
        operation_id: String,
        reply:
            oneshot::Sender<Result<Option<crate::DurableInteractionOperationRecord>, SessionError>>,
    },
    CommitDurableInteraction {
        operation: bcode_session_models::DurableInteractionOperation,
        guard: Arc<dyn crate::DurableInteractionCommitGuard>,
        activity_timestamp_ms: u64,
        mutations: broadcast::Sender<crate::SessionMutationCommitted>,
        reply:
            oneshot::Sender<Result<bcode_session_models::DurableInteractionReceipt, SessionError>>,
    },
    DurableInteraction {
        key: bcode_session_models::DurableInteractionKey,
        reply: oneshot::Sender<
            Result<Option<bcode_session_models::DurableInteractionRecord>, SessionError>,
        >,
    },
    DurableInteractionForInvocation {
        invocation_id: String,
        reply: oneshot::Sender<
            Result<Option<bcode_session_models::DurableInteractionRecord>, SessionError>,
        >,
    },
    DurableInteractionPage {
        query: bcode_session_models::DurableInteractionQuery,
        reply: oneshot::Sender<Result<bcode_session_models::DurableInteractionPage, SessionError>>,
    },
    SubmissionQueueStatus {
        reply: oneshot::Sender<Result<bcode_session_models::SubmissionQueueStatus, SessionError>>,
    },
    SubmissionRecoveryRetry {
        kind: Box<SessionEventKind>,
        reply: oneshot::Sender<
            Result<Option<bcode_session_models::SubmissionRecoveryResult>, SessionError>,
        >,
    },
    MilestoneContext {
        max_bytes: usize,
        max_turns: usize,
        reply: oneshot::Sender<Result<bcode_session_models::SessionMilestoneContext, SessionError>>,
    },
    MilestoneEvaluationStatus {
        evaluation_id: String,
        reply: oneshot::Sender<
            Result<Option<bcode_session_models::SessionMilestoneEvaluationStatus>, SessionError>,
        >,
    },
    MilestoneEvaluationCheckpoint {
        reply: oneshot::Sender<
            Result<Option<bcode_session_models::SessionMilestoneEvaluationStatus>, SessionError>,
        >,
    },
    RequestMilestoneEvaluation {
        request: bcode_session_models::SessionMilestoneEvaluationRequest,
        reply: oneshot::Sender<Result<bool, SessionError>>,
    },
    PublishMilestone {
        request: bcode_session_models::SessionMilestonePublicationRequest,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    CompleteMilestoneEvaluation {
        completion: bcode_session_models::SessionMilestoneEvaluationCompletion,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    Milestones {
        query: bcode_session_models::SessionMilestoneQuery,
        reply: oneshot::Sender<Result<bcode_session_models::SessionMilestonePage, SessionError>>,
    },
    PendingSubmissionsForTurn {
        turn_id: bcode_session_models::TurnId,
        after: Option<u64>,
        limit: usize,
        reply: oneshot::Sender<Result<Vec<bcode_session_models::SubmissionRecord>, SessionError>>,
    },
    AdmitQueuedTurn {
        client_id: ClientId,
        text: String,
        admission: Box<bcode_session_models::TurnAdmissionMetadata>,
        descriptor: Option<Box<bcode_session_models::SubmissionExecutionDescriptor>>,
        timestamp_ms: u64,
        reply: oneshot::Sender<Result<TurnAdmissionResult, SessionError>>,
    },
    StartedWorkSubmissions {
        reply: oneshot::Sender<Result<Vec<bcode_session_models::SubmissionRecord>, SessionError>>,
    },
    SubmissionMutation {
        mutation: SubmissionMutation,
        timestamp_ms: u64,
        reply: oneshot::Sender<
            Result<(bcode_session_models::SubmissionRecord, Option<SessionEvent>), SessionError>,
        >,
    },
    SubmissionLookup {
        id: bcode_session_models::SubmissionId,
        reply:
            oneshot::Sender<Result<Option<bcode_session_models::SubmissionRecord>, SessionError>>,
    },
    ResolvedSubmissions {
        before: Option<u64>,
        limit: usize,
        reply: oneshot::Sender<Result<Vec<bcode_session_models::SubmissionRecord>, SessionError>>,
    },
    PendingSubmissions {
        after: Option<u64>,
        limit: usize,
        reply: oneshot::Sender<Result<Vec<bcode_session_models::SubmissionRecord>, SessionError>>,
    },
    UsagePage {
        query: bcode_session_models::SessionUsageQuery,
        reply: oneshot::Sender<Result<bcode_session_models::SessionUsagePage, SessionError>>,
    },
    GlanceProjection {
        reply: oneshot::Sender<Result<bcode_session_models::SessionGlanceProjection, SessionError>>,
    },
    TurnReceipt {
        producer: String,
        idempotency_key: String,
        reply: oneshot::Sender<Result<Option<bcode_session_models::TurnReceipt>, SessionError>>,
    },
    RenormalizeUsage {
        range: bcode_session_models::SessionCostRange,
        normalize: UsageNormalizer,
        reply:
            oneshot::Sender<Result<(u64, bcode_session_models::SessionUsageSummary), SessionError>>,
    },
    RepriceUsage {
        range: bcode_session_models::SessionCostRange,
        price: UsagePricer,
        reply:
            oneshot::Sender<Result<(u64, bcode_session_models::SessionUsageSummary), SessionError>>,
    },
    AppendUsage {
        kind: SessionEventKind,
        cost: bcode_session_models::SessionCostEstimate,
        original: Option<bcode_session_models::OriginalUsage>,
        activity_timestamp_ms: u64,
        reply: oneshot::Sender<Result<SessionEvent, SessionError>>,
    },
    ResolvePermissionBatch {
        permission_ids: Vec<String>,
        approved: bool,
        activity_timestamp_ms: u64,
        reply: oneshot::Sender<Result<Vec<SessionEvent>, SessionError>>,
    },
    AppendEvents {
        events: Vec<(SessionEventKind, Option<SessionEventProvenance>)>,
        activity_timestamp_ms: u64,
        reply: oneshot::Sender<Result<Vec<SessionEvent>, SessionError>>,
    },
    AppendEvent {
        kind: SessionEventKind,
        provenance: Option<SessionEventProvenance>,
        activity_timestamp_ms: u64,
        reply: oneshot::Sender<Result<SessionEvent, SessionError>>,
    },
    RecordChildTransition {
        child: SessionId,
        title: Option<String>,
        published: bool,
        activity_timestamp_ms: u64,
        mutations: broadcast::Sender<crate::SessionMutationCommitted>,
        reply: oneshot::Sender<Result<Option<SessionEvent>, SessionError>>,
    },
    GuardedAppend {
        kind: SessionEventKind,
        guard: AppendGuard,
        activity_timestamp_ms: u64,
        reply: oneshot::Sender<Result<SessionEvent, SessionError>>,
    },
    AppendToolInvocationResult {
        record: bcode_session_models::ToolInvocationResultRecord,
        activity_timestamp_ms: u64,
        reply: oneshot::Sender<Result<SessionEvent, SessionError>>,
    },
    AppendUserMessage {
        client_id: ClientId,
        text: String,
        admission: bcode_session_models::TurnAdmissionMetadata,
        activity_timestamp_ms: u64,
        reply: oneshot::Sender<Result<TurnAdmissionResult, SessionError>>,
    },
    Attach {
        client_id: ClientId,
        mode: AttachMode,
        queued_at: Instant,
        reply: oneshot::Sender<Result<SessionAttachment, SessionError>>,
    },
    SubscribeEvents(oneshot::Sender<Result<SessionEventReceivers, SessionError>>),
    SubscribeEventsBounded {
        limits: bcode_session_models::SessionObservationSourceLimits,
        reply: oneshot::Sender<Result<crate::BoundedSessionEventSubscription, SessionError>>,
    },
    Detach {
        client_id: ClientId,
        reply: oneshot::Sender<Result<bool, SessionError>>,
    },
    ObservedChildPage {
        after: Option<SessionId>,
        limit: usize,
        reply: oneshot::Sender<Result<(Vec<SessionId>, bool), SessionError>>,
    },
    ObservedChildReceipt {
        child: SessionId,
        reply: oneshot::Sender<Result<Option<bool>, SessionError>>,
    },
    ObservedSummary(oneshot::Sender<Result<(SessionSummary, Vec<SessionEvent>), SessionError>>),
    Summary(oneshot::Sender<SessionSummary>),
    WorkingDirectory(oneshot::Sender<PathBuf>),
    SetComposerDraft {
        text: String,
        updated_at_ms: u64,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    ComposerDraft(oneshot::Sender<Result<Option<String>, SessionError>>),
    NativeInputQueue {
        change: NativeInputQueueChange,
        reply: oneshot::Sender<
            Result<Vec<bcode_session_models::external_harness::QueuedNativeInput>, SessionError>,
        >,
    },
    ValidateWriteReadiness(oneshot::Sender<Result<(), SessionError>>),
    ReloadStateAndValidateWriteReadiness(oneshot::Sender<Result<(), SessionError>>),
    Health {
        root: PathBuf,
        reply: oneshot::Sender<Result<super::SessionHealth, SessionError>>,
    },
    History(oneshot::Sender<Result<Vec<SessionEvent>, SessionError>>),
    InitialProjectionHistory {
        request: ProjectionWindowRequest,
        budget: crate::persisted::EventDecodeBudget,
        reply: oneshot::Sender<
            Result<crate::ProjectionHistoryPage, crate::InitialObservationPageError>,
        >,
    },
    HistoryPageWithDecodeBudget {
        query: SessionHistoryQuery,
        budget: crate::persisted::EventDecodeBudget,
        reply: oneshot::Sender<
            Result<
                (SessionHistoryPage, crate::persisted::EventDecodeBudget),
                crate::InitialObservationPageError,
            >,
        >,
    },
    HistoryPage {
        query: SessionHistoryQuery,
        /// The task-local scope of the caller does not reach the actor, so the command carries it.
        fail_fast: bool,
        reply: oneshot::Sender<Result<SessionHistoryPage, SessionError>>,
    },
    HistoryAround {
        query: SessionHistoryAroundQuery,
        reply: oneshot::Sender<Result<SessionHistoryWindow, SessionError>>,
    },
    CommitCompactionCheckpoint {
        request: crate::CompactionCheckpointCommit,
        timestamp_ms: u64,
        reply: oneshot::Sender<Result<SessionEvent, SessionError>>,
    },
    RestartCompactionCheckpoint {
        request: crate::CompactionCheckpointRestart,
        timestamp_ms: u64,
        reply: oneshot::Sender<Result<SessionEvent, SessionError>>,
    },
    HarnessSubmissionEvidence {
        submission_id: String,
        attempt_id: String,
        reply: oneshot::Sender<
            Result<
                Option<(
                    bcode_session_models::ExternalHarnessOwner,
                    bcode_harness_models::HarnessObservationPage,
                )>,
                SessionError,
            >,
        >,
    },
    HarnessSubmissionAcceptance {
        submission_id: String,
        attempt_id: String,
        reply:
            oneshot::Sender<Result<Option<bcode_harness_models::HarnessObservation>, SessionError>>,
    },
    HarnessRetainedRequest {
        request: Box<bcode_session_models::ExternalHarnessRequest>,
        reply: oneshot::Sender<
            Result<Option<bcode_session_models::ExternalHarnessClaim>, SessionError>,
        >,
    },
    HarnessSnapshot(
        oneshot::Sender<Result<Option<bcode_session_models::ExternalHarnessState>, SessionError>>,
    ),
    HarnessHistory {
        after: Option<String>,
        limit: u16,
        reply: oneshot::Sender<Result<bcode_harness_models::HarnessObservationPage, SessionError>>,
    },
    ManagedTool {
        owner: bcode_session_models::ExternalHarnessOwner,
        action: managed_tool::Action,
        timestamp: u64,
        reply: oneshot::Sender<Result<managed_tool::Reply, SessionError>>,
    },
    HarnessOperation {
        owner: bcode_session_models::ExternalHarnessOwner,
        action: harness::HarnessAction,
        timestamp: u64,
        reply: oneshot::Sender<Result<harness::HarnessResult, SessionError>>,
    },
    ExternalBackendPage {
        query: bcode_session_models::external_backend::ExternalBackendQuery,
        reply: oneshot::Sender<
            Result<bcode_session_models::external_backend::ExternalBackendPage, SessionError>,
        >,
    },
    ExternalBackendBinding {
        reply: oneshot::Sender<Result<Option<SessionEvent>, SessionError>>,
    },
    CompactionCheckpoint {
        key: String,
        reply: oneshot::Sender<Result<Option<SessionEvent>, SessionError>>,
    },
    TurnEvidence {
        turn_id: String,
        reply: oneshot::Sender<Result<Vec<SessionEvent>, SessionError>>,
    },
    CompactionInspectionPage {
        query: bcode_session_models::SessionCompactionInspectionQuery,
        reply: oneshot::Sender<
            Result<bcode_session_models::SessionCompactionInspectionPage, SessionError>,
        >,
    },
    InspectionPage {
        query: SessionInspectionQuery,
        reply: oneshot::Sender<Result<SessionInspectionPage, SessionError>>,
    },
    ProjectionWindowFromIndex {
        request: ProjectionWindowRequest,
        reply: oneshot::Sender<Result<ProjectionWindow, SessionError>>,
    },
    EventsRange {
        start_sequence: u64,
        end_sequence: u64,
        max_events: usize,
        reply: oneshot::Sender<Result<Vec<SessionEvent>, SessionError>>,
    },
    LatestEventOfType {
        event_type: &'static str,
        reply: oneshot::Sender<Result<Option<SessionEvent>, SessionError>>,
    },
    InputHistory(oneshot::Sender<Result<Vec<SessionInputHistoryEntry>, SessionError>>),
    InputHistoryBefore {
        before: u64,
        reply: oneshot::Sender<Result<SessionInputHistoryPage, SessionError>>,
    },
    InputHistoryPage {
        before_sequence: Option<u64>,
        limit: usize,
        reply: oneshot::Sender<Result<Vec<SessionInputHistoryEntry>, SessionError>>,
    },
    CurrentContextEpoch(oneshot::Sender<Result<u64, SessionError>>),
    CurrentRequestContextOccupancy(
        oneshot::Sender<
            Result<Option<bcode_session_models::RequestContextOccupancy>, SessionError>,
        >,
    ),
    ActivatedConversationSnapshot(
        oneshot::Sender<Result<bcode_session_models::ActivatedConversationSnapshot, SessionError>>,
    ),
    ModelContextEvents(oneshot::Sender<Result<Vec<SessionEvent>, SessionError>>),
    InterruptedRecoveryWork(oneshot::Sender<Result<crate::InterruptedRecoveryWork, SessionError>>),
    ActiveToolRuns(oneshot::Sender<Result<Vec<crate::db::ToolRun>, SessionError>>),
    RuntimeWorkByIds {
        ids: Vec<WorkId>,
        max_bytes: usize,
        reply: oneshot::Sender<Result<Vec<crate::db::RuntimeWorkProjection>, SessionError>>,
    },
    RuntimeWorkHistory {
        limit: usize,
        reply: oneshot::Sender<Result<Vec<crate::db::RuntimeWorkProjection>, SessionError>>,
    },
    PluginStatusNoteEvents {
        plugin_id: String,
        note_id: String,
        reply: oneshot::Sender<Result<Vec<SessionEvent>, SessionError>>,
    },
    FinalizedArtifactReference {
        artifact_id: String,
        reference_key: String,
        reply: oneshot::Sender<Result<Option<crate::db::FinalizedArtifactReference>, SessionError>>,
    },
    ActiveRuntimeWork {
        reply: oneshot::Sender<Result<Vec<crate::db::RuntimeWorkProjection>, SessionError>>,
        queued: bcode_metrics::startup::Phase,
        fail_fast: bool,
    },
    CurrentRuntimeSelection(oneshot::Sender<crate::SessionRuntimeSelection>),
    ActiveSkills(oneshot::Sender<Result<BTreeMap<bcode_skill_models::SkillId, u64>, SessionError>>),
    LastModelChoice(oneshot::Sender<Result<Option<SessionEvent>, SessionError>>),
    CurrentModelSelection(oneshot::Sender<(Option<String>, Option<String>)>),
    CurrentReasoningSelection(oneshot::Sender<(Option<String>, Option<String>)>),
    RememberedReasoningForModel {
        scope: bcode_session_models::ModelScopeKey,
        reply: oneshot::Sender<Option<crate::state::RememberedReasoning>>,
    },
    CurrentAgentSelection(oneshot::Sender<Option<String>>),
    SaveCurrentAgent(oneshot::Sender<Result<(), SessionError>>),
    SetCurrentAgent {
        agent_id: String,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    PublishLive {
        event: SessionLiveEventKind,
        reply: oneshot::Sender<Option<SessionLiveEvent>>,
    },
    ReleaseIdleResources(oneshot::Sender<bool>),
    ReleaseDatabaseResources(oneshot::Sender<bool>),
    AcquireOwnership {
        kind: SessionOwnershipKind,
        reply: oneshot::Sender<Result<SessionOwnershipGuard, SessionError>>,
    },
    OwnershipSnapshot(oneshot::Sender<SessionOwnershipSnapshot>),
    ReleaseOwnershipIfQuiescent(oneshot::Sender<SessionOwnershipRelease>),
    AdoptLease {
        lease: Arc<SessionLeaseGuard>,
        reply: oneshot::Sender<()>,
    },
    Shutdown(oneshot::Sender<()>),
}

/// Let an imported compaction summarize everything before it.
///
/// Source ordinals are not canonical sequences: creation and import events precede the imported
/// history and must be accounted for.
const fn rebase_imported_compaction(kind: &mut SessionEventKind, sequence: u64) {
    if let SessionEventKind::ContextCompacted {
        compacted_through_sequence,
        ..
    } = kind
    {
        *compacted_through_sequence = sequence.saturating_sub(1);
    }
}

struct SessionActor {
    state: SessionState,
    store: Option<SessionStoreExecutor>,
    // Drop the database handle before the lease record so process-level file locks are always
    // relinquished before ownership metadata disappears.
    db: Option<SessionDb>,
    /// Whether the cached handle was opened for writing, with its storage brought up to the
    /// schema steps and extension projections this build maintains. An owned read caches a
    /// plain handle, which the next write upgrades before using.
    db_write_ready: bool,
    /// The connection stayed open after a close that failed. It must not be closed again.
    db_close_failed: bool,
    lease: Option<Arc<SessionLeaseGuard>>,
    ownership_guards: BTreeMap<SessionOwnershipKind, u64>,
    /// Summary identity of the most recent successfully written `manifest.json`.
    ///
    /// The manifest is a disposable display cache; tracking what it currently contains lets the
    /// append path skip rewriting it when a durable event did not change any manifest field.
    last_manifest_summary: Option<ManifestSummaryIdentity>,
    // Only storage-free sessions retain their canonical request contributions here.
    memory_usage_timestamps: BTreeMap<String, u64>,
    pending_original_usage: Option<bcode_session_models::OriginalUsage>,
    memory_canonical_usage: BTreeMap<String, bcode_session_models::SessionTokenUsage>,
    memory_original_usage: BTreeMap<String, bcode_session_models::OriginalUsage>,
    pending_usage_cost: Option<bcode_session_models::SessionCostEstimate>,
    memory_submissions:
        BTreeMap<bcode_session_models::SubmissionId, bcode_session_models::SubmissionRecord>,
    memory_pending_by_turn:
        BTreeMap<bcode_session_models::TurnId, BTreeMap<u64, bcode_session_models::SubmissionId>>,
    memory_queue_visible: BTreeMap<u64, bcode_session_models::SubmissionId>,
    memory_queue_by_turn: BTreeMap<bcode_session_models::TurnId, std::collections::BTreeSet<u64>>,
    memory_recovery_operations:
        BTreeMap<String, (SessionEventKind, bcode_session_models::SubmissionRecord)>,
    memory_pending_submissions: BTreeMap<u64, bcode_session_models::SubmissionId>,
    /// Work started and not over, by acceptance.
    memory_started_work: BTreeMap<u64, bcode_session_models::SubmissionId>,
    memory_running_turns: std::collections::BTreeSet<String>,
    memory_usage: bcode_session_models::SessionUsageSummary,
    memory_usage_requests: BTreeMap<String, bcode_session_models::SessionTokenUsage>,
    commands: mpsc::Receiver<SessionCommand>,
    ownership_releases: mpsc::UnboundedSender<OwnershipRelease>,
    ownership_release_receiver: mpsc::UnboundedReceiver<OwnershipRelease>,
    snapshot: Arc<RwLock<SessionSnapshot>>,
    activity_notifications: Arc<RwLock<Option<tokio::sync::broadcast::Sender<SessionId>>>>,
}

/// The event that records a lifecycle change of a submission.
///
/// Builds that do not know queued work must not take its lifecycle for a prompt's, so that of a
/// submission that carries work has an event of its own.
fn recorded_submission_event(kind: SessionEventKind, has_work: bool) -> Option<SessionEventKind> {
    if !has_work {
        return Some(kind);
    }
    let (submission_id, change) =
        bcode_session_models::WorkSubmissionChange::from_submission_event(kind)?;
    Some(SessionEventKind::WorkSubmissionChanged {
        submission_id,
        change: Box::new(change),
    })
}

impl SessionActor {
    async fn run(mut self) {
        let context = MetricsContext::new().with_session_id(&self.state.summary.id);
        loop {
            let idle_timer_needed = self.db.is_some()
                || (self.lease.is_some()
                    && self.state.clients.is_empty()
                    && !self.has_ownership_guards());
            let command = if idle_timer_needed {
                tokio::select! {
                    release = self.ownership_release_receiver.recv() => {
                        if let Some(release) = release {
                            self.release_ownership(release.kind, release.lease).await;
                        }
                        continue;
                    }
                    result = tokio::time::timeout(
                        SESSION_DATABASE_IDLE_TIMEOUT,
                        self.commands.recv(),
                    ) => {
                        if let Ok(command) = result {
                            command
                        } else {
                            if self.state.clients.is_empty() && !self.has_ownership_guards() {
                                if self.release_idle_resources().await {
                                    tracing::debug!(
                                        session_id = %self.state.summary.id,
                                        "released idle session ownership and database handle"
                                    );
                                }
                            } else if self.release_database_resources().await
                                == DatabaseRelease::Released
                            {
                                tracing::debug!(
                                    session_id = %self.state.summary.id,
                                    "released idle session database handle"
                                );
                            }
                            continue;
                        }
                    }
                }
            } else {
                tokio::select! {
                    release = self.ownership_release_receiver.recv() => {
                        if let Some(release) = release {
                            self.release_ownership(release.kind, release.lease).await;
                        }
                        continue;
                    }
                    command = self.commands.recv() => command,
                }
            };
            let Some(command) = command else {
                break;
            };
            let should_shutdown = Box::pin(bcode_metrics::scope_metrics_context(
                context.clone(),
                self.handle_command(command),
            ))
            .await;
            if should_shutdown {
                break;
            }
        }
        // Drop what callers still send, so that they hear that the session is gone. Dropping the
        // receiver is not enough: it does not wait for a sender that holds a slot and has not
        // filled it yet. That command would stay in the channel with its reply sender, and its
        // caller would wait for ever, because the caller's own handle keeps the channel alive.
        self.commands.close();
        while self.commands.recv().await.is_some() {}
        // Explicitly close and drop the database handle before relinquishing the runtime lease so
        // an evicted or shut-down actor never leaves a database lock or lease behind.
        let _ = self.release_database_resources().await;
        drop(self.db.take());
        drop(self.lease.take());
        self.refresh_snapshot();
    }

    async fn handle_usage_command(&mut self, command: SessionCommand) -> Option<SessionCommand> {
        match command {
            SessionCommand::RenormalizeUsage {
                range,
                normalize,
                reply,
            } => {
                let _ = reply.send(self.renormalize_usage(range, normalize).await);
            }
            SessionCommand::RepriceUsage {
                range,
                price,
                reply,
            } => {
                let _ = reply.send(self.reprice_usage(range, &*price).await);
            }
            SessionCommand::AppendUsage {
                kind,
                cost,
                original,
                activity_timestamp_ms,
                reply,
            } => {
                self.pending_original_usage = original;
                self.pending_usage_cost = Some(cost);
                let result = self.append_event(kind, None, activity_timestamp_ms).await;
                self.pending_usage_cost = None;
                self.pending_original_usage = None;
                let _ = reply.send(result);
            }
            command => return Some(command),
        }
        None
    }

    async fn handle_durable_interaction_command(
        &mut self,
        command: SessionCommand,
    ) -> Option<SessionCommand> {
        match command {
            SessionCommand::CommitDurableInteraction {
                operation,
                guard,
                activity_timestamp_ms,
                mutations,
                reply,
            } => {
                let _ = reply.send(
                    self.commit_durable_interaction(
                        operation,
                        activity_timestamp_ms,
                        &mutations,
                        guard.clone(),
                    )
                    .await,
                );
                drop(guard);
            }
            command => return Some(command),
        }
        None
    }

    async fn handle_command(&mut self, command: SessionCommand) -> bool {
        let Some(command) = self.handle_usage_command(command).await else {
            return false;
        };
        let Some(command) = self.handle_durable_interaction_command(command).await else {
            return false;
        };
        let Some(command) = Box::pin(self.handle_turn_continuation_command(command)).await else {
            return false;
        };
        match command {
            SessionCommand::AppendEvent {
                kind,
                provenance,
                activity_timestamp_ms,
                reply,
            } => {
                let _ = reply.send(
                    self.append_event(kind, provenance, activity_timestamp_ms)
                        .await,
                );
            }
            SessionCommand::RecordChildTransition {
                child,
                title,
                published,
                activity_timestamp_ms,
                mutations,
                reply,
            } => {
                let result = self
                    .record_child_transition(
                        child,
                        title,
                        published,
                        activity_timestamp_ms,
                        &mutations,
                    )
                    .await;
                let _ = reply.send(result);
            }
            SessionCommand::GuardedAppend {
                kind,
                guard,
                activity_timestamp_ms,
                reply,
            } => {
                let _ = reply.send(
                    self.append_event_checked(kind, None, activity_timestamp_ms, Some(guard))
                        .await,
                );
            }
            SessionCommand::AppendToolInvocationResult {
                record,
                activity_timestamp_ms,
                reply,
            } => {
                let _ = reply.send(
                    self.append_tool_invocation_result(record, activity_timestamp_ms)
                        .await,
                );
            }
            SessionCommand::AppendUserMessage {
                client_id,
                text,
                admission,
                activity_timestamp_ms,
                reply,
            } => {
                let _ = reply.send(
                    self.append_user_message(client_id, text, admission, activity_timestamp_ms)
                        .await,
                );
            }
            SessionCommand::Attach {
                client_id,
                mode,
                queued_at,
                reply,
            } => {
                self.handle_attach_reply(client_id, mode, queued_at, reply)
                    .await;
            }
            command @ (SessionCommand::SetComposerDraft { .. }
            | SessionCommand::NativeInputQueue { .. }) => {
                self.handle_composer_storage_command(command).await;
            }
            command => return Box::pin(self.handle_permission_command(command)).await,
        }
        false
    }

    async fn handle_permission_command(&mut self, command: SessionCommand) -> bool {
        match command {
            SessionCommand::ResolvePermissionBatch {
                permission_ids,
                approved,
                activity_timestamp_ms,
                reply,
            } => {
                let _ = reply.send(
                    self.append_permission_batch_resolved(
                        permission_ids,
                        approved,
                        activity_timestamp_ms,
                    )
                    .await,
                );
            }
            SessionCommand::AppendEvents {
                events,
                activity_timestamp_ms,
                reply,
            } => {
                let _ =
                    reply.send(Box::pin(self.append_events(events, activity_timestamp_ms)).await);
            }
            command => return Box::pin(self.handle_read_command(command)).await,
        }
        false
    }

    async fn handle_attach_reply(
        &mut self,
        client_id: ClientId,
        mode: AttachMode,
        queued_at: Instant,
        reply: oneshot::Sender<Result<SessionAttachment, SessionError>>,
    ) {
        let result = self.attach(client_id, mode, queued_at).await;
        if result.is_err() && self.state.clients.is_empty() && !self.has_ownership_guards() {
            let _ = self.release_idle_resources().await;
        }
        if let Err(undelivered) = reply.send(result)
            && undelivered.is_ok()
        {
            let _ = self.detach(client_id).await;
        }
    }

    // Decode before constructing async state: each command owns a separate boxed future,
    // rather than retaining every read operation in one oversized dispatch poll frame.
    #[allow(clippy::too_many_lines)]
    fn handle_read_command(
        &mut self,
        command: SessionCommand,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        match command {
            SessionCommand::DurableInteractionSource {
                invocation_id,
                exchange_id,
                reply,
            } => Box::pin(async move {
                let result = match self.existing_session_db().await {
                    Ok(Some(db)) => db
                        .durable_interaction_source(&invocation_id, &exchange_id)
                        .await
                        .map_err(SessionError::from),
                    Ok(None) => Err(SessionError::DbUnavailable(self.state.summary.id)),
                    Err(error) => Err(error),
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::DurableInteractionExchangeFacts {
                invocation_sequence,
                exchange_id,
                reply,
            } => Box::pin(async move {
                let result = match self.existing_session_db().await {
                    Ok(Some(db)) => db
                        .durable_interaction_exchange_facts(invocation_sequence, &exchange_id)
                        .await
                        .map_err(SessionError::from),
                    Ok(None) => Err(SessionError::DbUnavailable(self.state.summary.id)),
                    Err(error) => Err(error),
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::DurableInteractionFacts {
                invocation_sequence,
                exchange_sequence,
                reply,
            } => Box::pin(async move {
                let result = match self.existing_session_db().await {
                    Ok(Some(db)) => db
                        .durable_interaction_facts(invocation_sequence, exchange_sequence)
                        .await
                        .map_err(SessionError::from),
                    Ok(None) => Err(SessionError::DbUnavailable(self.state.summary.id)),
                    Err(error) => Err(error),
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::DurableInteractionOperation {
                key,
                operation_id,
                reply,
            } => Box::pin(async move {
                let result = match self.existing_session_db().await {
                    Ok(Some(db)) => db
                        .durable_interaction_operation(&key, &operation_id)
                        .await
                        .map_err(SessionError::from),
                    Ok(None) => Err(SessionError::DbUnavailable(self.state.summary.id)),
                    Err(error) => Err(error),
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::DurableInteraction { key, reply } => Box::pin(async move {
                let result = match self.existing_session_db().await {
                    Ok(Some(db)) => db
                        .durable_interaction(&key)
                        .await
                        .map_err(SessionError::from),
                    Ok(None) => Err(SessionError::DbUnavailable(self.state.summary.id)),
                    Err(error) => Err(error),
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::DurableInteractionForInvocation {
                invocation_id,
                reply,
            } => Box::pin(async move {
                let result = match self.existing_session_db().await {
                    Ok(Some(db)) => db
                        .durable_interaction_for_invocation(&invocation_id)
                        .await
                        .map_err(SessionError::from),
                    Ok(None) => Err(SessionError::DbUnavailable(self.state.summary.id)),
                    Err(error) => Err(error),
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::DurableInteractionPage { query, reply } => Box::pin(async move {
                let result = match self.existing_session_db().await {
                    Ok(Some(db)) => db
                        .durable_interaction_page(&query)
                        .await
                        .map_err(SessionError::from),
                    Ok(None) => Err(SessionError::DbUnavailable(self.state.summary.id)),
                    Err(error) => Err(error),
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::CompleteInteractionContinuation { .. }
            | SessionCommand::CommitTurnContinuation { .. }
            | SessionCommand::ReadTurnContinuation { .. }
            | SessionCommand::TurnContinuationOperation { .. }
            | SessionCommand::RenormalizeUsage { .. }
            | SessionCommand::CommitDurableInteraction { .. }
            | SessionCommand::RepriceUsage { .. }
            | SessionCommand::AppendUsage { .. }
            | SessionCommand::ResolvePermissionBatch { .. }
            | SessionCommand::AppendEvents { .. }
            | SessionCommand::AppendEvent { .. }
            | SessionCommand::RecordChildTransition { .. }
            | SessionCommand::GuardedAppend { .. }
            | SessionCommand::AppendToolInvocationResult { .. }
            | SessionCommand::AppendUserMessage { .. }
            | SessionCommand::Attach { .. }
            | SessionCommand::SetComposerDraft { .. }
            | SessionCommand::NativeInputQueue { .. } => {
                unreachable!("write commands are handled before read commands")
            }
            SessionCommand::AdmitQueuedTurn {
                client_id,
                text,
                admission,
                descriptor,
                timestamp_ms,
                reply,
            } => Box::pin(async move {
                let _ = reply.send(
                    self.admit_queued_turn(
                        client_id,
                        text,
                        *admission,
                        descriptor.map(|d| *d),
                        timestamp_ms,
                    )
                    .await,
                );
                false
            }),
            SessionCommand::SubmissionQueueStatus { reply } => Box::pin(async move {
                let result = self.submission_queue_status().await;
                let _ = reply.send(result);
                false
            }),
            SessionCommand::SubmissionRecoveryRetry { kind, reply } => Box::pin(async move {
                let result = self.check_recovery_retry(&kind).await;
                let _ = reply.send(result);
                false
            }),
            SessionCommand::SubmissionMutation {
                mutation,
                timestamp_ms,
                reply,
            } => Box::pin(async move {
                let _ = reply.send(self.mutate_submission(mutation, timestamp_ms).await);
                false
            }),
            SessionCommand::StartedWorkSubmissions { reply } => Box::pin(async move {
                let result = match self.existing_session_db().await {
                    Ok(Some(db)) => db.started_work_submissions().await.map_err(Into::into),
                    Ok(None) => Ok(self
                        .memory_started_work
                        .values()
                        .filter_map(|id| self.memory_submissions.get(id).cloned())
                        .collect()),
                    Err(error) => Err(error),
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::SubmissionLookup { id, reply } => Box::pin(async move {
                let result = match self.existing_session_db().await {
                    Ok(Some(db)) => db.submission(&id).await.map_err(Into::into),
                    Ok(None) => Ok(self.memory_submissions.get(&id).cloned()),
                    Err(error) => Err(error),
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::PendingSubmissionsForTurn {
                turn_id,
                after,
                limit,
                reply,
            } => Box::pin(async move {
                let result = match self.existing_session_db().await {
                    Ok(Some(db)) => db
                        .pending_submissions_for_turn(&turn_id, after, limit)
                        .await
                        .map_err(Into::into),
                    Ok(None) => {
                        let lower =
                            after.map_or(std::ops::Bound::Unbounded, std::ops::Bound::Excluded);
                        Ok(self.memory_pending_by_turn.get(&turn_id).map_or_else(
                            Vec::new,
                            |index| {
                                index
                                    .range((lower, std::ops::Bound::Unbounded))
                                    .take(limit.min(256))
                                    .filter_map(|(_, id)| self.memory_submissions.get(id).cloned())
                                    .collect()
                            },
                        ))
                    }
                    Err(error) => Err(error),
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::ResolvedSubmissions {
                before,
                limit,
                reply,
            } => Box::pin(async move {
                let result = match self.existing_session_db().await {
                    Ok(Some(db)) => db
                        .resolved_submissions(before, limit)
                        .await
                        .map_err(Into::into),
                    Ok(None) => {
                        let mut records = self
                            .memory_submissions
                            .values()
                            .filter(|record| {
                                record.status != bcode_session_models::SubmissionStatus::Pending
                                    && record.submission.work.is_none()
                                    && before.is_none_or(|before| {
                                        record.receipt.accepted_event_sequence < before
                                    })
                            })
                            .cloned()
                            .collect::<Vec<_>>();
                        records.sort_by_key(|record| {
                            std::cmp::Reverse(record.receipt.accepted_event_sequence)
                        });
                        records.truncate(limit.min(256));
                        Ok(records)
                    }
                    Err(error) => Err(error),
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::PendingSubmissions {
                after,
                limit,
                reply,
            } => Box::pin(async move {
                let result = match self.existing_session_db().await {
                    Ok(Some(db)) => db
                        .pending_submissions(after, limit)
                        .await
                        .map_err(Into::into),
                    Ok(None) => {
                        let lower =
                            after.map_or(std::ops::Bound::Unbounded, std::ops::Bound::Excluded);
                        Ok(self
                            .memory_pending_submissions
                            .range((lower, std::ops::Bound::Unbounded))
                            .take(limit.min(256))
                            .filter_map(|(_, id)| self.memory_submissions.get(id).cloned())
                            .collect())
                    }
                    Err(error) => Err(error),
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::TurnReceipt {
                producer,
                idempotency_key,
                reply,
            } => Box::pin(async move {
                let result = async {
                    if let Some(db) = self.existing_session_db().await? {
                        return Ok::<_, SessionError>(
                            db.turn_receipt(&producer, &idempotency_key).await?,
                        );
                    }
                    Ok(self
                        .state
                        .turn_receipts
                        .get(&(producer, idempotency_key))
                        .cloned())
                }
                .await;
                let _ = reply.send(result);
                false
            }),
            SessionCommand::SubscribeEventsBounded { limits, reply } => Box::pin(async move {
                let _ = reply.send(Ok(self.state.subscribe_bounded(limits)));
                false
            }),
            SessionCommand::SubscribeEvents(reply) => Box::pin(async move {
                let _ = reply.send(Ok(self.subscribe_events()));
                false
            }),
            SessionCommand::Detach { client_id, reply } => Box::pin(async move {
                let _ = reply.send(Ok(self.detach(client_id).await));
                false
            }),
            SessionCommand::ObservedChildPage {
                after,
                limit,
                reply,
            } => Box::pin(async move {
                let result = match self.existing_session_db().await {
                    Ok(Some(db)) => db.direct_child_page(after, limit).await.map_err(Into::into),
                    Ok(None) => Err(SessionError::NotFound(self.state.summary.id)),
                    Err(error) => Err(error),
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::ObservedChildReceipt { child, reply } => Box::pin(async move {
                let result = match self.existing_session_db().await {
                    Ok(Some(db)) => db
                        .child_publication_receipt(child)
                        .await
                        .map_err(Into::into),
                    Ok(None) => Err(SessionError::NotFound(self.state.summary.id)),
                    Err(error) => Err(error),
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::ObservedSummary(reply) => Box::pin(async move {
                let _ = reply.send(self.observed_summary().await);
                false
            }),
            SessionCommand::Summary(reply) => Box::pin(async move {
                let _ = reply.send(self.state.summary());
                false
            }),
            SessionCommand::WorkingDirectory(reply) => Box::pin(async move {
                let _ = reply.send(self.state.working_directory.clone());
                false
            }),
            SessionCommand::ComposerDraft(reply) => Box::pin(async move {
                let _ = reply.send(self.composer_draft().await);
                false
            }),
            SessionCommand::ValidateWriteReadiness(reply) => Box::pin(async move {
                let _ = reply.send(self.validate_write_readiness().await);
                false
            }),
            SessionCommand::ReloadStateAndValidateWriteReadiness(reply) => Box::pin(async move {
                let _ = reply.send(self.reload_state_and_validate_write_readiness().await);
                false
            }),
            SessionCommand::Health { root, reply } => Box::pin(async move {
                let _ = reply.send(self.health(&root).await);
                false
            }),
            SessionCommand::History(reply) => Box::pin(async move {
                let _ = reply.send(self.history().await);
                false
            }),
            SessionCommand::MilestoneContext {
                max_bytes,
                max_turns,
                reply,
            } => Box::pin(async move {
                let _ = reply.send(self.milestone_context(max_bytes, max_turns).await);
                false
            }),
            SessionCommand::MilestoneEvaluationStatus {
                evaluation_id,
                reply,
            } => Box::pin(async move {
                let _ = reply.send(self.milestone_evaluation_status(&evaluation_id).await);
                false
            }),
            SessionCommand::MilestoneEvaluationCheckpoint { reply } => Box::pin(async move {
                let _ = reply.send(self.milestone_evaluation_checkpoint().await);
                false
            }),
            SessionCommand::RequestMilestoneEvaluation { request, reply } => Box::pin(async move {
                let _ = reply.send(self.request_milestone_evaluation(request).await);
                false
            }),
            SessionCommand::PublishMilestone { request, reply } => Box::pin(async move {
                let _ = reply.send(self.publish_milestone(request).await);
                false
            }),
            SessionCommand::CompleteMilestoneEvaluation { completion, reply } => {
                Box::pin(async move {
                    let _ = reply.send(self.complete_milestone_evaluation(completion).await);
                    false
                })
            }
            SessionCommand::Milestones { query, reply } => Box::pin(async move {
                let _ = reply.send(self.milestones(query).await);
                false
            }),
            SessionCommand::InitialProjectionHistory {
                request,
                mut budget,
                reply,
            } => Box::pin(async move {
                let result = async {
                    let session_id = self.state.summary.id;
                    let limit = request
                        .limits
                        .max_events_scanned
                        .clamp(1, bcode_session_models::MAX_SESSION_HISTORY_READ_EVENTS);
                    let (direction, cursor) = match request.anchor {
                        ProjectionWindowAnchor::BeforeSequence(sequence) => (
                            SessionHistoryDirection::Backward,
                            Some(SessionHistoryCursor {
                                sequence: sequence.saturating_sub(1),
                            }),
                        ),
                        ProjectionWindowAnchor::AfterSequence(sequence) => (
                            SessionHistoryDirection::Forward,
                            Some(SessionHistoryCursor {
                                sequence: sequence.saturating_add(1),
                            }),
                        ),
                        ProjectionWindowAnchor::AroundSequence(sequence) => (
                            SessionHistoryDirection::Forward,
                            Some(SessionHistoryCursor {
                                sequence: sequence
                                    .saturating_sub(u64::try_from(limit / 2).unwrap_or(u64::MAX)),
                            }),
                        ),
                        ProjectionWindowAnchor::Latest => (SessionHistoryDirection::Backward, None),
                    };
                    let query = SessionHistoryQuery {
                        cursor,
                        limit,
                        direction,
                    };
                    // Complete the persisted branch before borrowing in-memory state.
                    if let Some(db) = self.existing_session_db().await? {
                        let first = db
                            .history_page_with_decode_budget(query, &mut budget)
                            .await?;
                        let window = if matches!(request.anchor, ProjectionWindowAnchor::Latest) {
                            let mut window = crate::projection::projection_window_from_events(
                                &first.events,
                                &request,
                            )
                            .ok_or(SessionError::UnsupportedProjectionWindow)?;
                            window.has_older = window.has_older || first.has_more;
                            window.has_newer = false;
                            window
                        } else {
                            crate::projection::projection_window_from_events_with_source_bounds(
                                &first.events,
                                db.first_event_sequence()
                                    .await
                                    .map_err(SessionError::from)?,
                                db.last_event_sequence().await.map_err(SessionError::from)?,
                                &request,
                            )
                            .ok_or(SessionError::UnsupportedProjectionWindow)?
                        };
                        let Some(range) = window.source_range else {
                            return Ok(crate::ProjectionHistoryPage {
                                session_id,
                                window,
                                events: Vec::new(),
                            });
                        };
                        let page = db
                            .history_page_with_decode_budget(
                                SessionHistoryQuery {
                                    cursor: Some(SessionHistoryCursor {
                                        sequence: range.start_sequence,
                                    }),
                                    limit: window.scanned_events.max(1),
                                    direction: SessionHistoryDirection::Forward,
                                },
                                &mut budget,
                            )
                            .await?;
                        let events = page
                            .events
                            .into_iter()
                            .take_while(|event| event.sequence <= range.end_sequence)
                            .collect::<Vec<_>>();
                        if !page.compatibility_issues.is_empty()
                            || events.first().map(|event| event.sequence)
                                != Some(range.start_sequence)
                            || events.last().map(|event| event.sequence) != Some(range.end_sequence)
                        {
                            return Err(SessionError::UnsupportedProjectionWindow.into());
                        }
                        return Ok(crate::ProjectionHistoryPage {
                            session_id,
                            window,
                            events,
                        });
                    }
                    let source_events = self
                        .state
                        .events
                        .as_ref()
                        .ok_or(SessionError::NotFound(session_id))?;
                    let first = history_page_from_events_with_decode_budget(
                        session_id,
                        source_events,
                        query,
                        &mut budget,
                    )?;
                    let window = if matches!(request.anchor, ProjectionWindowAnchor::Latest) {
                        let mut window = crate::projection::projection_window_from_events(
                            &first.events,
                            &request,
                        )
                        .ok_or(SessionError::UnsupportedProjectionWindow)?;
                        window.has_older = window.has_older || first.has_more;
                        window.has_newer = false;
                        window
                    } else {
                        let (first_sequence, last_sequence) = (
                            source_events.first().map(|event| event.sequence),
                            source_events.last().map(|event| event.sequence),
                        );
                        crate::projection::projection_window_from_events_with_source_bounds(
                            &first.events,
                            first_sequence,
                            last_sequence,
                            &request,
                        )
                        .ok_or(SessionError::UnsupportedProjectionWindow)?
                    };
                    let Some(range) = window.source_range else {
                        return Ok(crate::ProjectionHistoryPage {
                            session_id: self.state.summary.id,
                            window,
                            events: Vec::new(),
                        });
                    };
                    let query = SessionHistoryQuery {
                        cursor: Some(SessionHistoryCursor {
                            sequence: range.start_sequence,
                        }),
                        limit: window.scanned_events.max(1),
                        direction: SessionHistoryDirection::Forward,
                    };
                    let page = history_page_from_events_with_decode_budget(
                        session_id,
                        source_events,
                        query,
                        &mut budget,
                    )?;
                    let events = page
                        .events
                        .into_iter()
                        .take_while(|event| event.sequence <= range.end_sequence)
                        .collect::<Vec<_>>();
                    if !page.compatibility_issues.is_empty()
                        || events.first().map(|event| event.sequence) != Some(range.start_sequence)
                        || events.last().map(|event| event.sequence) != Some(range.end_sequence)
                    {
                        return Err(SessionError::UnsupportedProjectionWindow.into());
                    }
                    Ok(crate::ProjectionHistoryPage {
                        session_id: self.state.summary.id,
                        window,
                        events,
                    })
                }
                .await;
                let _ = reply.send(result);
                false
            }),
            SessionCommand::HistoryPageWithDecodeBudget {
                query,
                mut budget,
                reply,
            } => Box::pin(async move {
                let result = async {
                    let db = self.existing_session_db().await?;
                    if let Some(db) = db {
                        let page = db
                            .history_page_with_decode_budget(query, &mut budget)
                            .await?;
                        return Ok((page, budget));
                    }
                    let Some(events) = &self.state.events else {
                        return Err(SessionError::NotFound(self.state.summary.id).into());
                    };
                    let page = history_page_from_events_with_decode_budget(
                        self.state.summary.id,
                        events,
                        query,
                        &mut budget,
                    )?;
                    Ok((page, budget))
                }
                .await;
                let _ = reply.send(result);
                false
            }),
            SessionCommand::HistoryPage {
                query,
                fail_fast,
                reply,
            } => Box::pin(async move {
                let result = if fail_fast {
                    crate::db_connection::without_open_retries(self.history_page(query)).await
                } else {
                    self.history_page(query).await
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::HistoryAround { query, reply } => Box::pin(async move {
                let _ = reply.send(self.history_around(query).await);
                false
            }),
            SessionCommand::GlanceProjection { reply } => Box::pin(async move {
                let _ = reply.send(self.glance_projection().await);
                false
            }),
            SessionCommand::UsagePage { query, reply } => Box::pin(async move {
                let result = match self.existing_session_db().await {
                    Ok(Some(db)) => db.usage_page(&query).await.map_err(SessionError::from),
                    Ok(None) => Err(SessionError::EventSerialization(
                        "usage reporting requires a persisted accounting projection".into(),
                    )),
                    Err(error) => Err(error),
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::CommitCompactionCheckpoint {
                request,
                timestamp_ms,
                reply,
            } => Box::pin(async move {
                let result =
                    Box::pin(self.commit_compaction_checkpoint(request, timestamp_ms)).await;
                let _ = reply.send(result);
                false
            }),
            SessionCommand::RestartCompactionCheckpoint {
                request,
                timestamp_ms,
                reply,
            } => Box::pin(async move {
                let result =
                    Box::pin(self.restart_compaction_checkpoint(request, timestamp_ms)).await;
                let _ = reply.send(result);
                false
            }),
            SessionCommand::HarnessSubmissionEvidence {
                submission_id,
                attempt_id,
                reply,
            } => Box::pin(async move {
                let result = if let Some(db) = self.db.as_ref() {
                    db.external_harness_submission_evidence(&submission_id, &attempt_id)
                        .await
                        .map_err(Into::into)
                } else if let Some(store) = self.store.as_ref() {
                    let root = store.root_path();
                    if crate::db::session_db_path(&root, self.state.summary.id).exists() {
                        match SessionDb::open_existing_turso_in_root(self.state.summary.id, &root)
                            .await
                        {
                            Ok(db) => db
                                .external_harness_submission_evidence(&submission_id, &attempt_id)
                                .await
                                .map_err(Into::into),
                            Err(error) => Err(error.into()),
                        }
                    } else {
                        Ok(None)
                    }
                } else {
                    Ok(None)
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::HarnessSubmissionAcceptance {
                submission_id,
                attempt_id,
                reply,
            } => Box::pin(async move {
                let result = if let Some(db) = self.db.as_ref() {
                    db.external_harness_submission_acceptance(&submission_id, &attempt_id)
                        .await
                        .map_err(Into::into)
                } else if let Some(store) = self.store.as_ref() {
                    let root = store.root_path();
                    if crate::db::session_db_path(&root, self.state.summary.id).exists() {
                        match SessionDb::open_existing_turso_in_root(self.state.summary.id, &root)
                            .await
                        {
                            Ok(db) => db
                                .external_harness_submission_acceptance(&submission_id, &attempt_id)
                                .await
                                .map_err(Into::into),
                            Err(error) => Err(error.into()),
                        }
                    } else {
                        Ok(None)
                    }
                } else {
                    Ok(None)
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::HarnessRetainedRequest { request, reply } => Box::pin(async move {
                let result = if let Some(db) = self.db.as_ref() {
                    db.external_harness_retained_request(&request)
                        .await
                        .map_err(Into::into)
                } else if let Some(store) = self.store.as_ref() {
                    let root = store.root_path();
                    if crate::db::session_db_path(&root, self.state.summary.id).exists() {
                        match SessionDb::open_existing_turso_in_root(self.state.summary.id, &root)
                            .await
                        {
                            Ok(db) => db
                                .external_harness_retained_request(&request)
                                .await
                                .map_err(Into::into),
                            Err(error) => Err(error.into()),
                        }
                    } else {
                        Ok(None)
                    }
                } else {
                    Ok(None)
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::HarnessSnapshot(reply) => Box::pin(async move {
                // Observation does not reacquire a runtime lease. Reuse a live actor DB,
                // otherwise make a short-lived non-migrating open and retain no handle.
                let result = if let Some(db) = self.db.as_ref() {
                    db.external_harness_snapshot().await.map_err(Into::into)
                } else if let Some(store) = self.store.as_ref() {
                    let root = store.root_path();
                    if crate::db::session_db_path(&root, self.state.summary.id).exists() {
                        match SessionDb::open_existing_turso_in_root(self.state.summary.id, &root)
                            .await
                        {
                            Ok(db) => db.external_harness_snapshot().await.map_err(Into::into),
                            Err(error) => Err(error.into()),
                        }
                    } else {
                        Ok(None)
                    }
                } else {
                    Ok(None)
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::HarnessHistory {
                after,
                limit,
                reply,
            } => Box::pin(async move {
                let result = match self.existing_session_db().await {
                    Ok(Some(db)) => db.harness_history(after, limit).await.map_err(Into::into),
                    Ok(None) => Err(SessionError::DbUnavailable(self.state.summary.id)),
                    Err(error) => Err(error),
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::ManagedTool {
                owner,
                action,
                timestamp,
                reply,
            } => Box::pin(async move {
                let result = Box::pin(self.managed_tool_action(owner, action, timestamp)).await;
                let _ = reply.send(result);
                false
            }),
            SessionCommand::HarnessOperation {
                owner,
                action,
                timestamp,
                reply,
            } => Box::pin(async move {
                let result = Box::pin(self.harness_operation(owner, action, timestamp)).await;
                let _ = reply.send(result);
                false
            }),
            SessionCommand::ExternalBackendPage { query, reply } => Box::pin(async move {
                let result = match self.existing_session_db().await {
                    Ok(Some(db)) => db.external_backend_page(&query).await.map_err(Into::into),
                    Ok(None) => Err(SessionError::DbUnavailable(self.state.summary.id)),
                    Err(error) => Err(error),
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::ExternalBackendBinding { reply } => Box::pin(async move {
                let result = match self.existing_session_db().await {
                    Ok(Some(db)) => db.external_backend_binding().await.map_err(Into::into),
                    Ok(None) => Err(SessionError::DbUnavailable(self.state.summary.id)),
                    Err(error) => Err(error),
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::CompactionCheckpoint { key, reply } => Box::pin(async move {
                let in_memory = self.state.events.is_some();
                let result =
                    match bcode_session_models::CompactionSynthesisCheckpoint::validate_key(&key) {
                        Err(error) => Err(SessionError::EventSerialization(error)),
                        Ok(()) => match self.existing_session_db().await {
                            Ok(Some(db)) => {
                                db.compaction_checkpoint(&key).await.map_err(Into::into)
                            }
                            Ok(None) if in_memory => {
                                Ok(self.state.compaction_checkpoints.get(&key).cloned())
                            }
                            Ok(None) => Err(SessionError::DbUnavailable(self.state.summary.id)),
                            Err(error) => Err(error),
                        },
                    };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::TurnEvidence { turn_id, reply } => Box::pin(async move {
                let in_memory = self.state.events.is_some();
                let result = match self.existing_session_db().await {
                    Ok(Some(db)) => db.turn_evidence(&turn_id).await.map_err(Into::into),
                    Ok(None) if in_memory => Ok(self
                        .state
                        .turn_evidence
                        .get(&turn_id)
                        .cloned()
                        .unwrap_or_default()),
                    Ok(None) => Err(SessionError::DbUnavailable(self.state.summary.id)),
                    Err(error) => Err(error),
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::CompactionInspectionPage { query, reply } => Box::pin(async move {
                let in_memory = self.store.is_none();
                let result = match self.existing_session_db().await {
                    Ok(Some(db)) => db
                        .compaction_inspection_page(query)
                        .await
                        .map_err(SessionError::from),
                    Ok(None) if in_memory => self
                        .state
                        .events
                        .as_ref()
                        .ok_or(SessionError::DbUnavailable(self.state.summary.id))
                        .and_then(|events| {
                            crate::db::memory_compaction_inspection_page(
                                self.state.summary.id,
                                events,
                                query,
                            )
                            .map_err(SessionError::from)
                        }),
                    Ok(None) => Err(SessionError::DbUnavailable(self.state.summary.id)),
                    Err(error) => Err(error),
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::InspectionPage { query, reply } => Box::pin(async move {
                let _ = reply.send(self.inspection_page(query).await);
                false
            }),
            SessionCommand::ProjectionWindowFromIndex { request, reply } => Box::pin(async move {
                let _ = reply.send(self.projection_window(request).await);
                false
            }),
            SessionCommand::EventsRange {
                start_sequence,
                end_sequence,
                max_events,
                reply,
            } => Box::pin(async move {
                let _ = reply.send(
                    self.events_range(start_sequence, end_sequence, max_events)
                        .await,
                );
                false
            }),
            SessionCommand::LatestEventOfType { event_type, reply } => Box::pin(async move {
                let _ = reply.send(self.latest_event_of_type(event_type).await);
                false
            }),
            SessionCommand::InputHistory(reply) => Box::pin(async move {
                let _ = reply.send(self.input_history().await);
                false
            }),
            SessionCommand::InputHistoryPage {
                before_sequence,
                limit,
                reply,
            } => Box::pin(async move {
                let _ = reply.send(self.input_history_page(before_sequence, limit).await);
                false
            }),
            SessionCommand::InputHistoryBefore { before, reply } => Box::pin(async move {
                let page = self.input_history_window(Some(before), InputHistoryLimits::PAGE);
                let _ = reply.send(page.await);
                false
            }),
            SessionCommand::CurrentContextEpoch(reply) => Box::pin(async move {
                let result = if let Ok(Some(db)) = self.existing_session_db().await {
                    db.current_context_epoch().await.map_err(SessionError::from)
                } else {
                    Ok(self.state.context_epoch)
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::CurrentRequestContextOccupancy(reply) => Box::pin(async move {
                let _ = reply.send(self.current_context_occupancy().await);
                false
            }),
            SessionCommand::ActivatedConversationSnapshot(reply) => Box::pin(async move {
                let result = match self.existing_session_db().await {
                    Ok(Some(db)) => db
                        .activated_conversation_snapshot()
                        .await
                        .map_err(Into::into),
                    Ok(None) => self.model_context_events().await.map(|events| {
                        bcode_session_models::ActivatedConversationSnapshot {
                            through_sequence: self.state.next_sequence.saturating_sub(1),
                            events,
                        }
                    }),
                    Err(error) => Err(error),
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::ModelContextEvents(reply) => Box::pin(async move {
                let _ = reply.send(self.model_context_events().await);
                false
            }),
            SessionCommand::InterruptedRecoveryWork(reply) => Box::pin(async move {
                let result = self.interrupted_recovery_work().await;
                let _ = reply.send(result);
                false
            }),
            SessionCommand::ActiveToolRuns(reply) => Box::pin(async move {
                let _ = reply.send(self.active_tool_runs().await);
                false
            }),
            SessionCommand::RuntimeWorkByIds {
                ids,
                max_bytes,
                reply,
            } => Box::pin(async move {
                let _ = reply.send(self.runtime_work_by_ids(&ids, max_bytes).await);
                false
            }),
            SessionCommand::RuntimeWorkHistory { limit, reply } => Box::pin(async move {
                let result = async {
                    let Some(db) = self.existing_session_db().await? else {
                        return Err(SessionError::DbUnavailable(self.state.summary.id));
                    };
                    let expected_last_sequence = db.last_event_sequence().await?.unwrap_or(0);
                    let checkpoint = db
                        .materialized_projection_checkpoint(MaterializedProjection::RuntimeWork)
                        .await?;
                    if checkpoint.is_some_and(|checkpoint| checkpoint >= expected_last_sequence) {
                        return Ok(db.runtime_work_history(limit).await?);
                    }
                    Err(SessionError::ProjectionStale {
                        session_id: self.state.summary.id,
                        projection: "runtime_work",
                        checkpoint,
                        expected: expected_last_sequence,
                    })
                }
                .await;
                let _ = reply.send(result);
                false
            }),
            SessionCommand::PluginStatusNoteEvents {
                plugin_id,
                note_id,
                reply,
            } => Box::pin(async move {
                let result = async {
                    let Some(db) = self.existing_session_db().await? else {
                        return Err(SessionError::NotFound(self.state.summary.id));
                    };
                    Ok(db.plugin_status_note_events(&plugin_id, &note_id).await?)
                }
                .await;
                let _ = reply.send(result);
                false
            }),
            SessionCommand::FinalizedArtifactReference {
                artifact_id,
                reference_key,
                reply,
            } => Box::pin(async move {
                let result = async {
                    let Some(db) = self.existing_session_db().await? else {
                        return Err(SessionError::DbUnavailable(self.state.summary.id));
                    };
                    Ok(db
                        .finalized_artifact_reference(&artifact_id, &reference_key)
                        .await?)
                }
                .await;
                let _ = reply.send(result);
                false
            }),
            SessionCommand::ActiveRuntimeWork {
                reply,
                queued,
                fail_fast,
            } => Box::pin(async move {
                queued.finish();
                let result = if fail_fast {
                    crate::db_connection::without_open_retries(self.active_runtime_work()).await
                } else {
                    self.active_runtime_work().await
                };
                let _ = reply.send(result);
                false
            }),
            SessionCommand::ModelRevision(reply) => Box::pin(async move {
                let _ = reply.send(self.model_revision().await);
                false
            }),
            SessionCommand::CurrentRuntimeSelection(reply) => Box::pin(async move {
                let _ = reply.send(crate::SessionRuntimeSelection {
                    agent_id: self.state.current_agent.clone(),
                    provider_plugin_id: self.state.current_provider.clone(),
                    model_id: self.state.current_model.clone(),
                    model_selection_source: self.state.model_selection_source,
                    external_auth_binding: self.state.external_auth_binding.clone(),
                    account_reference: self.state.account_reference.clone(),
                    reasoning_effort: self.state.reasoning_effort.clone(),
                    reasoning_summary: self.state.reasoning_summary.clone(),
                });
                false
            }),
            SessionCommand::CurrentModelSelection(reply) => Box::pin(async move {
                let _ = reply.send((
                    self.state.current_provider.clone(),
                    self.state.current_model.clone(),
                ));
                false
            }),
            SessionCommand::CurrentReasoningSelection(reply) => Box::pin(async move {
                let _ = reply.send((
                    self.state.reasoning_effort.clone(),
                    self.state.reasoning_summary.clone(),
                ));
                false
            }),
            SessionCommand::RememberedReasoningForModel { scope, reply } => Box::pin(async move {
                let _ = reply.send(self.state.reasoning_by_model.get(&scope).cloned());
                false
            }),
            SessionCommand::CurrentAgentSelection(reply) => Box::pin(async move {
                let _ = reply.send(self.state.current_agent.clone());
                false
            }),
            SessionCommand::LastModelChoice(reply) => Box::pin(async move {
                let _ = reply.send(self.last_model_choice().await);
                false
            }),
            SessionCommand::ActiveSkills(reply) => Box::pin(async move {
                let _ = reply.send(self.active_skills().await);
                false
            }),
            SessionCommand::SaveCurrentAgent(reply) => Box::pin(async move {
                let _ = reply.send(self.save_current_agent().await);
                false
            }),
            SessionCommand::SetCurrentAgent { agent_id, reply } => Box::pin(async move {
                self.set_current_agent(agent_id);
                let _ = reply.send(Ok(()));
                false
            }),
            SessionCommand::PublishLive { event, reply } => Box::pin(async move {
                let _ = reply.send(self.publish_live_event(event));
                false
            }),
            SessionCommand::ReleaseIdleResources(reply) => Box::pin(async move {
                let _ = reply.send(self.release_idle_resources().await);
                false
            }),
            SessionCommand::ReleaseDatabaseResources(reply) => Box::pin(async move {
                let released = self.release_database_resources().await == DatabaseRelease::Released;
                let _ = reply.send(released);
                false
            }),
            SessionCommand::AcquireOwnership { kind, reply } => Box::pin(async move {
                let _ = reply.send(self.acquire_ownership(kind));
                false
            }),
            SessionCommand::OwnershipSnapshot(reply) => Box::pin(async move {
                let _ = reply.send(self.ownership_snapshot());
                false
            }),
            SessionCommand::ReleaseOwnershipIfQuiescent(reply) => Box::pin(async move {
                let _ = reply.send(self.release_ownership_if_quiescent().await);
                false
            }),
            SessionCommand::AdoptLease { lease, reply } => Box::pin(async move {
                self.lease = Some(lease);
                self.refresh_snapshot();
                if self.state.clients.is_empty() && !self.has_ownership_guards() {
                    let _ = self.release_idle_resources().await;
                }
                let _ = reply.send(());
                false
            }),
            SessionCommand::Shutdown(reply) => Box::pin(async move {
                let _ = reply.send(());
                true
            }),
        }
    }

    fn replace_persisted_state(&mut self, mut state: SessionState) {
        // Broadcast brokers and attached clients belong to the actor's lifetime, not to the
        // persisted snapshot. Replacing them would strand existing session forwarders on closed
        // receivers after an idle database reload.
        state.clients.clone_from(&self.state.clients);
        state.summary.client_count = state.clients.len();
        state.sender = self.state.sender.clone();
        state.live_events = self.state.live_events.clone();
        self.state = state;
        self.refresh_snapshot();
    }

    fn refresh_snapshot(&self) {
        let next = SessionSnapshot::from_state(&self.state, self.lease.is_some());
        let mut previous = self
            .snapshot
            .write()
            .expect("session snapshot lock poisoned");
        let mut previous_semantic = previous.clone();
        let mut next_semantic = next.clone();
        previous_semantic.summary.updated_at_ms = 0;
        next_semantic.summary.updated_at_ms = 0;
        let changed = previous_semantic != next_semantic;
        *previous = next;
        drop(previous);
        if changed
            && let Some(sender) = self
                .activity_notifications
                .read()
                .expect("activity notification lock")
                .as_ref()
        {
            let _ = sender.send(self.state.summary.id);
        }
    }

    async fn release_idle_resources(&mut self) -> bool {
        matches!(
            self.release_ownership_if_quiescent().await,
            SessionOwnershipRelease::Released
        )
    }

    async fn release_ownership_if_quiescent(&mut self) -> SessionOwnershipRelease {
        let mut snapshot = self.ownership_snapshot();
        if snapshot.is_quiescent()
            && let Err(error) = self.save_current_agent().await
        {
            // The next load would go on with another agent, which may be allowed more.
            tracing::warn!(
                target: "bcode_session::actor",
                session_id = %self.state.summary.id,
                %error,
                "kept a session loaded whose chosen agent could not be stored"
            );
            snapshot.database_handle_retained = true;
        }
        let outcome = if snapshot.is_quiescent() {
            match self.release_database_resources().await {
                // The connection could not be proven terminal. Report a blocker instead of
                // claiming release, so a retained handle is loud rather than invisible.
                DatabaseRelease::Retained => {
                    let mut blocked = snapshot.clone();
                    blocked.database_handle_retained = true;
                    SessionOwnershipRelease::Blocked(blocked)
                }
                released => {
                    let released_database = released == DatabaseRelease::Released;
                    let released_lease = self.lease.take().is_some();
                    if released_lease {
                        self.refresh_snapshot();
                    }
                    if released_database || released_lease {
                        SessionOwnershipRelease::Released
                    } else {
                        SessionOwnershipRelease::AlreadyUnowned
                    }
                }
            }
        } else {
            SessionOwnershipRelease::Blocked(snapshot)
        };
        self.record_ownership_release(&outcome);
        outcome
    }

    fn record_ownership_release(&self, outcome: &SessionOwnershipRelease) {
        let Some(metrics) = self.store.as_ref().map(SessionStoreExecutor::metrics) else {
            return;
        };
        let mut labels = bcode_metrics::MetricLabels::new();
        let outcome_label = match outcome {
            SessionOwnershipRelease::Released => "released",
            SessionOwnershipRelease::AlreadyUnowned => "already_unowned",
            SessionOwnershipRelease::Blocked(_) => "blocked",
        };
        labels.insert("outcome".to_owned(), outcome_label.to_owned());
        metrics.add_counter_with_labels("session.ownership.release_total", 1, labels);
        if let SessionOwnershipRelease::Blocked(snapshot) = outcome {
            if snapshot.attached_clients > 0 {
                let mut labels = bcode_metrics::MetricLabels::new();
                labels.insert("blocker".to_owned(), "attached_client".to_owned());
                metrics.add_counter_with_labels(
                    "session.ownership.release_blocked_total",
                    1,
                    labels,
                );
            }
            for kind in snapshot.guards.keys() {
                let mut labels = bcode_metrics::MetricLabels::new();
                labels.insert("blocker".to_owned(), kind.label().to_owned());
                metrics.add_counter_with_labels(
                    "session.ownership.release_blocked_total",
                    1,
                    labels,
                );
            }
            if snapshot.database_handle_retained {
                let mut labels = bcode_metrics::MetricLabels::new();
                labels.insert("blocker".to_owned(), "database_handle_retained".to_owned());
                metrics.add_counter_with_labels(
                    "session.ownership.release_blocked_total",
                    1,
                    labels,
                );
            }
        }
    }

    /// Close and drop the cached session database handle.
    ///
    /// Dropping the handle alone is not sufficient. `SessionDb` wraps a shared connection, so a
    /// surviving clone would keep the backend connection — and its process-level file locks —
    /// alive after the lease is gone, producing a lock with no owner record. Release therefore
    /// closes the connection through the backend lifecycle and then proves it is terminal.
    async fn release_database_resources(&mut self) -> DatabaseRelease {
        let Some(db) = self.db.take() else {
            return DatabaseRelease::AlreadyReleased;
        };
        // The database is going idle, so make the display cache converge on the final summary
        // even when recent appends deferred an activity-only manifest rewrite.
        self.flush_deferred_manifest().await;
        // A connection is closed once, also when an earlier release had to retain it.
        if !std::mem::take(&mut self.db_close_failed)
            && let Err(error) = db.close_connection().await
        {
            tracing::warn!(
                session_id = %self.state.summary.id,
                "failed to close session database on release: {error}"
            );
        }
        // A close can fail and still have ended the connection, and a successful one must still be
        // confirmed, so probing decides.
        if !matches!(db.is_closed().await, Ok(true)) {
            // After an incomplete checkpoint or a failed close, dropping the last handle ends the
            // connection. Closing it again could lose commits (see `db_close::close`). A surviving
            // clone would keep it open.
            if let Err(db) = db.drop_last_handle() {
                tracing::warn!(
                    session_id = %self.state.summary.id,
                    "session database connection is still shared after close; retaining ownership"
                );
                self.db = Some(db);
                self.db_close_failed = true;
                return DatabaseRelease::Retained;
            }
        }
        self.state.events = None;
        self.state.load_status = SessionLoadStatusKind::SummaryOnly;
        self.refresh_snapshot();
        DatabaseRelease::Released
    }

    fn ensure_ownership(&mut self) -> Result<(), SessionError> {
        if self.store.is_none() || self.lease.is_some() {
            return Ok(());
        }
        let store = self
            .store
            .as_ref()
            .ok_or(SessionError::NotFound(self.state.summary.id))?;
        let reacquiring = matches!(self.state.load_status, SessionLoadStatusKind::SummaryOnly);
        let lease = crate::lease::acquire_session_lease(
            &store.root_path(),
            self.state.summary.id,
            store.lease_owner(),
        )?;
        if lease.took_over() {
            store.announce_takeover(self.state.summary.id);
        }
        self.lease = Some(Arc::new(lease));
        if reacquiring {
            store
                .metrics()
                .increment_counter("session.ownership.reacquired_total");
        }
        self.refresh_snapshot();
        Ok(())
    }

    fn acquire_ownership(
        &mut self,
        kind: SessionOwnershipKind,
    ) -> Result<SessionOwnershipGuard, SessionError> {
        self.ensure_ownership()?;
        let count = self.ownership_guards.entry(kind).or_default();
        *count = count.saturating_add(1);
        if let Some(metrics) = self.store.as_ref().map(SessionStoreExecutor::metrics) {
            let mut labels = bcode_metrics::MetricLabels::new();
            labels.insert("kind".to_owned(), kind.label().to_owned());
            metrics.add_counter_with_labels("session.ownership.guard_acquired_total", 1, labels);
        }
        Ok(SessionOwnershipGuard {
            _inner: Arc::new(SessionOwnershipGuardInner {
                releases: self.ownership_releases.clone(),
                kind,
                lease: self.lease.clone(),
            }),
        })
    }

    async fn release_ownership(
        &mut self,
        kind: SessionOwnershipKind,
        lease: Option<Arc<SessionLeaseGuard>>,
    ) {
        let Some(count) = self.ownership_guards.get_mut(&kind) else {
            return;
        };
        *count = count.saturating_sub(1);
        if *count == 0 {
            self.ownership_guards.remove(&kind);
        }
        drop(lease);
        if self.state.clients.is_empty() && !self.has_ownership_guards() {
            let _ = self.release_idle_resources().await;
        }
    }

    fn ownership_snapshot(&self) -> SessionOwnershipSnapshot {
        SessionOwnershipSnapshot {
            attached_clients: self.state.clients.len(),
            guards: self.ownership_guards.clone(),
            database_handle_retained: false,
        }
    }

    fn has_ownership_guards(&self) -> bool {
        self.ownership_guards.values().any(|count| *count > 0)
    }

    async fn set_composer_draft(
        &mut self,
        text: &str,
        updated_at_ms: u64,
    ) -> Result<(), SessionError> {
        self.ensure_ownership()?;
        let session_id = self.state.summary.id;
        let root_path = self
            .store
            .as_ref()
            .ok_or(SessionError::NotFound(session_id))?
            .root_path();
        let Some(db) = self.existing_session_db().await? else {
            return Ok(());
        };
        let _write_guard = crate::lease::acquire_session_write_lock(&root_path, session_id)?;
        db.set_session_composer_draft(text, updated_at_ms).await?;
        Ok(())
    }

    /// Composer drafts and held native input: per-session state outside canonical history.
    async fn handle_composer_storage_command(&mut self, command: SessionCommand) {
        match command {
            SessionCommand::SetComposerDraft {
                text,
                updated_at_ms,
                reply,
            } => {
                let _ = reply.send(self.set_composer_draft(&text, updated_at_ms).await);
            }
            SessionCommand::NativeInputQueue { change, reply } => {
                let _ = reply.send(self.change_native_input_queue(change).await);
            }
            _ => {}
        }
    }

    async fn change_native_input_queue(
        &mut self,
        change: NativeInputQueueChange,
    ) -> Result<Vec<bcode_session_models::external_harness::QueuedNativeInput>, SessionError> {
        let session_id = self.state.summary.id;
        let writes = !matches!(change, NativeInputQueueChange::List);
        let root_path = if writes {
            self.ensure_ownership()?;
            Some(
                self.store
                    .as_ref()
                    .ok_or(SessionError::NotFound(session_id))?
                    .root_path(),
            )
        } else {
            None
        };
        let Some(db) = self.existing_session_db().await? else {
            return Ok(Vec::new());
        };
        if let Some(root_path) = root_path {
            let _write_guard = crate::lease::acquire_session_write_lock(&root_path, session_id)?;
            match &change {
                NativeInputQueueChange::Queue(input) => db.queue_native_input(input).await?,
                NativeInputQueueChange::Renew {
                    submission_id,
                    new_submission_id,
                    new_attempt_id,
                } => {
                    db.renew_queued_native_input(submission_id, new_submission_id, new_attempt_id)
                        .await?;
                }
                NativeInputQueueChange::Replace {
                    submission_id,
                    input,
                } => match db.external_harness_recorded_delivery(submission_id).await? {
                    Some(delivery) if !delivery.refused_as_busy() => {
                        db.remove_queued_native_input(submission_id).await?;
                    }
                    _ => {
                        db.replace_queued_native_input(submission_id, input).await?;
                    }
                },
                NativeInputQueueChange::Remove(submission_id) => {
                    db.remove_queued_native_input(submission_id).await?;
                }
                NativeInputQueueChange::SettleRecorded {
                    submission_id,
                    new_submission_id,
                    new_attempt_id,
                } => match db.external_harness_recorded_delivery(submission_id).await? {
                    None => {}
                    Some(delivery) if delivery.refused_as_busy() => {
                        db.renew_queued_native_input(
                            submission_id,
                            new_submission_id,
                            new_attempt_id,
                        )
                        .await?;
                    }
                    Some(_) => {
                        db.remove_queued_native_input(submission_id).await?;
                    }
                },
                NativeInputQueueChange::List => {}
            }
        }
        Ok(db.queued_native_input().await?)
    }

    async fn composer_draft(&mut self) -> Result<Option<String>, SessionError> {
        let Some(db) = self.existing_session_db().await? else {
            return Ok(None);
        };
        Ok(db.session_composer_draft().await?)
    }

    async fn validate_write_readiness(&mut self) -> Result<(), SessionError> {
        self.ensure_ownership()?;
        let db = self.session_db_for_write().await?;
        db.validate_write_readiness().await?;
        Ok(())
    }

    /// Reload persisted state through the cached write handle and validate append readiness.
    ///
    /// This is the actor-side counterpart of a manager-level summary refresh: it reuses the
    /// actor's open database (opening it once if needed) instead of the caller opening a second
    /// connection to the same file, which would take a second exclusive lock cycle.
    async fn reload_state_and_validate_write_readiness(&mut self) -> Result<(), SessionError> {
        self.ensure_ownership()?;
        self.ensure_session_db_for_write().await?;
        {
            let db = self
                .db
                .as_ref()
                .ok_or(SessionError::DbUnavailable(self.state.summary.id))?;
            db.validate_write_readiness().await?;
        }
        self.reload_state_from_db().await?;
        self.state.load_status = SessionLoadStatusKind::Current;
        self.refresh_snapshot();
        Ok(())
    }

    async fn observed_summary(
        &mut self,
    ) -> Result<(SessionSummary, Vec<SessionEvent>), SessionError> {
        let session_id = self.state.summary.id;
        let db = self
            .existing_session_db()
            .await?
            .ok_or(SessionError::NotFound(session_id))?;
        db.validate_read_readiness().await?;
        let state = crate::SessionManager::read_db_session_state(session_id, &db).await?;
        let prefix = db.events_range(0, 1, 2).await?;
        Ok((state.summary(), prefix))
    }

    /// Bounded health through a borrowed runtime or operation-local read connection.
    ///
    /// Health never acquires ownership or retains a database lock after an unowned read.
    async fn health(
        &mut self,
        root: &std::path::Path,
    ) -> Result<super::SessionHealth, SessionError> {
        let session_id = self.state.summary.id;
        let db = self
            .existing_session_db()
            .await?
            .ok_or(SessionError::NotFound(session_id))?;
        Ok(super::session_health_from_db(&db, root, session_id).await)
    }

    /// Replace in-memory state from the durable session-state projection unconditionally.
    async fn reload_state_from_db(&mut self) -> Result<(), SessionError> {
        let session_id = self.state.summary.id;
        let summary_created_at_ms = self.state.summary.created_at_ms;
        let summary_updated_at_ms = self.state.summary.updated_at_ms;
        let Some(db) = self.db.as_ref() else {
            return Err(SessionError::DbUnavailable(session_id));
        };
        let Some(db_state) = db.session_state().await? else {
            return Err(SessionError::ProjectionStale {
                session_id,
                projection: "session_state",
                checkpoint: None,
                expected: db.last_event_sequence().await?.unwrap_or(0),
            });
        };
        let expected_last_sequence = db
            .last_event_sequence()
            .await?
            .unwrap_or(db_state.last_event_seq);
        if db_state.last_event_seq < expected_last_sequence {
            return Err(SessionError::ProjectionStale {
                session_id,
                projection: "session_state",
                checkpoint: Some(db_state.last_event_seq),
                expected: expected_last_sequence,
            });
        }
        let activity_bounds = db.activity_bounds().await?;
        let created_at_ms = activity_bounds
            .map(|(created_at_ms, _)| created_at_ms)
            .or(db_state.updated_at_ms)
            .unwrap_or(summary_created_at_ms);
        let updated_at_ms = db_state
            .updated_at_ms
            .or_else(|| activity_bounds.map(|(_, updated_at_ms)| updated_at_ms))
            .unwrap_or(summary_updated_at_ms);
        let active_skills = db.loadable_active_skills().await;
        let state =
            SessionState::from_db_state(db_state, active_skills, created_at_ms, updated_at_ms);
        self.replace_persisted_state(state);
        Ok(())
    }

    /// Return the cached write-capable session database, opening or initializing it if needed.
    ///
    /// This intentionally returns a borrow rather than a clone. `SessionDb` wraps a shared
    /// connection, so handing out clones would let a backend connection — and its process-level
    /// file locks — outlive ownership release. Borrowing keeps the actor the sole owner.
    async fn session_db_for_write(&mut self) -> Result<&SessionDb, SessionError> {
        if let Some(db) = self.db.as_ref()
            && !self.db_write_ready
        {
            // An owned read cached this handle without the write open's upgrade.
            db.upgrade_storage_on_load().await?;
            db.validate_write_readiness().await?;
            // Emptying the log closes the connection, so one that was closed before keeps its log.
            if !self.db_close_failed
                && let Some(store) = &self.store
                && let Some(db) = self.db.take()
            {
                let small = db
                    .with_small_log(&store.root_path(), store.metrics())
                    .await?;
                self.db = Some(small);
            }
            self.db_write_ready = true;
        }
        if self.db.is_none() {
            let store = self
                .store
                .as_ref()
                .ok_or(SessionError::NotFound(self.state.summary.id))?;
            let db_path = crate::db::session_db_path(&store.root_path(), self.state.summary.id);
            let db = if db_path.exists() {
                SessionDb::open_runtime_turso_in_root_observed(
                    self.state.summary.id,
                    &store.root_path(),
                    store.metrics(),
                )
                .await?
            } else {
                SessionDb::initialize_turso_in_root_observed(
                    self.state.summary.id,
                    &store.root_path(),
                    store.metrics(),
                )
                .await?
            };
            self.db = Some(db);
            self.db_write_ready = true;
        }
        self.db
            .as_ref()
            .ok_or(SessionError::DbUnavailable(self.state.summary.id))
    }

    /// Borrow the runtime database while owned, otherwise open an operation-local read handle.
    ///
    /// Unowned reads must neither cache a process-level lock nor checkpoint canonical storage.
    async fn existing_session_db(
        &mut self,
    ) -> Result<Option<SessionDatabaseRead<'_>>, SessionError> {
        if self.db.is_some() {
            return Ok(self.db.as_ref().map(SessionDatabaseRead::Borrowed));
        }
        let Some(store) = &self.store else {
            return Ok(None);
        };
        if !crate::db::session_db_path(&store.root_path(), self.state.summary.id).exists() {
            return Ok(None);
        }
        let db = SessionDb::open_existing_turso_in_root_observed(
            self.state.summary.id,
            &store.root_path(),
            store.metrics(),
        )
        .await?;
        if self.lease.is_none() {
            return Ok(Some(SessionDatabaseRead::Scoped(db)));
        }
        self.db = Some(db);
        self.db_write_ready = false;
        Ok(self.db.as_ref().map(SessionDatabaseRead::Borrowed))
    }

    /// Ensure the write-capable database is open without holding a borrow across the call.
    async fn ensure_session_db_for_write(&mut self) -> Result<(), SessionError> {
        self.session_db_for_write().await.map(|_| ())
    }

    /// Reconcile in-memory state with durable projections before a write.
    ///
    /// This reads every value it needs into owned locals so the database borrow ends before the
    /// actor mutates itself, keeping the actor the sole owner of the handle.
    async fn refresh_state_from_db_for_write(&mut self) -> Result<(), SessionError> {
        let session_id = self.state.summary.id;
        let next_sequence = self.state.next_sequence;
        let summary_created_at_ms = self.state.summary.created_at_ms;
        let summary_updated_at_ms = self.state.summary.updated_at_ms;
        let Some(db) = self.db.as_ref() else {
            return Ok(());
        };
        let Some(db_state) = db.session_state().await? else {
            return Ok(());
        };
        let expected_last_sequence = db
            .last_event_sequence()
            .await?
            .unwrap_or(db_state.last_event_seq);
        if db_state.last_event_seq < expected_last_sequence {
            return Err(SessionError::ProjectionStale {
                session_id,
                projection: "session_state",
                checkpoint: Some(db_state.last_event_seq),
                expected: expected_last_sequence,
            });
        }
        if expected_last_sequence.saturating_add(1) == next_sequence {
            return Ok(());
        }
        let activity_bounds = db.activity_bounds().await?;
        let created_at_ms = activity_bounds
            .map(|(created_at_ms, _)| created_at_ms)
            .or(db_state.updated_at_ms)
            .unwrap_or(summary_created_at_ms);
        let updated_at_ms = db_state
            .updated_at_ms
            .or_else(|| activity_bounds.map(|(_, updated_at_ms)| updated_at_ms))
            .unwrap_or(summary_updated_at_ms);
        let active_skills = db.loadable_active_skills().await;
        let state =
            SessionState::from_db_state(db_state, active_skills, created_at_ms, updated_at_ms);
        self.replace_persisted_state(state);
        Ok(())
    }

    async fn commit_durable_interaction(
        &mut self,
        operation: bcode_session_models::DurableInteractionOperation,
        activity_timestamp_ms: u64,
        mutations: &broadcast::Sender<crate::SessionMutationCommitted>,
        guard: Arc<dyn crate::DurableInteractionCommitGuard>,
    ) -> Result<bcode_session_models::DurableInteractionReceipt, SessionError> {
        guard.validate()?;
        operation
            .validate()
            .map_err(|field| SessionError::EventSerialization(field.into()))?;
        self.ensure_ownership()?;
        let store = self
            .store
            .clone()
            .ok_or(SessionError::DbUnavailable(self.state.summary.id))?;
        let _write_guard =
            crate::lease::acquire_session_write_lock(&store.root_path(), self.state.summary.id)?;
        self.ensure_session_db_for_write().await?;
        self.refresh_state_from_db_for_write().await?;
        let db = self
            .db
            .as_ref()
            .ok_or(SessionError::DbUnavailable(self.state.summary.id))?;
        if let Some(receipt) = db.durable_interaction_retry(&operation).await? {
            guard.validate()?;
            return Ok(receipt);
        }
        let previous = db.durable_interaction(&operation.key).await?;
        let record =
            crate::durable_interaction::advance(previous, &operation, self.state.next_sequence)?;
        let mut events = vec![(
            self.state.build_next_event(
                SessionEventKind::DurableInteractionCommitted {
                    operation: operation.clone(),
                },
                activity_timestamp_ms,
            ),
            Some(activity_timestamp_ms),
        )];
        let (exchange_resolution, result) = match operation.transition {
            bcode_session_models::DurableInteractionTransition::Complete {
                result,
                exchange_resolution,
                ..
            } => (Some(exchange_resolution), Some(result)),
            bcode_session_models::DurableInteractionTransition::Settle {
                exchange_resolution,
                ..
            } => (Some(exchange_resolution), None),
            _ => (None, None),
        };
        if let Some(exchange_resolution) = exchange_resolution {
            let mut resolution = self.state.build_next_event(
                SessionEventKind::ToolExchangeResolved {
                    event: exchange_resolution,
                },
                activity_timestamp_ms,
            );
            resolution.sequence = self.state.next_sequence.checked_add(1).ok_or_else(|| {
                SessionError::EventSerialization("interaction sequence overflow".into())
            })?;
            events.push((resolution, Some(activity_timestamp_ms)));
        }
        if let Some(result) = result {
            let mut event = self.state.build_next_event(
                SessionEventKind::ToolInvocationResultRecorded { record: *result },
                activity_timestamp_ms,
            );
            event.sequence = self.state.next_sequence.checked_add(2).ok_or_else(|| {
                SessionError::EventSerialization("interaction sequence overflow".into())
            })?;
            events.push((event, Some(activity_timestamp_ms)));
        }
        db.append_durable_interaction_batch(&events, guard.as_ref())
            .await?;
        for (event, _) in &events {
            self.state
                .apply_persisted_event(event.clone(), activity_timestamp_ms);
        }
        self.update_manifest_and_schedule_catalog().await;
        self.state.load_status = SessionLoadStatusKind::Current;
        self.refresh_snapshot();
        for (event, _) in events {
            let _ = mutations.send(crate::SessionMutationCommitted {
                session_id: event.session_id,
                event,
                summary: self.state.summary(),
            });
        }
        Ok(record.receipt)
    }

    async fn append_tool_invocation_result(
        &mut self,
        record: bcode_session_models::ToolInvocationResultRecord,
        activity_timestamp_ms: u64,
    ) -> Result<SessionEvent, SessionError> {
        if let Some(db) = self.existing_session_db().await? {
            // A terminal lifecycle event may follow the result and own the run's end, and a
            // durable wait's result commits with its completion; either is the existing one.
            let run_end = db
                .tool_run(&record.invocation_id)
                .await?
                .and_then(|tool_run| tool_run.event_seq_end);
            let durable_result = if run_end.is_some()
                && !record.invocation_id.trim().is_empty()
                && record.invocation_id.len()
                    <= bcode_session_models::MAX_DURABLE_INTERACTION_ID_BYTES
            {
                db.durable_interaction_for_invocation(&record.invocation_id)
                    .await?
                    .and_then(|interaction| interaction.tool_result_event_sequence)
            } else {
                None
            };
            for event_sequence in [run_end, durable_result].into_iter().flatten() {
                if let Some(event) = db
                    .events_range(event_sequence, event_sequence, 1)
                    .await?
                    .pop()
                    && matches!(
                        &event.kind,
                        SessionEventKind::ToolInvocationResultRecorded { record: existing }
                            if existing.invocation_id == record.invocation_id
                    )
                {
                    return Ok(event);
                }
            }
        }
        if let Some(event) = self.state.events.as_ref().and_then(|events| {
            events.iter().rev().find(|event| {
                matches!(
                    &event.kind,
                    SessionEventKind::ToolInvocationResultRecorded { record: existing }
                        if existing.invocation_id == record.invocation_id
                )
            })
        }) {
            return Ok(event.clone());
        }
        self.append_event(
            SessionEventKind::ToolInvocationResultRecorded { record },
            None,
            activity_timestamp_ms,
        )
        .await
    }

    async fn renormalize_usage(
        &mut self,
        range: bcode_session_models::SessionCostRange,
        normalize: UsageNormalizer,
    ) -> Result<(u64, bcode_session_models::SessionUsageSummary), SessionError> {
        self.ensure_ownership()?;
        range.validate().map_err(SessionError::EventSerialization)?;
        let result = if self.store.is_some() {
            self.ensure_session_db_for_write().await?;
            self.refresh_state_from_db_for_write().await?;
            let db = self
                .db
                .as_ref()
                .ok_or(SessionError::DbUnavailable(self.state.summary.id))?;
            let result = db.renormalize_usage(range, normalize).await;
            if result.is_err() {
                db.clear_usage_staging().await?;
            }
            result?
        } else {
            let mut summary = self.memory_usage.clone();
            let mut contributions = self.memory_usage_requests.clone();
            let mut count = 0;
            let latest_request = summary
                .latest_usage
                .as_ref()
                .and_then(|usage| usage.request_id.clone());
            for (key, usage) in &mut contributions {
                if bcode_session_models::is_native_harness_usage_key(key)
                    || !self
                        .memory_usage_timestamps
                        .get(key)
                        .is_some_and(|time| range.contains(*time))
                {
                    continue;
                }
                let mut facts = usage.clone();
                facts.cost = None;
                let valuation = normalize(bcode_session_models::SessionUsageSource {
                    sequence: 0,
                    usage: facts,
                    original: self.memory_original_usage.get(key).cloned(),
                })
                .await
                .map_err(SessionError::EventSerialization)?;
                crate::db::validate_renormalized_usage(usage, &valuation)?;
                let mut next = valuation.usage;
                next.cost = Some(valuation.cost);
                let latest = summary.latest_usage.clone();
                crate::usage::replace(&mut summary, Some(usage), &next)
                    .map_err(SessionError::EventSerialization)?;
                if next.request_id != latest_request {
                    summary.latest_usage = latest;
                }
                *usage = next;
                count += 1;
            }
            summary.cost_revision = summary
                .cost_revision
                .checked_add(1)
                .ok_or_else(|| SessionError::EventSerialization("cost revision overflow".into()))?;
            self.memory_usage = summary.clone();
            self.memory_usage_requests = contributions;
            summary.through_sequence = Some(self.state.next_sequence.saturating_sub(1));
            (count, summary)
        };
        self.state.total_metered_tokens = result.1.cumulative_metered_tokens;
        self.publish_live_event(SessionLiveEventKind::UsageSummaryChanged {
            summary: Box::new(result.1.clone()),
        });
        Ok(result)
    }

    async fn reprice_usage(
        &mut self,
        range: bcode_session_models::SessionCostRange,
        price: &(
             dyn Fn(
            &bcode_session_models::SessionTokenUsage,
        ) -> bcode_session_models::SessionCostEstimate
                 + Send
                 + Sync
         ),
    ) -> Result<(u64, bcode_session_models::SessionUsageSummary), SessionError> {
        self.ensure_ownership()?;
        range.validate().map_err(SessionError::EventSerialization)?;
        let result = if let Some(store) = self.store.clone() {
            let _guard = crate::lease::acquire_session_write_lock(
                &store.root_path(),
                self.state.summary.id,
            )?;
            self.ensure_session_db_for_write().await?;
            self.db
                .as_ref()
                .ok_or(SessionError::DbUnavailable(self.state.summary.id))?
                .reprice_usage(range, price)
                .await?
        } else {
            let mut summary = self.memory_usage.clone();
            let mut contributions = self.memory_usage_requests.clone();
            let mut count = 0;
            for (key, usage) in &mut contributions {
                // Vendor-reported native harness costs are authoritative facts, not valuations.
                if bcode_session_models::is_native_harness_usage_key(key)
                    || !self
                        .memory_usage_timestamps
                        .get(key)
                        .is_some_and(|timestamp| range.contains(*timestamp))
                {
                    continue;
                }
                let mut next = usage.clone();
                next.cost = None;
                next.cost = Some(price(&next));
                next.validate().map_err(SessionError::EventSerialization)?;
                crate::usage::replace(&mut summary, Some(usage), &next)
                    .map_err(SessionError::EventSerialization)?;
                *usage = next;
                count += 1;
            }
            summary
                .latest_usage
                .clone_from(&self.memory_usage.latest_usage);
            summary.cost_revision = summary.cost_revision.checked_add(1).ok_or_else(|| {
                SessionError::EventSerialization("cost revision overflow".to_owned())
            })?;
            self.memory_usage = summary.clone();
            self.memory_usage_requests = contributions;
            summary.through_sequence = Some(self.state.next_sequence.saturating_sub(1));
            (count, summary)
        };
        self.publish_live_event(SessionLiveEventKind::UsageSummaryChanged {
            summary: Box::new(result.1.clone()),
        });
        Ok(result)
    }

    /// Memory-only counterpart of the durable native harness usage projection.
    fn project_memory_native_harness_usage(
        &mut self,
        kind: &SessionEventKind,
        timestamp_ms: u64,
    ) -> Result<(), SessionError> {
        for usage in bcode_session_models::native_harness_usage_in_event(kind) {
            usage.validate().map_err(SessionError::EventSerialization)?;
            let Some(key) = usage.request_id.clone() else {
                continue;
            };
            if let Some(previous) = self.memory_usage_requests.get(&key) {
                if *previous == usage {
                    continue;
                }
                return Err(SessionError::EventSerialization(
                    "conflicting native harness usage observation".into(),
                ));
            }
            crate::usage::replace(&mut self.memory_usage, None, &usage)
                .map_err(SessionError::EventSerialization)?;
            self.memory_usage_timestamps
                .entry(key.clone())
                .or_insert(timestamp_ms);
            self.memory_usage_requests.insert(key, usage);
        }
        Ok(())
    }

    fn project_memory_usage(
        &mut self,
        kind: &SessionEventKind,
        timestamp_ms: u64,
    ) -> Result<(), SessionError> {
        if self.store.is_none() {
            self.project_memory_native_harness_usage(kind, timestamp_ms)?;
        }
        if self.store.is_none()
            && let SessionEventKind::ModelUsage { usage, .. } = kind
        {
            let key = usage
                .request_id
                .clone()
                .unwrap_or_else(|| format!("event:{}", self.state.next_sequence));
            let previous = self.memory_usage_requests.get(&key);
            if self
                .memory_canonical_usage
                .get(&key)
                .is_some_and(|previous| previous.observation_ordinal == usage.observation_ordinal)
                && self.memory_original_usage.get(&key) != self.pending_original_usage.as_ref()
            {
                return Err(SessionError::EventSerialization(
                    "conflicting duplicate original billing evidence".into(),
                ));
            }
            if crate::usage::accepts(self.memory_canonical_usage.get(&key), usage)
                .map_err(SessionError::EventSerialization)?
            {
                self.memory_canonical_usage
                    .insert(key.clone(), usage.clone());
                let mut projected = usage.clone();
                projected.cost = Some(self.pending_usage_cost.clone().or_else(|| usage.cost.clone()).unwrap_or(bcode_session_models::SessionCostEstimate::Unavailable {
                    reason: bcode_session_models::SessionCostUnavailableReason::RequestPricingUnavailable,
                }));
                crate::usage::replace(&mut self.memory_usage, previous, &projected)
                    .map_err(SessionError::EventSerialization)?;
                self.memory_usage_timestamps
                    .entry(key.clone())
                    .or_insert(timestamp_ms);
                if let Some(original) = &self.pending_original_usage {
                    self.memory_usage.original_usage_capture_issue = original.capture_issue;
                    self.memory_original_usage
                        .insert(key.clone(), original.clone());
                }
                self.memory_usage_requests.insert(key, projected);
            }
        }
        Ok(())
    }

    async fn commit_compaction_checkpoint(
        &mut self,
        request: crate::CompactionCheckpointCommit,
        timestamp_ms: u64,
    ) -> Result<SessionEvent, SessionError> {
        self.ensure_ownership()?;
        if self.store.is_none() {
            return self.commit_memory_compaction_checkpoint(&request, timestamp_ms);
        }
        let store = self
            .store
            .clone()
            .ok_or(SessionError::DbUnavailable(self.state.summary.id))?;
        let _write_guard =
            crate::lease::acquire_session_write_lock(&store.root_path(), self.state.summary.id)?;
        self.ensure_session_db_for_write().await?;
        self.refresh_state_from_db_for_write().await?;
        crate::ensure_durable_session_event_kind(&request.marker, None)?;
        let marker = self
            .state
            .build_next_event(request.marker.clone(), timestamp_ms);
        let retirement_kind = bcode_session_models::CompactionSynthesisCheckpoint {
            version: 1,
            operation_key: request.operation_key.clone(),
            host_payload: None,
        }
        .into_event_kind(timestamp_ms)
        .map_err(SessionError::EventSerialization)?;
        let mut retirement = self.state.build_next_event(retirement_kind, timestamp_ms);
        retirement.sequence = marker.sequence.checked_add(1).ok_or_else(|| {
            SessionError::EventSerialization("compaction sequence exhausted".into())
        })?;
        let db = self
            .db
            .as_ref()
            .ok_or(SessionError::DbUnavailable(self.state.summary.id))?;
        let diagnostic = request
            .diagnostic_event(&marker)
            .map_err(SessionError::EventSerialization)?;
        db.commit_compaction_checkpoint(&request, &marker, &retirement)
            .await?;
        self.apply_appended_event(&marker, timestamp_ms).await?;
        self.apply_appended_event(&retirement, timestamp_ms).await?;
        if let Some(diagnostic) = diagnostic {
            self.apply_appended_event(&diagnostic, timestamp_ms).await?;
        }
        self.update_manifest_and_schedule_catalog().await;
        self.state.load_status = SessionLoadStatusKind::Current;
        self.refresh_snapshot();
        Ok(marker)
    }

    async fn restart_compaction_checkpoint(
        &mut self,
        request: crate::CompactionCheckpointRestart,
        timestamp_ms: u64,
    ) -> Result<SessionEvent, SessionError> {
        self.ensure_ownership()?;
        request
            .validate()
            .map_err(SessionError::EventSerialization)?;
        if self.store.is_none() {
            let history = self
                .state
                .events
                .as_ref()
                .ok_or(SessionError::DbUnavailable(self.state.summary.id))?;
            if let Some(replacement) =
                crate::compaction_checkpoint::memory_restart_retry(history, &request)?
            {
                return Ok(replacement);
            }
            crate::compaction_checkpoint::validate_memory_restart(history, &request)?;
            let template = self.state.build_next_event(
                SessionEventKind::SystemMessage {
                    text: String::new(),
                },
                timestamp_ms,
            );
            let events = request
                .events(&template)
                .map_err(SessionError::EventSerialization)?;
            let replacement = events[2].clone();
            // All fallible work precedes these serialized, await-free applications.
            for event in events {
                self.state.apply_persisted_event(event, timestamp_ms);
            }
            self.state.load_status = SessionLoadStatusKind::Current;
            self.refresh_snapshot();
            return Ok(replacement);
        }
        let store = self
            .store
            .clone()
            .ok_or(SessionError::DbUnavailable(self.state.summary.id))?;
        let _write_guard =
            crate::lease::acquire_session_write_lock(&store.root_path(), self.state.summary.id)?;
        self.ensure_session_db_for_write().await?;
        self.refresh_state_from_db_for_write().await?;
        self.ensure_ownership()?;
        let template = self.state.build_next_event(
            SessionEventKind::SystemMessage {
                text: String::new(),
            },
            timestamp_ms,
        );
        let events = request
            .events(&template)
            .map_err(SessionError::EventSerialization)?;
        let db = self
            .db
            .as_ref()
            .ok_or(SessionError::DbUnavailable(self.state.summary.id))?;
        let replacement = db.restart_compaction_checkpoint(&request, &events).await?;
        if replacement.sequence == events[2].sequence {
            for event in &events {
                self.apply_appended_event(event, timestamp_ms).await?;
            }
            self.update_manifest_and_schedule_catalog().await;
            self.state.load_status = SessionLoadStatusKind::Current;
            self.refresh_snapshot();
        }
        Ok(replacement)
    }

    fn commit_memory_compaction_checkpoint(
        &mut self,
        request: &crate::CompactionCheckpointCommit,
        timestamp_ms: u64,
    ) -> Result<SessionEvent, SessionError> {
        let events = self
            .state
            .events
            .as_ref()
            .ok_or(SessionError::DbUnavailable(self.state.summary.id))?;
        crate::compaction_checkpoint::validate_memory_commit(events, request)?;
        crate::ensure_durable_session_event_kind(&request.marker, None)?;
        // Reserve both sequence increments and perform all fallible construction before
        // publication. This actor command has no await point between the two applications.
        self.state
            .next_sequence
            .checked_add(if request.diagnostic.is_some() { 3 } else { 2 })
            .ok_or_else(|| {
                SessionError::EventSerialization("compaction sequence exhausted".into())
            })?;
        let marker = self
            .state
            .build_next_event(request.marker.clone(), timestamp_ms);
        let retirement_kind = bcode_session_models::CompactionSynthesisCheckpoint {
            version: 1,
            operation_key: request.operation_key.clone(),
            host_payload: None,
        }
        .into_event_kind(timestamp_ms)
        .map_err(SessionError::EventSerialization)?;
        let mut retirement = self.state.build_next_event(retirement_kind, timestamp_ms);
        retirement.sequence = marker.sequence + 1;
        crate::persisted::encode_session_event(&marker)
            .map_err(|_| SessionError::EventSerialization("invalid compaction marker".into()))?;
        crate::persisted::encode_session_event(&retirement).map_err(|_| {
            SessionError::EventSerialization("invalid compaction retirement".into())
        })?;
        let diagnostic = request
            .diagnostic_event(&marker)
            .map_err(SessionError::EventSerialization)?;
        if let Some(event) = &diagnostic {
            crate::persisted::encode_session_event(event).map_err(|_| {
                SessionError::EventSerialization("invalid compaction diagnostic".into())
            })?;
        }
        self.state
            .apply_persisted_event(marker.clone(), timestamp_ms);
        self.retire_live_text_checkpoint_for_durable_event(&marker.kind);
        self.state.apply_persisted_event(retirement, timestamp_ms);
        if let Some(diagnostic) = diagnostic {
            self.state.apply_persisted_event(diagnostic, timestamp_ms);
        }
        self.state.load_status = SessionLoadStatusKind::Current;
        self.refresh_snapshot();
        Ok(marker)
    }

    async fn append_permission_batch_resolved(
        &mut self,
        permission_ids: Vec<String>,
        approved: bool,
        activity_timestamp_ms: u64,
    ) -> Result<Vec<SessionEvent>, SessionError> {
        self.ensure_ownership()?;
        let store = self.store.clone();
        let _write_guard = store
            .as_ref()
            .map(|store| {
                crate::lease::acquire_session_write_lock(&store.root_path(), self.state.summary.id)
            })
            .transpose()?;
        if store.is_some() {
            self.ensure_session_db_for_write().await?;
            self.refresh_state_from_db_for_write().await?;
        }
        self.state
            .next_sequence
            .checked_add(u64::try_from(permission_ids.len()).map_err(|_| {
                SessionError::EventSerialization("permission batch sequence overflow".into())
            })?)
            .ok_or_else(|| {
                SessionError::EventSerialization("permission batch sequence overflow".into())
            })?;
        let events = permission_ids
            .into_iter()
            .enumerate()
            .map(|(index, permission_id)| {
                let mut event = self.state.build_next_event(
                    SessionEventKind::PermissionResolved {
                        permission_id,
                        approved,
                    },
                    activity_timestamp_ms,
                );
                event.sequence = event
                    .sequence
                    .checked_add(u64::try_from(index).map_err(|_| {
                        SessionError::EventSerialization(
                            "permission batch sequence overflow".into(),
                        )
                    })?)
                    .ok_or_else(|| {
                        SessionError::EventSerialization(
                            "permission batch sequence overflow".into(),
                        )
                    })?;
                Ok((event, Some(activity_timestamp_ms)))
            })
            .collect::<Result<Vec<_>, SessionError>>()?;
        if store.is_some() {
            self.db
                .as_ref()
                .ok_or(SessionError::DbUnavailable(self.state.summary.id))?
                .append_event_batch(&events)
                .await?;
        }
        // Permission resolutions have no fallible memory-only projections. Canonical commit
        // precedes every broker publication, including for the first batch member.
        for (event, _) in &events {
            self.state
                .apply_persisted_event(event.clone(), activity_timestamp_ms);
        }
        self.update_manifest_and_schedule_catalog().await;
        self.state.load_status = SessionLoadStatusKind::Current;
        self.refresh_snapshot();
        Ok(events.into_iter().map(|(event, _)| event).collect())
    }

    /// Commit several events together. The history after an import record is an imported one.
    async fn append_events(
        &mut self,
        events: Vec<(SessionEventKind, Option<SessionEventProvenance>)>,
        activity_timestamp_ms: u64,
    ) -> Result<Vec<SessionEvent>, SessionError> {
        self.ensure_ownership()?;
        let imported = matches!(
            events.first(),
            Some((SessionEventKind::SessionImported { .. }, _))
        );
        let Some(store) = self.store.clone() else {
            let mut appended = Vec::with_capacity(events.len());
            for (mut kind, provenance) in events {
                if imported {
                    rebase_imported_compaction(&mut kind, self.state.next_sequence);
                }
                appended.push(
                    self.append_event(kind, provenance, activity_timestamp_ms)
                        .await?,
                );
            }
            return Ok(appended);
        };
        let metrics = store.metrics();
        let _write_guard =
            crate::lease::acquire_session_write_lock(&store.root_path(), self.state.summary.id)?;
        self.ensure_session_db_for_write().await?;
        self.refresh_state_from_db_for_write().await?;
        let mut sequence = self.state.next_sequence;
        let mut batch = Vec::with_capacity(events.len());
        for (mut kind, provenance) in events {
            crate::ensure_durable_session_event_kind(&kind, Some(&metrics))?;
            if imported {
                rebase_imported_compaction(&mut kind, sequence);
            }
            let timestamp_ms = provenance
                .as_ref()
                .and_then(|provenance| provenance.source_timestamp_ms)
                .unwrap_or(activity_timestamp_ms);
            let mut event = self.state.build_next_event(kind, timestamp_ms);
            event.sequence = sequence;
            event.provenance = provenance;
            sequence = sequence.checked_add(1).ok_or_else(|| {
                SessionError::EventSerialization("event sequence overflow".into())
            })?;
            batch.push((event, Some(timestamp_ms)));
        }
        self.db
            .as_ref()
            .ok_or(SessionError::DbUnavailable(self.state.summary.id))?
            .append_event_batch(&batch)
            .await?;
        for (event, _) in &batch {
            crate::record_session_event_domain_metrics(&metrics, event);
            self.apply_appended_event(event, activity_timestamp_ms)
                .await?;
        }
        self.update_manifest_and_schedule_catalog().await;
        self.state.load_status = SessionLoadStatusKind::Current;
        self.refresh_snapshot();
        Ok(batch.into_iter().map(|(event, _)| event).collect())
    }

    async fn append_event(
        &mut self,
        kind: SessionEventKind,
        provenance: Option<SessionEventProvenance>,
        activity_timestamp_ms: u64,
    ) -> Result<SessionEvent, SessionError> {
        self.append_event_checked(kind, provenance, activity_timestamp_ms, None)
            .await
    }

    async fn model_revision(&mut self) -> Result<u64, SessionError> {
        if self.store.is_none() {
            return Ok(self.state.memory_model_revision);
        }
        let id = self.state.summary.id;
        let db = self
            .existing_session_db()
            .await?
            .ok_or(SessionError::DbUnavailable(id))?;
        Ok(db.model_revision().await?)
    }

    const fn validate_append_generation(&self, expected: Option<u64>) -> Result<(), SessionError> {
        let current = self.state.next_sequence.saturating_sub(1);
        if let Some(expected) = expected
            && expected != current
        {
            return Err(SessionError::AppendGenerationChanged {
                session_id: self.state.summary.id,
                expected,
                current,
            });
        }
        Ok(())
    }

    async fn validate_append_guard(
        &mut self,
        guard: Option<AppendGuard>,
    ) -> Result<(), SessionError> {
        let session_id = self.state.summary.id;
        match guard {
            Some(AppendGuard::Generation(expected)) => {
                self.validate_append_generation(Some(expected))?;
            }
            Some(AppendGuard::ModelRevision(expected)) => {
                let current = self.model_revision().await?;
                if current != expected {
                    return Err(SessionError::ModelRevisionConflict {
                        session_id,
                        expected,
                        current,
                    });
                }
            }
            None => {}
        }
        Ok(())
    }

    async fn append_event_checked(
        &mut self,
        kind: SessionEventKind,
        provenance: Option<SessionEventProvenance>,
        activity_timestamp_ms: u64,
        guard: Option<AppendGuard>,
    ) -> Result<SessionEvent, SessionError> {
        self.append_event_conditionally(kind, provenance, activity_timestamp_ms, guard, None)
            .await?
            .ok_or(SessionError::DbUnavailable(self.state.summary.id))
    }

    async fn record_child_transition(
        &mut self,
        child: SessionId,
        title: Option<String>,
        published: bool,
        activity_timestamp_ms: u64,
        mutations: &broadcast::Sender<crate::SessionMutationCommitted>,
    ) -> Result<Option<SessionEvent>, SessionError> {
        let kind = if published {
            SessionEventKind::SessionChildPublished {
                child_id: child,
                title,
            }
        } else {
            SessionEventKind::SessionChildLinked { child_id: child }
        };
        let result = self
            .append_event_conditionally(
                kind,
                None,
                activity_timestamp_ms,
                None,
                Some((child, published)),
            )
            .await;
        if let Ok(Some(event)) = &result {
            // The actor owns committed notification even if the requester disappeared.
            let _ = mutations.send(crate::SessionMutationCommitted {
                session_id: event.session_id,
                event: event.clone(),
                summary: self.state.summary(),
            });
        }
        result
    }

    async fn child_transition_recorded(
        &self,
        transition: Option<(SessionId, bool)>,
    ) -> Result<bool, SessionError> {
        let Some((child, published)) = transition else {
            return Ok(false);
        };
        let db = self
            .db
            .as_ref()
            .ok_or(SessionError::DbUnavailable(self.state.summary.id))?;
        Ok(db
            .child_publication_receipt(child)
            .await?
            .is_some_and(|done| !published || done))
    }

    fn validate_harness_append_owner(&self, kind: &SessionEventKind) -> Result<(), SessionError> {
        if let SessionEventKind::ToolInvocationLifecycle { event } = kind
            && event
                .metadata
                .get(bcode_session_models::MANAGED_TOOL_CLAIM_KEY)
                .is_some()
        {
            let transition: bcode_session_models::ManagedToolClaimEvent = serde_json::from_value(
                event.metadata[bcode_session_models::MANAGED_TOOL_CLAIM_KEY].clone(),
            )
            .map_err(|_| SessionError::EventSerialization("invalid managed tool claim".into()))?;
            let owner = match &transition {
                bcode_session_models::ManagedToolClaimEvent::Claimed { identity }
                | bcode_session_models::ManagedToolClaimEvent::Started { identity, .. } => {
                    &identity.owner
                }
            };
            let lease = self
                .lease
                .as_ref()
                .ok_or_else(|| {
                    SessionError::EventSerialization(
                        "managed tool claim requires live lease".into(),
                    )
                })?
                .owner();
            if owner.session_id != self.state.summary.id
                || lease.build_fingerprint.as_deref() != Some(owner.artifact_id.as_str())
                || lease.daemon_instance_id.as_deref() != Some(owner.daemon_id.as_str())
            {
                return Err(SessionError::EventSerialization(
                    "managed tool lease mismatch".into(),
                ));
            }
        }
        if let SessionEventKind::ExternalHarnessOperation { operation } = kind {
            operation
                .validate()
                .map_err(SessionError::EventSerialization)?;
            let lease = self
                .lease
                .as_ref()
                .ok_or_else(|| {
                    SessionError::EventSerialization(
                        "managed operation requires canonical lease".into(),
                    )
                })?
                .owner();
            if operation.owner.session_id != self.state.summary.id
                || lease.build_fingerprint.as_deref() != Some(operation.owner.artifact_id.as_str())
                || lease.daemon_instance_id.as_deref() != Some(operation.owner.daemon_id.as_str())
            {
                return Err(SessionError::EventSerialization(
                    "managed operation owner mismatch".into(),
                ));
            }
        }
        Ok(())
    }

    fn external_append_evidence(
        &self,
        kind: &SessionEventKind,
    ) -> Result<Option<bcode_session_models::ExternalBackendEnvelope>, SessionError> {
        let external = if matches!(kind, SessionEventKind::ExternalHarnessOperation { .. }) {
            None
        } else {
            bcode_session_models::external_backend::ExternalBackendEnvelope::from_event_kind(kind)
                .map_err(SessionError::EventSerialization)?
        };
        if external.is_some() && self.store.is_none() {
            return Err(SessionError::EventSerialization(
                "managed external sessions require durable storage".into(),
            ));
        }
        Ok(external)
    }

    /// Append an event unless `guard` or `child_transition` rules it out.
    ///
    /// The append holds the session's write lock, and whoever waits for that lock blocks its
    /// thread. So the append must not hand the thread over because Tokio's cooperative budget is
    /// used up, which the first append of a session can do: the waiter might be polled there and
    /// keep the append from finishing until the wait times out.
    async fn append_event_conditionally(
        &mut self,
        kind: SessionEventKind,
        provenance: Option<SessionEventProvenance>,
        activity_timestamp_ms: u64,
        guard: Option<AppendGuard>,
        child_transition: Option<(SessionId, bool)>,
    ) -> Result<Option<SessionEvent>, SessionError> {
        tokio::task::unconstrained(Box::pin(self.append_event_within_lock(
            kind,
            provenance,
            activity_timestamp_ms,
            guard,
            child_transition,
        )))
        .await
    }

    async fn append_event_within_lock(
        &mut self,
        mut kind: SessionEventKind,
        provenance: Option<SessionEventProvenance>,
        activity_timestamp_ms: u64,
        guard: Option<AppendGuard>,
        child_transition: Option<(SessionId, bool)>,
    ) -> Result<Option<SessionEvent>, SessionError> {
        self.ensure_ownership()?;
        self.validate_harness_append_owner(&kind)?;
        let total_started_at = Instant::now();
        let metrics = self.store.as_ref().map(SessionStoreExecutor::metrics);
        crate::ensure_durable_session_event_kind(&kind, metrics.as_ref())?;
        bcode_session_models::CompactionSynthesisCheckpoint::from_event_kind(&kind)
            .map_err(SessionError::EventSerialization)?;
        if let Some(metrics) = &metrics {
            metrics.increment_counter("session.actor.append_event.total");
        }
        let external = self.external_append_evidence(&kind)?;
        let event_timestamp_ms = provenance
            .as_ref()
            .and_then(|provenance| provenance.source_timestamp_ms)
            .unwrap_or(activity_timestamp_ms);
        self.project_memory_usage(&kind, event_timestamp_ms)?;
        let event = if let Some(store) = self.store.clone() {
            let lock_started_at = Instant::now();
            let _write_guard = crate::lease::acquire_session_write_lock(
                &store.root_path(),
                self.state.summary.id,
            )?;
            if let Some(metrics) = &metrics {
                metrics.record_histogram(
                    "session.actor.append_event.write_lock_duration_ms",
                    elapsed_ms(lock_started_at),
                );
            }
            let readiness_started_at = Instant::now();
            self.ensure_session_db_for_write().await?;
            self.refresh_state_from_db_for_write().await?;
            if let SessionEventKind::ExternalHarnessOperation { operation } = &mut kind {
                self.db
                    .as_ref()
                    .ok_or(SessionError::DbUnavailable(self.state.summary.id))?
                    .prepare_harness_inventory_operation(operation, self.state.next_sequence)
                    .await?;
            }
            self.validate_append_guard(guard).await?;
            if self.child_transition_recorded(child_transition).await? {
                return Ok(None);
            }
            if let Some(metrics) = &metrics {
                metrics.record_histogram(
                    "session.actor.append_event.readiness_duration_ms",
                    elapsed_ms(readiness_started_at),
                );
            }
            if let Some(external) = &external {
                let db = self
                    .db
                    .as_ref()
                    .ok_or(SessionError::DbUnavailable(self.state.summary.id))?;
                if let Some(prior) = db.external_backend_retry(&external.record).await? {
                    return Ok(Some(prior));
                }
            }
            let mut event = self.state.build_next_event(kind, event_timestamp_ms);
            event.provenance = provenance;
            let db_append_started_at = Instant::now();
            let db = self
                .db
                .as_ref()
                .ok_or(SessionError::DbUnavailable(self.state.summary.id))?;
            let append_result = db
                .append_event_with_original(
                    &event,
                    self.pending_usage_cost.as_ref(),
                    self.pending_original_usage.as_ref(),
                    Some(event_timestamp_ms),
                )
                .await;
            if let Some(metrics) = &metrics {
                record_append_rejection_metrics(metrics, &append_result);
            }
            append_result?;
            if let Some(metrics) = &metrics {
                metrics.record_histogram(
                    "session.actor.append_event.db_append_duration_ms",
                    elapsed_ms(db_append_started_at),
                );
                crate::record_session_event_domain_metrics(metrics, &event);
            }
            event
        } else {
            self.validate_append_guard(guard).await?;
            let mut event = self.state.build_next_event(kind, event_timestamp_ms);
            event.provenance = provenance;
            event
        };
        self.finish_canonical_append(
            &event,
            activity_timestamp_ms,
            metrics.as_ref(),
            total_started_at,
        )
        .await?;
        Ok(Some(event))
    }

    async fn finish_canonical_append(
        &mut self,
        event: &SessionEvent,
        activity_timestamp_ms: u64,
        metrics: Option<&bcode_metrics::MetricsRegistry>,
        total_started_at: Instant,
    ) -> Result<(), SessionError> {
        self.apply_appended_event(event, activity_timestamp_ms)
            .await?;
        let manifest_started_at = Instant::now();
        self.update_manifest_and_schedule_catalog().await;
        if let Some(metrics) = metrics {
            metrics.record_histogram(
                "session.actor.append_event.manifest_duration_ms",
                elapsed_ms(manifest_started_at),
            );
        }
        self.state.load_status = SessionLoadStatusKind::Current;
        self.refresh_snapshot();
        if let Some(metrics) = metrics {
            metrics.record_histogram(
                "session.actor.append_event.duration_ms",
                elapsed_ms(total_started_at),
            );
        }
        Ok(())
    }

    async fn apply_appended_event(
        &mut self,
        event: &SessionEvent,
        activity_timestamp_ms: u64,
    ) -> Result<(), SessionError> {
        self.project_memory_submission(event)?;
        self.state
            .apply_persisted_event(event.clone(), activity_timestamp_ms);
        self.retire_live_text_checkpoint_for_durable_event(&event.kind);
        if matches!(event.kind, SessionEventKind::ModelUsage { .. })
            || !bcode_session_models::native_harness_usage_in_event(&event.kind).is_empty()
        {
            let summary = self.session_usage_summary().await?;
            self.state.total_metered_tokens = summary.cumulative_metered_tokens;
            self.publish_live_event(SessionLiveEventKind::UsageSummaryChanged {
                summary: Box::new(summary),
            });
        }
        Ok(())
    }

    fn project_memory_submission_lifecycle(
        &mut self,
        event: &SessionEvent,
    ) -> Result<(), SessionError> {
        if crate::submission::recovery_identity(&event.kind)
            .is_some_and(|id| self.memory_recovery_operations.contains_key(id))
        {
            return Err(SessionError::EventSerialization(
                "conflicting recovery operation".into(),
            ));
        }
        let record = crate::submission::memory_transition(
            &event.kind,
            event.sequence,
            &self.memory_submissions,
            &self.state.turn_evidence,
            &self.memory_running_turns,
        )?;
        if record.status == bcode_session_models::SubmissionStatus::Pending {
            self.memory_pending_submissions.insert(
                record.receipt.accepted_event_sequence,
                record.receipt.submission_id.clone(),
            );
        } else {
            self.memory_pending_submissions
                .remove(&record.receipt.accepted_event_sequence);
        }
        let target_index = self
            .memory_pending_by_turn
            .entry(record.submission.target.turn_id().clone())
            .or_default();
        if record.status == bcode_session_models::SubmissionStatus::Pending {
            target_index.insert(
                record.receipt.accepted_event_sequence,
                record.receipt.submission_id.clone(),
            );
        } else {
            target_index.remove(&record.receipt.accepted_event_sequence);
        }
        if let Some(id) = crate::submission::recovery_identity(&event.kind)
            && self
                .memory_recovery_operations
                .insert(id.to_owned(), (event.kind.clone(), record.clone()))
                .is_some()
        {
            return Err(SessionError::EventSerialization(
                "conflicting recovery operation".into(),
            ));
        }
        let accepted = record.receipt.accepted_event_sequence;
        if matches!(
            record.status,
            bcode_session_models::SubmissionStatus::Cancelled { .. }
        ) {
            self.memory_queue_visible.remove(&accepted);
            if let Some(index) = self
                .memory_queue_by_turn
                .get_mut(record.submission.target.turn_id())
            {
                index.remove(&accepted);
            }
        } else {
            self.memory_queue_visible
                .insert(accepted, record.receipt.submission_id.clone());
            self.memory_queue_by_turn
                .entry(record.submission.target.turn_id().clone())
                .or_default()
                .insert(accepted);
        }
        self.memory_submissions
            .insert(record.receipt.submission_id.clone(), record);
        Ok(())
    }

    fn project_memory_work_submission(
        &mut self,
        id: &bcode_session_models::SubmissionId,
        change: &bcode_session_models::WorkSubmissionChange,
        sequence: u64,
    ) -> Result<(), SessionError> {
        let operation = change.submission_event(id).and_then(|kind| {
            crate::submission::recovery_identity(&kind)
                .map(str::to_owned)
                .map(|operation_id| (operation_id, kind))
        });
        if operation
            .as_ref()
            .is_some_and(|(id, _)| self.memory_recovery_operations.contains_key(id))
        {
            return Err(SessionError::EventSerialization(
                "conflicting recovery operation".into(),
            ));
        }
        let prior = self.memory_submissions.get(id).cloned().map(|record| {
            let started = self
                .memory_started_work
                .contains_key(&record.receipt.accepted_event_sequence);
            (record, started)
        });
        let (record, started) = crate::submission::work_transition(prior, id, change, sequence)?;
        let accepted = record.receipt.accepted_event_sequence;
        let of_turn = self
            .memory_pending_by_turn
            .entry(record.submission.target.turn_id().clone())
            .or_default();
        if record.status == bcode_session_models::SubmissionStatus::Pending {
            of_turn.insert(accepted, id.clone());
            self.memory_pending_submissions.insert(accepted, id.clone());
            self.memory_queue_visible.insert(accepted, id.clone());
        } else {
            of_turn.remove(&accepted);
            self.memory_pending_submissions.remove(&accepted);
            self.memory_queue_visible.remove(&accepted);
        }
        if started {
            self.memory_started_work.insert(accepted, id.clone());
        } else {
            self.memory_started_work.remove(&accepted);
        }
        if let Some((operation_id, kind)) = operation {
            self.memory_recovery_operations
                .insert(operation_id, (kind, record.clone()));
        }
        self.memory_submissions.insert(id.clone(), record);
        Ok(())
    }

    fn project_memory_submission(&mut self, event: &SessionEvent) -> Result<(), SessionError> {
        if self.store.is_none() {
            match &event.kind {
                SessionEventKind::SubmissionAccepted { .. }
                | SessionEventKind::SubmissionActivated { .. }
                | SessionEventKind::SubmissionCancelled { .. }
                | SessionEventKind::SubmissionRecoveryAuthorized { .. }
                | SessionEventKind::SubmissionPendingCancelled { .. }
                | SessionEventKind::SubmissionContextObserved { .. } => {
                    self.project_memory_submission_lifecycle(event)?;
                }
                SessionEventKind::WorkSubmissionChanged {
                    submission_id,
                    change,
                } => self.project_memory_work_submission(submission_id, change, event.sequence)?,
                SessionEventKind::ModelTurnFinished { turn_id, .. } => {
                    if let Some(index) = self
                        .memory_queue_by_turn
                        .remove(&bcode_session_models::TurnId(turn_id.clone()))
                    {
                        for accepted in index {
                            if self
                                .memory_queue_visible
                                .get(&accepted)
                                .and_then(|id| self.memory_submissions.get(id))
                                .is_some_and(|r| {
                                    r.status != bcode_session_models::SubmissionStatus::Pending
                                })
                            {
                                self.memory_queue_visible.remove(&accepted);
                            } else {
                                self.memory_queue_by_turn
                                    .entry(bcode_session_models::TurnId(turn_id.clone()))
                                    .or_default()
                                    .insert(accepted);
                            }
                        }
                    }
                }
                SessionEventKind::RuntimeWorkStarted {
                    work_id,
                    kind: bcode_session_models::RuntimeWorkKind::ModelTurn,
                    ..
                } => {
                    self.memory_running_turns.insert(work_id.to_string());
                }
                SessionEventKind::RuntimeWorkFinished { work_id, .. }
                | SessionEventKind::RuntimeWorkCancelRequested { work_id, .. } => {
                    self.memory_running_turns.remove(&work_id.to_string());
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Write the manifest now if any deferred activity-only refresh is pending.
    async fn flush_deferred_manifest(&mut self) {
        let Some(store) = &self.store else {
            return;
        };
        let summary = self.state.summary();
        let identity = ManifestSummaryIdentity::from_summary(&summary);
        if self.last_manifest_summary.as_ref() == Some(&identity) {
            return;
        }
        if store.write_session_manifest(summary).await.is_ok() {
            store
                .metrics()
                .increment_counter("session.manifest.write_total");
            self.last_manifest_summary = Some(identity);
        }
    }

    /// Refresh the disposable `manifest.json` display cache and enqueue the catalog update.
    ///
    /// `manifest.json` mirrors the session summary for discovery when the catalog is unavailable.
    /// Most appends (assistant deltas, tool lifecycle, usage) change only `updated_at_ms`, and
    /// rewriting the file for each one is a blocking write+rename on the append hot path. The
    /// manifest is therefore rewritten when any display field other than activity time changes,
    /// when the activity time has drifted by more than [`MANIFEST_ACTIVITY_REFRESH_INTERVAL_MS`],
    /// or on ownership release (see [`Self::flush_deferred_manifest`]), so it converges shortly
    /// after activity stops without costing a write per event. The catalog coordinator coalesces
    /// its own updates independently.
    async fn update_manifest_and_schedule_catalog(&mut self) {
        let Some(store) = &self.store else {
            return;
        };
        let summary = self.state.summary();
        let identity = ManifestSummaryIdentity::from_summary(&summary);
        let stale = match &self.last_manifest_summary {
            None => true,
            Some(last) => {
                last.display != identity.display
                    || summary.updated_at_ms.saturating_sub(last.updated_at_ms)
                        >= MANIFEST_ACTIVITY_REFRESH_INTERVAL_MS
            }
        };
        if stale {
            if let Err(error) = store.write_session_manifest(summary.clone()).await {
                store
                    .metrics()
                    .increment_counter("session.manifest.write_error_total");
                tracing::warn!(target: "bcode_session::manifest", %error, "failed to write session manifest");
            } else {
                store
                    .metrics()
                    .increment_counter("session.manifest.write_total");
                self.last_manifest_summary = Some(identity);
            }
        } else {
            store
                .metrics()
                .increment_counter("session.manifest.write_skipped_total");
        }
        store.schedule_catalog_summary(summary).await;
    }

    async fn submission_queue_status(
        &mut self,
    ) -> Result<bcode_session_models::SubmissionQueueStatus, SessionError> {
        let oldest = if let Some(db) = self.existing_session_db().await? {
            db.submission_queue_head().await?
        } else {
            let mut visible = self
                .memory_queue_visible
                .values()
                .filter_map(|id| self.memory_submissions.get(id));
            visible
                .clone()
                .find(|record| record.status != bcode_session_models::SubmissionStatus::Pending)
                .or_else(|| visible.next())
                .cloned()
        };
        Ok(crate::submission::submission_queue_status_from_oldest(
            oldest,
        ))
    }

    async fn check_recovery_retry(
        &mut self,
        kind: &SessionEventKind,
    ) -> Result<Option<bcode_session_models::SubmissionRecoveryResult>, SessionError> {
        let invalid = || {
            SessionError::EventSerialization(
                "conflicting or unavailable submission recovery".into(),
            )
        };
        let (SessionEventKind::SubmissionRecoveryAuthorized {
            submission_id: id, ..
        }
        | SessionEventKind::SubmissionPendingCancelled {
            submission_id: id, ..
        }) = kind
        else {
            return Err(invalid());
        };
        let operation_id = crate::submission::recovery_identity(kind).ok_or_else(invalid)?;
        let (record, retry) = if let Some(db) = self.existing_session_db().await? {
            (
                db.submission(id).await?,
                db.submission_recovery_operation(operation_id).await?,
            )
        } else {
            (
                self.memory_submissions.get(id).cloned(),
                self.memory_recovery_operations.get(operation_id).cloned(),
            )
        };
        crate::submission::evaluate_recovery_retry(record, retry, kind)
    }

    async fn recovery_mutation_retry(
        &mut self,
        prior: Option<bcode_session_models::SubmissionRecord>,
        kind: &SessionEventKind,
    ) -> Result<Option<bcode_session_models::SubmissionRecord>, SessionError> {
        let invalid =
            || SessionError::EventSerialization("conflicting or unavailable submission".into());
        let prior = prior.ok_or_else(invalid)?;
        crate::submission::validate_recovery_owner(&prior)?;
        let operation_id = crate::submission::recovery_identity(kind).ok_or_else(invalid)?;
        let retry = if let Some(db) = self.existing_session_db().await? {
            db.submission_recovery_operation(operation_id).await?
        } else {
            self.memory_recovery_operations.get(operation_id).cloned()
        };
        if let Some((retry, original_record)) = retry {
            return if &retry == kind {
                Ok(Some(original_record))
            } else {
                Err(invalid())
            };
        }
        Ok(None)
    }

    async fn projected_submission_after_mutation(
        &mut self,
        id: &bcode_session_models::SubmissionId,
    ) -> Result<bcode_session_models::SubmissionRecord, SessionError> {
        let invalid =
            || SessionError::EventSerialization("conflicting or unavailable submission".into());
        let record = if self.store.is_none() {
            self.memory_submissions
                .get(id)
                .cloned()
                .ok_or_else(invalid)?
        } else {
            self.existing_session_db()
                .await?
                .ok_or_else(invalid)?
                .submission(id)
                .await?
                .ok_or_else(invalid)?
        };
        Ok(record)
    }

    async fn mutate_submission(
        &mut self,
        mutation: SubmissionMutation,
        timestamp_ms: u64,
    ) -> Result<(bcode_session_models::SubmissionRecord, Option<SessionEvent>), SessionError> {
        use bcode_session_models::{SessionEventKind, SubmissionStatus};
        let invalid =
            || SessionError::EventSerialization("conflicting or unavailable submission".into());
        let id = match &mutation {
            SubmissionMutation::Recover(kind) => match kind.as_ref() {
                SessionEventKind::SubmissionRecoveryAuthorized { submission_id, .. }
                | SessionEventKind::SubmissionPendingCancelled { submission_id, .. } => {
                    submission_id.clone()
                }
                _ => return Err(invalid()),
            },
            SubmissionMutation::Accept(value) => value.id.clone(),
            SubmissionMutation::Activate(id)
            | SubmissionMutation::Cancel(id)
            | SubmissionMutation::Observe(id, _) => id.clone(),
        };
        let prior = if let Some(db) = self.existing_session_db().await? {
            db.submission(&id).await?
        } else {
            self.memory_submissions.get(&id).cloned()
        };
        let has_work = match (&mutation, &prior) {
            (SubmissionMutation::Accept(submission), _) => submission.work.is_some(),
            (_, prior) => prior
                .as_ref()
                .is_some_and(|record| record.submission.work.is_some()),
        };
        let kind = match mutation {
            SubmissionMutation::Recover(kind) => {
                if let Some(record) = self.recovery_mutation_retry(prior, &kind).await? {
                    return Ok((record, None));
                }
                *kind
            }

            SubmissionMutation::Accept(mut submission) => {
                if let Some(prior) = prior {
                    submission.client_id = prior.submission.client_id;
                    return if prior.submission == *submission {
                        Ok((prior, None))
                    } else {
                        Err(invalid())
                    };
                }
                SessionEventKind::SubmissionAccepted {
                    submission: *submission,
                }
            }
            SubmissionMutation::Activate(_) => {
                let prior = prior.ok_or_else(invalid)?;
                match prior.status {
                    SubmissionStatus::Activated { .. } => return Ok((prior, None)),
                    SubmissionStatus::Cancelled { .. } => return Err(invalid()),
                    SubmissionStatus::Pending => {}
                }
                let submission = prior.submission;
                SessionEventKind::SubmissionActivated {
                    submission_id: id.clone(),
                    turn_id: submission.target.turn_id().clone(),
                    client_id: submission.client_id,
                    text: submission.text,
                    admission: submission.admission,
                }
            }
            SubmissionMutation::Observe(_, issue) => {
                let prior = prior.ok_or_else(invalid)?;
                if prior.status != SubmissionStatus::Pending {
                    return Err(invalid());
                }
                if prior
                    .context_observation
                    .as_ref()
                    .is_some_and(|observation| observation.issue == issue)
                {
                    return Ok((prior, None));
                }
                SessionEventKind::SubmissionContextObserved {
                    submission_id: id.clone(),
                    issue,
                }
            }
            SubmissionMutation::Cancel(_) => {
                let prior = prior.ok_or_else(invalid)?;
                match prior.status {
                    SubmissionStatus::Cancelled { .. } => return Ok((prior, None)),
                    SubmissionStatus::Activated { .. } => return Err(invalid()),
                    SubmissionStatus::Pending => {}
                }
                SessionEventKind::SubmissionCancelled {
                    submission_id: id.clone(),
                }
            }
        };
        let kind = recorded_submission_event(kind, has_work).ok_or_else(invalid)?;
        let event = self.append_event(kind, None, timestamp_ms).await?;
        let record = self.projected_submission_after_mutation(&id).await?;
        Ok((record, Some(event)))
    }

    /// The receipt recorded for an idempotent queued-turn admission and the event it accepted.
    async fn prior_turn_receipt(
        &mut self,
        producer: &str,
        key: &str,
    ) -> Result<Option<(bcode_session_models::TurnReceipt, Option<SessionEvent>)>, SessionError>
    {
        Ok(if let Some(db) = self.existing_session_db().await? {
            if let Some(receipt) = db.turn_receipt(producer, key).await? {
                let event = db
                    .accepted_turn_event(receipt.accepted_event_sequence)
                    .await?;
                Some((receipt, event))
            } else {
                None
            }
        } else {
            self.state
                .turn_receipts
                .get(&(producer.to_owned(), key.to_owned()))
                .cloned()
                .map(|receipt| {
                    let event = self
                        .state
                        .events
                        .as_ref()
                        .and_then(|events| {
                            usize::try_from(receipt.accepted_event_sequence)
                                .ok()
                                .and_then(|index| events.get(index))
                        })
                        .cloned();
                    (receipt, event)
                })
        })
    }

    async fn admit_queued_turn(
        &mut self,
        client_id: ClientId,
        text: String,
        admission: bcode_session_models::TurnAdmissionMetadata,
        descriptor: Option<bcode_session_models::SubmissionExecutionDescriptor>,
        timestamp_ms: u64,
    ) -> Result<TurnAdmissionResult, SessionError> {
        use bcode_session_models::{
            PromptSubmission, SubmissionId, SubmissionPlacement, SubmissionTarget, TurnAdmission,
            TurnReceipt,
        };
        admission.validate_durable()?;
        self.ensure_ownership()?;
        if self.store.is_some() {
            self.ensure_session_db_for_write().await?;
            self.refresh_state_from_db_for_write().await?;
        }
        if let Some((producer, key)) = admission.idempotency_identity() {
            let prior = self.prior_turn_receipt(producer, key).await?;
            if let Some((receipt, event)) = prior {
                let matches = event.is_some_and(|event| match event.kind {
                    SessionEventKind::UserMessage {
                        text: prior,
                        admission: prior_admission,
                        ..
                    } => prior == text && prior_admission == admission && descriptor.is_none(),
                    SessionEventKind::SubmissionAccepted { submission } => {
                        submission.execution_descriptor.as_deref() == descriptor.as_ref()
                            && submission.text == text
                            && submission.admission == admission
                            && submission.target
                                == (SubmissionTarget::OwnTurn {
                                    turn_id: receipt.turn_id.clone(),
                                })
                    }
                    _ => false,
                });
                if !matches {
                    return Err(SessionError::EventSerialization(
                        "conflicting queued turn idempotency identity".into(),
                    ));
                }
                return Ok(TurnAdmissionResult {
                    admission: TurnAdmission::Existing(receipt),
                    events: Vec::new(),
                });
            }
        }
        let receipt =
            TurnReceipt::from_accepted_event(self.state.summary.id, self.state.next_sequence);
        let submission = PromptSubmission {
            execution_descriptor: descriptor.map(Box::new),
            id: SubmissionId::for_queued_turn(&receipt.turn_id),
            client_id,
            text,
            admission: admission.clone(),
            requested_placement: SubmissionPlacement::FollowUp,
            target: SubmissionTarget::OwnTurn {
                turn_id: receipt.turn_id.clone(),
            },
            redirected_from: None,
            steering_refusal: None,
            work: None,
        };
        let event = self
            .append_event(
                SessionEventKind::SubmissionAccepted { submission },
                None,
                timestamp_ms,
            )
            .await?;
        if let Some((producer, key)) = admission.idempotency_identity() {
            self.state
                .turn_receipts
                .insert((producer.to_owned(), key.to_owned()), receipt.clone());
        }
        Ok(TurnAdmissionResult {
            admission: TurnAdmission::Accepted(receipt),
            events: vec![event],
        })
    }

    async fn append_user_message(
        &mut self,
        client_id: ClientId,
        text: String,
        admission: bcode_session_models::TurnAdmissionMetadata,
        activity_timestamp_ms: u64,
    ) -> Result<TurnAdmissionResult, SessionError> {
        admission.validate_durable()?;
        if let Some((producer, idempotency_key)) = admission.idempotency_identity() {
            let identity = (producer.to_owned(), idempotency_key.to_owned());
            if let Some(receipt) = self.state.turn_receipts.get(&identity) {
                return Ok(TurnAdmissionResult {
                    admission: bcode_session_models::TurnAdmission::Existing(receipt.clone()),
                    events: Vec::new(),
                });
            }
            if let Some(db) = self.existing_session_db().await?
                && let Some(receipt) = db.turn_receipt(producer, idempotency_key).await?
            {
                self.state.turn_receipts.insert(identity, receipt.clone());
                return Ok(TurnAdmissionResult {
                    admission: bcode_session_models::TurnAdmission::Existing(receipt),
                    events: Vec::new(),
                });
            }
        }
        let mut events = Vec::new();
        let event = self
            .append_event(
                SessionEventKind::UserMessage {
                    client_id,
                    text,
                    admission: admission.clone(),
                },
                None,
                activity_timestamp_ms,
            )
            .await?;
        let receipt = bcode_session_models::TurnReceipt::from_accepted_event(
            event.session_id,
            event.sequence,
        );
        if let Some((producer, idempotency_key)) = admission.idempotency_identity() {
            self.state.turn_receipts.insert(
                (producer.to_owned(), idempotency_key.to_owned()),
                receipt.clone(),
            );
        }
        events.push(event);
        Ok(TurnAdmissionResult {
            admission: bcode_session_models::TurnAdmission::Accepted(receipt),
            events,
        })
    }

    const fn attach_mode_label(mode: &AttachMode) -> &'static str {
        match mode {
            AttachMode::Full => "full",
            AttachMode::Recent { .. } => "recent",
            AttachMode::ProjectionWindow { .. } => "projection_window",
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn attach(
        &mut self,
        client_id: ClientId,
        mode: AttachMode,
        queued_at: Instant,
    ) -> Result<SessionAttachment, SessionError> {
        self.ensure_ownership()?;
        let total_started_at = Instant::now();
        let metrics = self.store.as_ref().map(SessionStoreExecutor::metrics);
        if let Some(metrics) = &metrics {
            let mut labels = bcode_metrics::MetricLabels::new();
            labels.insert("mode".to_owned(), Self::attach_mode_label(&mode).to_owned());
            metrics.add_counter_with_labels("session.actor.attach.total", 1, labels.clone());
            metrics.record_histogram_with_labels(
                "session.actor.attach.queue_wait_duration_ms",
                elapsed_ms(queued_at),
                labels,
            );
        }
        let writable_started_at = Instant::now();
        if let Some(metrics) = &metrics {
            metrics.record_histogram(
                "session.actor.attach.ensure_writable_duration_ms",
                elapsed_ms(writable_started_at),
            );
        }
        let history_started_at = Instant::now();
        let history = match mode {
            AttachMode::Full => self.history().await?,
            AttachMode::Recent { limit } => {
                if let Some(metrics) = &metrics {
                    metrics
                        .record_histogram("session.actor.attach.recent_limit", usize_to_u64(limit));
                }
                if let Some(history) = self.recent_history_from_db(limit).await? {
                    history
                } else if self.store.is_some() {
                    return Err(SessionError::NotFound(self.state.summary.id));
                } else {
                    self.history()
                        .await?
                        .into_iter()
                        .rev()
                        .take(limit)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect()
                }
            }
            AttachMode::ProjectionWindow { history } => history,
        };
        if let Some(metrics) = &metrics {
            metrics.record_histogram(
                "session.actor.attach.history_duration_ms",
                elapsed_ms(history_started_at),
            );
            metrics.record_histogram(
                "session.actor.attach.history_event_count",
                usize_to_u64(history.len()),
            );
        }
        let input_history_started_at = Instant::now();
        let input_history = self
            .input_history_window(None, InputHistoryLimits::ATTACH)
            .await?;
        let usage_summary = self.session_usage_summary().await?;
        if let Some(metrics) = &metrics {
            metrics.record_histogram(
                "session.actor.attach.input_history_duration_ms",
                elapsed_ms(input_history_started_at),
            );
            metrics.record_histogram(
                "session.actor.attach.input_history_entry_count",
                usize_to_u64(input_history.entries.len()),
            );
        }
        let subscribe_started_at = Instant::now();
        self.state.clients.insert(client_id);
        self.state.summary.client_count = self.state.clients.len();
        let events = self.state.sender.subscribe();
        if let Some(metrics) = &metrics {
            metrics.record_histogram(
                "session.actor.attach.subscribe_duration_ms",
                elapsed_ms(subscribe_started_at),
            );
        }
        let session = self.state.summary();
        if let Some(metrics) = &metrics {
            metrics.record_histogram(
                "session.actor.attach.total_duration_ms",
                elapsed_ms(total_started_at),
            );
        }
        Ok(SessionAttachment {
            session,
            history,
            input_history: input_history.entries,
            input_history_older_before: input_history.older_before,
            usage_summary,
            live_checkpoints: self.state.live_text_checkpoints.values().cloned().collect(),
            events,
            live_events: self.state.live_events.subscribe(),
        })
    }

    fn subscribe_events(&self) -> SessionEventReceivers {
        (
            self.state.summary(),
            self.state.sender.subscribe(),
            self.state.live_events.subscribe(),
        )
    }

    async fn detach(&mut self, client_id: ClientId) -> bool {
        if self.state.clients.remove(&client_id) {
            self.state.summary.client_count = self.state.clients.len();
            self.refresh_snapshot();
            if self.state.clients.is_empty() && !self.has_ownership_guards() {
                let _ = self.release_idle_resources().await;
            }
            return true;
        }
        false
    }

    async fn history(&mut self) -> Result<Vec<SessionEvent>, SessionError> {
        if let Some(db) = self.existing_session_db().await? {
            return Ok(db.all_events().await?);
        }
        if let Some(events) = &self.state.events {
            return Ok(events.clone());
        }
        if self.store.is_some() {
            return Err(SessionError::NotFound(self.state.summary.id));
        }
        Err(SessionError::NotFound(self.state.summary.id))
    }

    async fn history_page(
        &mut self,
        query: SessionHistoryQuery,
    ) -> Result<SessionHistoryPage, SessionError> {
        if let Some(db) = self.existing_session_db().await? {
            return Ok(db.history_page(query).await?);
        }
        if let Some(events) = &self.state.events {
            return history_page_from_events(self.state.summary.id, events, query);
        }
        Err(SessionError::NotFound(self.state.summary.id))
    }

    async fn history_around(
        &mut self,
        query: SessionHistoryAroundQuery,
    ) -> Result<SessionHistoryWindow, SessionError> {
        if let Some(db) = self.existing_session_db().await? {
            return Ok(db.history_around(query).await?);
        }
        if let Some(events) = &self.state.events {
            return history_around_from_events(self.state.summary.id, events, query);
        }
        Err(SessionError::NotFound(self.state.summary.id))
    }

    async fn inspection_page(
        &mut self,
        query: SessionInspectionQuery,
    ) -> Result<SessionInspectionPage, SessionError> {
        if let Some(db) = self.existing_session_db().await? {
            return Ok(db.inspection_page(query).await?);
        }
        Err(SessionError::DbUnavailable(self.state.summary.id))
    }

    async fn projection_window(
        &mut self,
        request: ProjectionWindowRequest,
    ) -> Result<ProjectionWindow, SessionError> {
        if matches!(request.anchor, ProjectionWindowAnchor::Latest) {
            return Err(SessionError::UnsupportedProjectionWindow);
        }
        if self.store.is_some() || self.state.events.is_some() {
            return self.projection_window_from_bounded_events(&request).await;
        }
        Err(SessionError::NotFound(self.state.summary.id))
    }

    async fn projection_window_from_bounded_events(
        &mut self,
        request: &ProjectionWindowRequest,
    ) -> Result<ProjectionWindow, SessionError> {
        let max_events = request
            .limits
            .max_events_scanned
            .clamp(1, bcode_session_models::MAX_SESSION_HISTORY_READ_EVENTS);
        let (direction, cursor) = match request.anchor {
            ProjectionWindowAnchor::BeforeSequence(sequence) => (
                SessionHistoryDirection::Backward,
                Some(SessionHistoryCursor {
                    sequence: sequence.saturating_sub(1),
                }),
            ),
            ProjectionWindowAnchor::AfterSequence(sequence) => (
                SessionHistoryDirection::Forward,
                Some(SessionHistoryCursor {
                    sequence: sequence.saturating_add(1),
                }),
            ),
            ProjectionWindowAnchor::AroundSequence(sequence) => {
                let half_scan = u64::try_from(max_events / 2).unwrap_or(u64::MAX);
                (
                    SessionHistoryDirection::Forward,
                    Some(SessionHistoryCursor {
                        sequence: sequence.saturating_sub(half_scan),
                    }),
                )
            }
            ProjectionWindowAnchor::Latest => {
                return Err(SessionError::UnsupportedProjectionWindow);
            }
        };
        let query = SessionHistoryQuery {
            cursor,
            limit: max_events,
            direction,
        };
        let (events, first_event_sequence, last_event_sequence) =
            if let Some(db) = self.existing_session_db().await? {
                (
                    db.history_page(query).await?.events,
                    db.first_event_sequence().await?,
                    db.last_event_sequence().await?,
                )
            } else if let Some(all_events) = &self.state.events {
                (
                    history_page_from_events(self.state.summary.id, all_events, query)?.events,
                    all_events.first().map(|event| event.sequence),
                    all_events.last().map(|event| event.sequence),
                )
            } else {
                return Err(SessionError::NotFound(self.state.summary.id));
            };
        crate::projection::projection_window_from_events_with_source_bounds(
            &events,
            first_event_sequence,
            last_event_sequence,
            request,
        )
        .ok_or(SessionError::UnsupportedProjectionWindow)
    }

    async fn events_range(
        &mut self,
        start_sequence: u64,
        end_sequence: u64,
        max_events: usize,
    ) -> Result<Vec<SessionEvent>, SessionError> {
        if let Some(db) = self.existing_session_db().await? {
            return Ok(db
                .events_range(start_sequence, end_sequence, max_events)
                .await?);
        }
        if let Some(events) = &self.state.events {
            return Ok(select_event_range_from_events(
                events,
                start_sequence,
                end_sequence,
                max_events,
            ));
        }
        if self.store.is_some() {
            return Err(SessionError::NotFound(self.state.summary.id));
        }
        Err(SessionError::NotFound(self.state.summary.id))
    }

    async fn latest_event_of_type(
        &mut self,
        event_type: &str,
    ) -> Result<Option<SessionEvent>, SessionError> {
        if let Some(db) = self.existing_session_db().await? {
            return Ok(db.latest_event_of_type(event_type).await?);
        }
        if let Some(events) = &self.state.events {
            return Ok(events
                .iter()
                .rev()
                .find(|event| {
                    bcode_session_models::persisted_session_event_kind_name(&event.kind)
                        == event_type
                })
                .cloned());
        }
        Err(SessionError::NotFound(self.state.summary.id))
    }

    async fn recent_history_from_db(
        &mut self,
        limit: usize,
    ) -> Result<Option<Vec<SessionEvent>>, SessionError> {
        let Some(db) = self.existing_session_db().await? else {
            return Ok(None);
        };
        let latest = db.last_event_sequence().await?.unwrap_or_default();
        let max_events = 2_048usize;
        let start = latest.saturating_sub(
            u64::try_from(max_events)
                .unwrap_or(u64::MAX)
                .saturating_sub(1),
        );
        let events = db.events_range(start, latest, max_events).await?;
        let request = ProjectionWindowRequest {
            projection: bcode_session_models::SessionProjectionKind::Transcript,
            anchor: ProjectionWindowAnchor::Latest,
            direction: bcode_session_models::ProjectionWindowDirection::Backward,
            target: bcode_session_models::ProjectionWindowTarget {
                min_items: Some(limit.max(1)),
                min_estimated_rows: None,
                min_bytes: None,
                width_columns: None,
            },
            limits: bcode_session_models::ProjectionWindowLimits {
                max_items: limit.max(1),
                max_bytes: 512 * 1024,
                max_events_scanned: 2_048,
            },
        };
        let window = crate::projection::projection_window_from_events_with_source_bounds(
            &events,
            db.first_event_sequence().await?,
            db.last_event_sequence().await?,
            &request,
        )
        .ok_or(SessionError::UnsupportedProjectionWindow)?;
        let Some(range) = window.source_range else {
            return Ok(Some(Vec::new()));
        };
        Ok(Some(
            db.events_range(
                range.start_sequence,
                range.end_sequence,
                request.limits.max_events_scanned,
            )
            .await?,
        ))
    }

    async fn glance_projection(
        &mut self,
    ) -> Result<bcode_session_models::SessionGlanceProjection, SessionError> {
        if let Some(db) = self.existing_session_db().await? {
            return db.glance_projection().await.map_err(SessionError::from);
        }
        if self.store.is_some() {
            return Err(SessionError::DbUnavailable(self.state.summary.id));
        }
        Ok(bcode_session_models::SessionGlanceProjection {
            provider_plugin_id: self.state.current_provider.clone(),
            model_id: self.state.current_model.clone(),
            usage: Some(crate::glance::glance_usage(&self.memory_usage)),
            preview: self
                .state
                .events
                .as_deref()
                .and_then(crate::glance::preview_from_events),
            work: self
                .state
                .events
                .as_deref()
                .map_or_default(crate::glance_work::from_events),
            issues: Vec::new(),
        })
    }

    async fn session_usage_summary(
        &mut self,
    ) -> Result<bcode_session_models::SessionUsageSummary, SessionError> {
        let expected_last_sequence = self.state.next_sequence.saturating_sub(1);
        if let Some(db) = self.existing_session_db().await? {
            return db.session_usage_summary().await.map_err(SessionError::from);
        }
        if self.store.is_none() {
            let mut summary = self.memory_usage.clone();
            summary.through_sequence = Some(expected_last_sequence);
            return Ok(summary);
        }
        Err(SessionError::ProjectionStale {
            session_id: self.state.summary.id,
            projection: "session_usage",
            checkpoint: None,
            expected: expected_last_sequence,
        })
    }

    /// The active skills at the canonical tail.
    ///
    /// The loaded set answers while it reflects the tail. It does not when another daemon
    /// appended while this one had released the session, or when only the catalog summary is
    /// loaded. The projection answers then, and when no set could be loaded.
    async fn active_skills(
        &mut self,
    ) -> Result<BTreeMap<bcode_skill_models::SkillId, u64>, SessionError> {
        let loaded_through = self.state.next_sequence.checked_sub(1);
        let loaded = self.state.active_skills.clone();
        if let Some(db) = self.existing_session_db().await? {
            return match loaded {
                Some(active) if db.last_event_sequence().await? == loaded_through => Ok(active),
                _ => Ok(db.active_skill_activations().await?),
            };
        }
        loaded
            .filter(|_| self.store.is_none())
            .ok_or(SessionError::NotFound(self.state.summary.id))
    }

    /// The last model change that no skill made.
    async fn last_model_choice(&mut self) -> Result<Option<SessionEvent>, SessionError> {
        if let Some(db) = self.existing_session_db().await? {
            return Ok(db.last_model_choice().await?);
        }
        if let Some(events) = &self.state.events {
            return Ok(events
                .iter()
                .rev()
                .find(|event| crate::db_model_choice::is_choice(&event.kind))
                .cloned());
        }
        Err(SessionError::NotFound(self.state.summary.id))
    }

    /// The database, once its input history is known to reach the canonical tail.
    async fn input_history_db(&mut self) -> Result<Option<SessionDatabaseRead<'_>>, SessionError> {
        let session_id = self.state.summary.id;
        let expected = self.state.next_sequence.saturating_sub(1);
        let Some(db) = self.existing_session_db().await? else {
            return Ok(None);
        };
        let checkpoint = db
            .materialized_projection_checkpoint(MaterializedProjection::InputHistory)
            .await?;
        if checkpoint.is_some_and(|checkpoint| checkpoint >= expected) {
            return Ok(Some(db));
        }
        Err(SessionError::ProjectionStale {
            session_id,
            projection: "input_history",
            checkpoint,
            expected,
        })
    }

    /// The input history of a session without storage.
    fn memory_input_history(&self) -> Result<Vec<SessionInputHistoryEntry>, SessionError> {
        self.state
            .events
            .as_deref()
            .map(input_history_from_events)
            .ok_or(SessionError::NotFound(self.state.summary.id))
    }

    async fn input_history(&mut self) -> Result<Vec<SessionInputHistoryEntry>, SessionError> {
        if let Some(db) = self.input_history_db().await? {
            return Ok(db.input_history().await?);
        }
        self.memory_input_history()
    }

    async fn input_history_page(
        &mut self,
        before_sequence: Option<u64>,
        limit: usize,
    ) -> Result<Vec<SessionInputHistoryEntry>, SessionError> {
        if let Some(db) = self.input_history_db().await? {
            return Ok(db.input_history_page(before_sequence, limit).await?);
        }
        Ok(self
            .memory_input_history()?
            .into_iter()
            .rev()
            .filter(|entry| before_sequence.is_none_or(|before| entry.sequence < before))
            .take(limit)
            .collect())
    }

    async fn input_history_window(
        &mut self,
        before: Option<u64>,
        limits: InputHistoryLimits,
    ) -> Result<SessionInputHistoryPage, SessionError> {
        if let Some(db) = self.input_history_db().await? {
            return Ok(db.input_history_window(before, limits).await?);
        }
        let mut entries = self.memory_input_history()?;
        entries.retain(|entry| before.is_none_or(|before| entry.sequence < before));
        let sizes: Vec<_> = entries
            .iter()
            .rev()
            .map(|entry| (entry.sequence, usize_to_u64(entry.text.len())))
            .collect();
        let (count, older_before) = limits.apply(&sizes);
        entries.drain(..entries.len() - count);
        Ok(SessionInputHistoryPage {
            entries,
            older_before,
        })
    }

    async fn interrupted_recovery_work(
        &mut self,
    ) -> Result<crate::InterruptedRecoveryWork, SessionError> {
        let expected = self.state.next_sequence.saturating_sub(1);
        let Some(db) = self.existing_session_db().await? else {
            // In-memory sessions have no durable recovery projections.
            return Err(SessionError::EventSerialization(
                "durable recovery projections unavailable".into(),
            ));
        };
        for (projection, name) in [
            (MaterializedProjection::ToolRuns, "tool_runs"),
            (MaterializedProjection::RuntimeWork, "runtime_work"),
        ] {
            let checkpoint = db.materialized_projection_checkpoint(projection).await?;
            if checkpoint.is_none_or(|value| value < expected) {
                return Err(SessionError::ProjectionStale {
                    session_id: self.state.summary.id,
                    projection: name,
                    checkpoint,
                    expected,
                });
            }
        }
        Ok(crate::InterruptedRecoveryWork {
            tools: db.active_tool_runs_bounded(129).await?,
            work: db.active_runtime_work_bounded(Some(257)).await?,
        })
    }

    async fn active_tool_runs(&mut self) -> Result<Vec<crate::db::ToolRun>, SessionError> {
        let session_id = self.state.summary.id;
        let expected_last_sequence = self.state.next_sequence.saturating_sub(1);
        let Some(db) = self.existing_session_db().await? else {
            return Ok(Vec::new());
        };
        let checkpoint = db
            .materialized_projection_checkpoint(MaterializedProjection::ToolRuns)
            .await?;
        if checkpoint.is_some_and(|checkpoint| checkpoint >= expected_last_sequence) {
            return Ok(db.active_tool_runs().await?);
        }
        Err(SessionError::ProjectionStale {
            session_id,
            projection: "tool_runs",
            checkpoint,
            expected: expected_last_sequence,
        })
    }

    async fn runtime_work_by_ids(
        &mut self,
        ids: &[WorkId],
        max_bytes: usize,
    ) -> Result<Vec<crate::db::RuntimeWorkProjection>, SessionError> {
        let session_id = self.state.summary.id;
        let expected = self.state.next_sequence.saturating_sub(1);
        let Some(db) = self.existing_session_db().await? else {
            return Err(SessionError::DbUnavailable(session_id));
        };
        let checkpoint = db
            .materialized_projection_checkpoint(MaterializedProjection::RuntimeWork)
            .await?;
        if checkpoint.is_none_or(|checkpoint| checkpoint < expected) {
            return Err(SessionError::ProjectionStale {
                session_id,
                projection: "runtime_work",
                checkpoint,
                expected,
            });
        }
        Ok(db.runtime_work_by_ids(ids, max_bytes).await?)
    }

    async fn active_runtime_work(
        &mut self,
    ) -> Result<Vec<crate::db::RuntimeWorkProjection>, SessionError> {
        let session_id = self.state.summary.id;
        let expected_last_sequence = self.state.next_sequence.saturating_sub(1);
        let phase = bcode_metrics::startup::phase("session.active_work.open_existing_db");
        let result = self.existing_session_db().await;
        phase.finish_result(&result);
        let Some(db) = result? else {
            return Ok(Vec::new());
        };
        let phase = bcode_metrics::startup::phase("session.active_work.projection_checkpoint");
        let result = db
            .materialized_projection_checkpoint(MaterializedProjection::RuntimeWork)
            .await;
        phase.finish_result(&result);
        let checkpoint = result?;
        if checkpoint.is_some_and(|checkpoint| checkpoint >= expected_last_sequence) {
            let phase = bcode_metrics::startup::phase("session.active_work.select_rows");
            let result = db.active_runtime_work().await;
            phase.finish_result(&result);
            return Ok(result?);
        }
        Err(SessionError::ProjectionStale {
            session_id,
            projection: "runtime_work",
            checkpoint,
            expected: expected_last_sequence,
        })
    }

    async fn current_context_occupancy(
        &mut self,
    ) -> Result<Option<bcode_session_models::RequestContextOccupancy>, SessionError> {
        if let Some(db) = self.existing_session_db().await? {
            return Ok(db.current_context_occupancy().await?);
        }
        if self.state.events.is_some() {
            return Ok(self.state.context_occupancy.clone());
        }
        Err(SessionError::NotFound(self.state.summary.id))
    }

    async fn model_context_events(&mut self) -> Result<Vec<SessionEvent>, SessionError> {
        let started_at = Instant::now();
        let metrics = self.store.as_ref().map(SessionStoreExecutor::metrics);
        if let Some(db) = self.existing_session_db().await? {
            let events = db.model_context_events().await?;
            if let Some(metrics) = &metrics {
                metrics.record_histogram(
                    "session.actor.model_context_events.duration_ms",
                    elapsed_ms(started_at),
                );
                metrics.record_histogram(
                    "session.actor.model_context_events.event_count",
                    usize_to_u64(events.len()),
                );
            }
            return Ok(events);
        }
        if let Some(events) = &self.state.events {
            let events = model_context_events_from_history(events);
            if let Some(metrics) = &metrics {
                metrics.record_histogram(
                    "session.actor.model_context_events.duration_ms",
                    elapsed_ms(started_at),
                );
                metrics.record_histogram(
                    "session.actor.model_context_events.event_count",
                    usize_to_u64(events.len()),
                );
            }
            return Ok(events);
        }
        if self.store.is_some() {
            return Err(SessionError::NotFound(self.state.summary.id));
        }
        Err(SessionError::NotFound(self.state.summary.id))
    }

    fn set_current_agent(&mut self, agent_id: String) {
        self.state.current_agent = Some(agent_id);
        self.refresh_snapshot();
    }

    /// Store the chosen agent when no stored event selects it yet.
    async fn save_current_agent(&mut self) -> Result<(), SessionError> {
        if self.state.current_agent == self.state.saved_agent {
            return Ok(());
        }
        let (Some(store), Some(agent_id)) = (&self.store, self.state.current_agent.clone()) else {
            return Ok(());
        };
        if !crate::db::session_db_path(&store.root_path(), self.state.summary.id).exists() {
            return Ok(());
        }
        // Choosing an agent is no activity that moves the session up in a list.
        let activity = self.state.summary.updated_at_ms;
        self.append_event(SessionEventKind::AgentChanged { agent_id }, None, activity)
            .await?;
        Ok(())
    }

    fn publish_live_event(&mut self, kind: SessionLiveEventKind) -> Option<SessionLiveEvent> {
        self.update_live_text_checkpoint(&kind);
        let event = SessionLiveEvent {
            session_id: self.state.summary.id,
            kind,
        };
        self.state.live_events.publish(event)
    }

    fn retire_live_text_checkpoint_for_durable_event(&mut self, kind: &SessionEventKind) {
        match kind {
            SessionEventKind::AssistantResponseSegment {
                turn_id,
                segment_id,
                ..
            } => {
                let key = LiveTextStreamKey::Assistant {
                    turn_id: turn_id.clone(),
                    segment_id: segment_id.clone(),
                };
                self.retire_live_text_checkpoint_with_tombstone(key);
            }
            SessionEventKind::AssistantReasoningActivity { turn_id, activity } => {
                for part in &activity.parts {
                    let key = LiveTextStreamKey::Reasoning {
                        turn_id: turn_id.clone(),
                        activity_id: activity.activity_id.clone(),
                        part_id: part.part_id.clone(),
                    };
                    self.retire_live_text_checkpoint_with_tombstone(key);
                }
            }
            SessionEventKind::ExternalHarnessOperation { operation } => {
                // A durable native segment supersedes its transient live stream. Keys come from
                // the shared harness stream identity, exactly as the daemon published them.
                for key in external_harness_durable_stream_keys(operation) {
                    self.retire_live_text_checkpoint_with_tombstone(key);
                }
                // Streams that never receive a durable segment (interrupted, aborted, lost
                // with the connection) end with the native turn or transport.
                if let Some(generation) = external_harness_live_streams_ended(operation) {
                    self.retire_harness_generation_live_text(generation);
                }
            }
            SessionEventKind::ModelTurnFinished { turn_id, .. } => {
                self.state
                    .live_text_checkpoints
                    .retain(|key, _| key.turn_id() != turn_id);
                self.state
                    .live_text_checkpoint_order
                    .retain(|key| key.turn_id() != turn_id);
                self.state
                    .live_text_tombstones
                    .retain(|key, _| key.turn_id() != turn_id);
                self.state
                    .live_text_tombstone_order
                    .retain(|key| key.turn_id() != turn_id);
            }
            _ => {}
        }
    }

    /// Retire, with tombstones, every live checkpoint published for one harness generation.
    fn retire_harness_generation_live_text(&mut self, generation: u64) {
        let prefix = bcode_harness_models::harness_stream_turn_prefix(generation);
        let keys: Vec<_> = self
            .state
            .live_text_checkpoints
            .keys()
            .filter(|key| key.turn_id().starts_with(&prefix))
            .cloned()
            .collect();
        for key in keys {
            self.retire_live_text_checkpoint_with_tombstone(key);
        }
    }

    fn retire_live_text_checkpoint_with_tombstone(&mut self, key: LiveTextStreamKey) {
        let (generation, revision) = self
            .state
            .live_text_checkpoints
            .get(&key)
            .and_then(live_text_event_update)
            .map_or((0, 0), |update| (update.generation, update.revision));
        self.retire_live_text_checkpoint(&key);
        self.insert_live_text_tombstone(key, generation, revision);
    }

    fn retire_live_text_checkpoint(&mut self, key: &LiveTextStreamKey) {
        self.state.live_text_checkpoints.remove(key);
        self.state
            .live_text_checkpoint_order
            .retain(|item| item != key);
    }

    fn insert_live_text_tombstone(
        &mut self,
        key: LiveTextStreamKey,
        generation: u64,
        revision: u64,
    ) {
        if !self.state.live_text_tombstones.contains_key(&key) {
            self.state.live_text_tombstone_order.push(key.clone());
        }
        self.state
            .live_text_tombstones
            .insert(key, (generation, revision));
        while self.state.live_text_tombstones.len() > MAX_ACTIVE_TEXT_STREAM_TOMBSTONES {
            let Some(oldest) = self.state.live_text_tombstone_order.first().cloned() else {
                break;
            };
            self.state.live_text_tombstone_order.remove(0);
            self.state.live_text_tombstones.remove(&oldest);
        }
    }

    #[allow(clippy::too_many_lines)] // One actor-owned reducer keeps bounds and lifecycle transitions atomic.
    fn update_live_text_checkpoint(&mut self, kind: &SessionLiveEventKind) {
        use bcode_session_models::{TextStreamOperation, TextStreamUpdate};

        let (key, update) = match kind {
            SessionLiveEventKind::AssistantTextStreamUpdated {
                turn_id,
                segment_id,
                update,
                ..
            } => (
                LiveTextStreamKey::Assistant {
                    turn_id: turn_id.clone(),
                    segment_id: segment_id.clone(),
                },
                update,
            ),
            SessionLiveEventKind::AssistantReasoningTextStreamUpdated {
                turn_id,
                activity_id,
                part_id,
                update,
                ..
            } => (
                LiveTextStreamKey::Reasoning {
                    turn_id: turn_id.clone(),
                    activity_id: activity_id.clone(),
                    part_id: part_id.clone(),
                },
                update,
            ),
            _ => return,
        };

        if let Some((terminal_generation, _)) = self.state.live_text_tombstones.get(&key).copied() {
            if update.generation <= terminal_generation {
                return;
            }
            self.state.live_text_tombstones.remove(&key);
            self.state
                .live_text_tombstone_order
                .retain(|item| item != &key);
        }
        if let Some(current_generation) = self
            .state
            .live_text_checkpoints
            .get(&key)
            .and_then(live_text_event_update)
            .map(|update| update.generation)
        {
            if update.generation < current_generation {
                return;
            }
            if update.generation > current_generation {
                self.retire_live_text_checkpoint(&key);
            }
        }
        if matches!(update.operation, TextStreamOperation::Terminal { .. }) {
            self.retire_live_text_checkpoint(&key);
            self.insert_live_text_tombstone(key, update.generation, update.revision);
            return;
        }
        let (mut text, mut start_offset, mut total_bytes, mut truncated) = self
            .state
            .live_text_checkpoints
            .get(&key)
            .and_then(live_text_event_update)
            .and_then(|update| match &update.operation {
                TextStreamOperation::Checkpoint {
                    start_offset,
                    text,
                    total_bytes,
                    truncated,
                } => Some((text.clone(), *start_offset, *total_bytes, *truncated)),
                _ => None,
            })
            .unwrap_or_default();
        match &update.operation {
            TextStreamOperation::Append {
                expected_offset,
                text: appended,
            } if *expected_offset == total_bytes => {
                text.push_str(appended);
                total_bytes = total_bytes.saturating_add(appended.len());
            }
            TextStreamOperation::Checkpoint {
                start_offset: checkpoint_start,
                text: checkpoint_text,
                total_bytes: checkpoint_total,
                truncated: checkpoint_truncated,
            } => {
                text.clone_from(checkpoint_text);
                start_offset = *checkpoint_start;
                total_bytes = *checkpoint_total;
                truncated = *checkpoint_truncated;
            }
            _ => return,
        }
        let (retained, omitted) = bounded_text_suffix(&text, MAX_ACTIVE_TEXT_STREAM_BYTES_PER_KEY);
        start_offset = start_offset.saturating_add(omitted);
        truncated |= omitted != 0;
        let checkpoint_update = TextStreamUpdate {
            generation: update.generation,
            first_revision: update.revision,
            revision: update.revision,
            operation: TextStreamOperation::Checkpoint {
                start_offset,
                text: retained.to_owned(),
                total_bytes,
                truncated,
            },
        };
        let checkpoint_kind = match kind {
            SessionLiveEventKind::AssistantTextStreamUpdated {
                output_position,
                turn_id,
                segment_id,
                segment_order,
                ..
            } => SessionLiveEventKind::AssistantTextStreamUpdated {
                output_position: *output_position,
                turn_id: turn_id.clone(),
                segment_id: segment_id.clone(),
                segment_order: *segment_order,
                update: checkpoint_update,
            },
            SessionLiveEventKind::AssistantReasoningTextStreamUpdated {
                output_position,
                turn_id,
                activity_id,
                activity_order,
                part_id,
                kind,
                role,
                part_order,
                ..
            } => SessionLiveEventKind::AssistantReasoningTextStreamUpdated {
                output_position: *output_position,
                turn_id: turn_id.clone(),
                activity_id: activity_id.clone(),
                activity_order: *activity_order,
                part_id: part_id.clone(),
                kind: *kind,
                role: *role,
                part_order: *part_order,
                update: checkpoint_update,
            },
            _ => unreachable!("stream kind was matched above"),
        };
        let checkpoint = SessionLiveEvent {
            session_id: self.state.summary.id,
            kind: checkpoint_kind,
        };
        if !self.state.live_text_checkpoints.contains_key(&key) {
            self.state.live_text_checkpoint_order.push(key.clone());
        }
        self.state.live_text_checkpoints.insert(key, checkpoint);
        self.enforce_live_text_checkpoint_bounds();
    }

    fn enforce_live_text_checkpoint_bounds(&mut self) {
        while self.state.live_text_checkpoints.len() > MAX_ACTIVE_TEXT_STREAM_KEYS
            || live_text_checkpoint_bytes(&self.state.live_text_checkpoints)
                > MAX_ACTIVE_TEXT_STREAM_BYTES_PER_SESSION
        {
            let Some(oldest) = self.state.live_text_checkpoint_order.first().cloned() else {
                break;
            };
            self.state.live_text_checkpoint_order.remove(0);
            self.state.live_text_checkpoints.remove(&oldest);
        }
    }
}

const fn live_text_event_update(
    event: &SessionLiveEvent,
) -> Option<&bcode_session_models::TextStreamUpdate> {
    match &event.kind {
        SessionLiveEventKind::AssistantTextStreamUpdated { update, .. }
        | SessionLiveEventKind::AssistantReasoningTextStreamUpdated { update, .. } => Some(update),
        _ => None,
    }
}

fn live_text_checkpoint_bytes(
    checkpoints: &std::collections::BTreeMap<LiveTextStreamKey, SessionLiveEvent>,
) -> usize {
    checkpoints
        .values()
        .filter_map(live_text_event_update)
        .filter_map(|update| match &update.operation {
            bcode_session_models::TextStreamOperation::Checkpoint { text, .. } => Some(text.len()),
            _ => None,
        })
        .sum()
}

fn history_page_from_events_with_decode_budget(
    session_id: bcode_session_models::SessionId,
    events: &[SessionEvent],
    query: SessionHistoryQuery,
    budget: &mut crate::persisted::EventDecodeBudget,
) -> Result<SessionHistoryPage, crate::InitialObservationPageError> {
    let limit = query.limit.max(1);
    if limit > bcode_session_models::MAX_SESSION_HISTORY_READ_EVENTS {
        return Err(crate::InitialObservationPageError::Canonical(
            crate::db::SessionDbError::HistoryReadLimitExceeded {
                requested: limit,
                maximum: bcode_session_models::MAX_SESSION_HISTORY_READ_EVENTS,
            }
            .into(),
        ));
    }
    let backwards = matches!(query.direction, SessionHistoryDirection::Backward);
    let iter: Box<dyn Iterator<Item = &SessionEvent>> = if backwards {
        Box::new(events.iter().rev())
    } else {
        Box::new(events.iter())
    };
    let mut matching = iter.filter(|event| {
        query.cursor.is_none_or(|cursor| {
            if backwards {
                event.sequence <= cursor.sequence
            } else {
                event.sequence >= cursor.sequence
            }
        })
    });
    let mut page_events = Vec::new();
    for event in matching.by_ref().take(limit) {
        budget
            .admit_source_clone(event)
            .map_err(|_| crate::InitialObservationPageError::ResourceLimit)?;
        page_events.push(event.clone());
    }
    let next_cursor = matching.next().map(|event| SessionHistoryCursor {
        sequence: event.sequence,
    });
    if backwards {
        page_events.reverse();
    }
    Ok(SessionHistoryPage {
        session_id,
        events: page_events,
        compatibility_issues: Vec::new(),
        has_more: next_cursor.is_some(),
        next_cursor,
    })
}

fn history_page_from_events(
    session_id: bcode_session_models::SessionId,
    events: &[SessionEvent],
    query: SessionHistoryQuery,
) -> Result<SessionHistoryPage, SessionError> {
    let limit = query.limit.max(1);
    if limit > bcode_session_models::MAX_SESSION_HISTORY_READ_EVENTS {
        return Err(crate::db::SessionDbError::HistoryReadLimitExceeded {
            requested: limit,
            maximum: bcode_session_models::MAX_SESSION_HISTORY_READ_EVENTS,
        }
        .into());
    }
    let mut matching = events
        .iter()
        .filter(|event| match query.direction {
            bcode_session_models::SessionHistoryDirection::Forward => query
                .cursor
                .is_none_or(|cursor| event.sequence >= cursor.sequence),
            bcode_session_models::SessionHistoryDirection::Backward => query
                .cursor
                .is_none_or(|cursor| event.sequence <= cursor.sequence),
        })
        .collect::<Vec<_>>();
    if matches!(
        query.direction,
        bcode_session_models::SessionHistoryDirection::Backward
    ) {
        matching.reverse();
    }
    let has_more = matching.len() > limit;
    let next_cursor = matching
        .get(limit)
        .map(|event| bcode_session_models::SessionHistoryCursor {
            sequence: event.sequence,
        });
    let mut page_events = matching
        .into_iter()
        .take(limit)
        .cloned()
        .collect::<Vec<_>>();
    if matches!(
        query.direction,
        bcode_session_models::SessionHistoryDirection::Backward
    ) {
        page_events.reverse();
    }
    Ok(SessionHistoryPage {
        session_id,
        events: page_events,
        compatibility_issues: Vec::new(),
        next_cursor,
        has_more,
    })
}

fn history_around_from_events(
    session_id: bcode_session_models::SessionId,
    events: &[SessionEvent],
    query: SessionHistoryAroundQuery,
) -> Result<SessionHistoryWindow, SessionError> {
    let limit = query.event_limit();
    if limit > bcode_session_models::MAX_SESSION_HISTORY_READ_EVENTS {
        return Err(crate::db::SessionDbError::HistoryReadLimitExceeded {
            requested: limit,
            maximum: bcode_session_models::MAX_SESSION_HISTORY_READ_EVENTS,
        }
        .into());
    }
    let start = query
        .sequence
        .saturating_sub(u64::try_from(query.before).unwrap_or(u64::MAX));
    let end = query
        .sequence
        .saturating_add(u64::try_from(query.after).unwrap_or(u64::MAX));
    let window_events = select_event_range_from_events(events, start, end, limit);
    Ok(SessionHistoryWindow {
        session_id,
        requested_sequence: query.sequence,
        anchor_present: window_events
            .iter()
            .any(|event| event.sequence == query.sequence),
        events: window_events,
        first_available_sequence: events.first().map(|event| event.sequence),
        last_available_sequence: events.last().map(|event| event.sequence),
        compatibility_issues: Vec::new(),
    })
}

fn select_event_range_from_events(
    events: &[SessionEvent],
    start_sequence: u64,
    end_sequence: u64,
    max_events: usize,
) -> Vec<SessionEvent> {
    if start_sequence > end_sequence || max_events == 0 {
        return Vec::new();
    }
    events
        .iter()
        .filter(|event| event.sequence >= start_sequence && event.sequence <= end_sequence)
        .take(max_events)
        .cloned()
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSnapshot {
    pub summary: SessionSummary,
    pub working_directory: PathBuf,
    pub load_status: SessionLoadStatusKind,
    pub owned: bool,
}

impl SessionSnapshot {
    fn from_state(state: &SessionState, owned: bool) -> Self {
        Self {
            summary: state.summary(),
            working_directory: state.working_directory.clone(),
            load_status: state.load_status,
            owned,
        }
    }
}

/// The harness generation whose transient live streams can receive no further durable segment
/// once `operation` commits: its foreground native turn ended, or its transport is gone.
fn external_harness_live_streams_ended(
    operation: &bcode_session_models::external_harness::ExternalHarnessOperation,
) -> Option<u64> {
    use bcode_harness_models::{HarnessCompleteness, HarnessConnectivity, HarnessObservationKind};
    use bcode_session_models::external_harness::{
        ExternalHarnessOperationRecord as Record, ExternalHarnessRequestKind,
    };
    let generation = operation.owner.generation;
    match &operation.record {
        Record::ObservationPage { page, .. } => {
            let ended = page.completeness == HarnessCompleteness::Gap
                || page.status.connectivity == HarnessConnectivity::Disconnected
                || page.observations.iter().any(|observation| {
                    matches!(
                        observation.kind,
                        HarnessObservationKind::Result { .. }
                            | HarnessObservationKind::NativeTurnTerminal { .. }
                            | HarnessObservationKind::Settlement { .. }
                    )
                });
            ended.then_some(generation)
        }
        Record::DeliveryCompleted { request, .. }
            if matches!(request.kind, ExternalHarnessRequestKind::Close(_)) =>
        {
            Some(generation)
        }
        Record::TransportReleased { .. } => Some(generation),
        Record::RecoveryPrepared { recovery } => Some(recovery.previous_owner.generation),
        _ => None,
    }
}

fn external_harness_durable_stream_keys(
    operation: &bcode_session_models::external_harness::ExternalHarnessOperation,
) -> Vec<LiveTextStreamKey> {
    use bcode_harness_models::{HarnessObservationKind, harness_stream_identity};
    let bcode_session_models::external_harness::ExternalHarnessOperationRecord::ObservationPage {
        page,
        ..
    } = &operation.record
    else {
        return Vec::new();
    };
    page.observations
        .iter()
        .filter_map(|observation| match &observation.kind {
            HarnessObservationKind::Text {
                segment_id: Some(segment),
                ..
            } => {
                let identity = harness_stream_identity(observation.generation, segment);
                Some(LiveTextStreamKey::Assistant {
                    turn_id: identity.turn_id,
                    segment_id: identity.segment_id,
                })
            }
            HarnessObservationKind::Reasoning {
                segment_id: Some(segment),
                ..
            } => {
                let identity = harness_stream_identity(observation.generation, segment);
                Some(LiveTextStreamKey::Reasoning {
                    activity_id: identity.reasoning_activity_id().to_owned(),
                    part_id: identity.reasoning_part_id().to_owned(),
                    turn_id: identity.turn_id,
                })
            }
            _ => None,
        })
        .collect()
}
