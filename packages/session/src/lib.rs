#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
// Session mutations intentionally hold the manager lock while updating in-memory
// state and appending the corresponding event so summaries/history/fanout stay
// consistent in this first implementation.
#![allow(clippy::significant_drop_tightening)]

//! Session lifecycle, attachment management, and append-only event history.
//!
//! Model context is a bounded projection of canonical events. Local and provider-native
//! compaction markers are equivalent boundaries: the newest marker is selected by its own event
//! sequence, while its `compacted_through_sequence` identifies the canonical prefix it replaces.
//! Normal model-context reads return that marker plus later semantic events without replaying or
//! repairing the complete event log.

mod compaction_checkpoint;
pub use compaction_checkpoint::{
    CompactionCheckpointCommit, CompactionCheckpointRestart, CompactionEventIdentity,
    MAX_COMPACTION_COMMIT_SOURCE_EVENTS, compaction_event_identity,
};

/// Initial observation resource exhaustion is not canonical damage.
#[derive(Debug, thiserror::Error)]
pub enum InitialObservationPageError {
    /// Explicit page policy was exhausted.
    #[error("initial observation page resource limit exceeded")]
    ResourceLimit,
    /// Existing canonical/session read failure.
    #[error(transparent)]
    Canonical(#[from] SessionError),
}

impl From<crate::db_event_store::BudgetedEventRowError> for InitialObservationPageError {
    fn from(error: crate::db_event_store::BudgetedEventRowError) -> Self {
        match error {
            crate::db_event_store::BudgetedEventRowError::ResourceLimit => Self::ResourceLimit,
            crate::db_event_store::BudgetedEventRowError::Canonical(error) => {
                Self::Canonical(error.into())
            }
        }
    }
}

mod actor;
pub mod artifact_compression;
pub mod artifact_reader;
pub mod artifact_reference;
pub mod artifact_storage;
mod attach;
mod attachment;
mod catalog;
pub(crate) mod catalog_updates;
mod child;
pub mod child_creation_observation;
mod child_projection;
mod context;
pub mod context_recovery;
mod current_schema;
pub mod db;
pub(crate) mod db_active_skills;
pub(crate) mod db_artifact;
pub(crate) mod db_close;
pub(crate) mod db_connection;
pub(crate) mod db_context;
pub(crate) mod db_contract;
pub(crate) mod db_durable_interaction_storage;
pub(crate) mod db_event_store;
pub(crate) mod db_model_choice;
mod db_path;
pub(crate) mod db_projection;
pub(crate) mod db_projection_row;
pub(crate) mod db_row;
pub(crate) mod db_runtime_work;
pub(crate) mod db_storage_features;
pub(crate) mod db_user_input_history;
pub(crate) mod db_validation;
pub(crate) mod db_work_submissions;
mod derivation;
mod glance;
mod glance_work;
mod turn_continuation;
pub use turn_continuation::{turn_continuation_descriptor_digest, turn_continuation_source_ref};
mod durable_interaction;
pub use durable_interaction::{
    DurableInteractionCommitGuard, DurableInteractionFacts, DurableInteractionOperationRecord,
};
pub mod event_compression;
pub mod history_compression;
mod invocation_recovery;
pub mod lease;
mod manifest;
pub(crate) mod milestone;
mod mutation;
pub mod ownership;
pub mod persisted;
pub mod projection;
pub mod repair;
mod spawning;
pub use invocation_recovery::{InvocationRecoveryCheckpoint, InvocationRecoveryObservation};
mod runtime_work;
pub use runtime_work::InterruptedRecoveryWork;
mod db_managed_tool;
mod managed_tool;
pub(crate) mod state;
pub mod storage_access;
pub mod storage_admission;
pub mod storage_daemon_registration;
pub mod storage_tiering;
pub mod storage_tracking_fence;
pub mod storage_upgrade;
pub mod storage_usage;
mod store;
mod store_executor;
mod store_stamp;
mod submission;
mod subscription;
mod tools;
mod usage;
pub mod working_document;

use actor::{AttachMode, SessionHandle};
pub use actor::{
    NativeInputQueueChange, SessionOwnershipGuard, SessionOwnershipKind, SessionOwnershipRelease,
    SessionOwnershipSnapshot,
};
pub use attachment::{
    SessionAttachment, SessionEventSubscription, SessionMutationCommitted,
    SessionProjectionWindowAttachment,
};
use bcode_metrics::{MetricLabels, MetricsRegistry};
use bcode_session_models::{
    ClientId, EXECUTION_SESSION_PROVENANCE_VERSION, ExecutionSessionContextMode,
    ExecutionSessionProvenance, MAX_SESSION_DERIVATION_PROMPT_CANDIDATES,
    MAX_SESSION_DERIVATION_PROMPT_PREVIEW_BYTES, ProjectionHistoryPage, ProjectionWindow,
    ProjectionWindowRequest, SESSION_DERIVATION_CONTRACT_VERSION, SessionDerivationPromptCandidate,
    SessionDerivationPromptPage, SessionDerivationPromptQuery, SessionDerivationSourceSnapshot,
    SessionEvent, SessionEventKind, SessionEventProvenance, SessionHistoryAroundQuery,
    SessionHistoryDirection, SessionHistoryPage, SessionHistoryQuery, SessionHistoryWindow,
    SessionId, SessionImportSummary, SessionInputHistoryEntry, SessionInputHistoryPage,
    SessionInspectionPage, SessionInspectionQuery, SessionLiveEvent, SessionLiveEventKind,
    SessionMigrationProgress, SessionMigrationStage, SessionOpenOperationId,
    SessionOpenOperationSnapshot, SessionOpenTerminalOutcome, SessionSummary, SessionTitleSource,
    SessionVisibility,
};
pub use catalog::{
    CatalogLoadStatus, SessionCatalogEntry, SessionCatalogLoadStatus, SessionHealth,
};
use lease::{SessionLeaseGuard, SessionLeaseOwnerContext};
pub use manifest::{
    CURRENT_SESSION_FORMAT_EPOCH, SESSION_FORMAT_FAMILY, SESSION_MANIFEST_SCHEMA_VERSION,
};
use manifest::{SessionFormatMarker, SessionManifest};
pub use state::{
    BoundedSessionEvent, BoundedSessionEventError, BoundedSessionEventLoss,
    BoundedSessionEventSubscription, BoundedSessionEventUpdate, RememberedReasoning,
};
use state::{SessionLiveEventBroker, SessionLoadStatusKind, SessionState};
use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64},
};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
pub use store::{CatalogBackfill, SessionDiscoveryCandidate, SessionStore, SessionStoreError};
use store_executor::SessionStoreExecutor;
pub use store_stamp::SessionStoreStamp;
use thiserror::Error;
use tokio::sync::{Mutex, broadcast, watch};
use tokio::task::spawn_blocking;

/// Return the stable kind name when a session event is live-only and must not be persisted.
fn live_only_session_event_kind(kind: &SessionEventKind) -> Option<&'static str> {
    match kind {
        SessionEventKind::ToolContribution { event }
            if matches!(
                event.persistence,
                bcode_session_models::ToolContributionPersistence::Transient
            ) =>
        {
            Some("tool_contribution")
        }
        SessionEventKind::ToolContributionPlaced { envelope }
            if matches!(
                envelope.contribution.persistence,
                bcode_session_models::ToolContributionPersistence::Transient
            ) =>
        {
            Some("tool_contribution_placed")
        }
        SessionEventKind::ToolContributionPlaced { envelope }
            if envelope.placement == bcode_session_models::ToolContributionPlacement::Progress =>
        {
            Some("tool_contribution_progress")
        }
        _ => None,
    }
}

const MAX_DURABLE_GENERIC_EVENT_BYTES: usize = 64 * 1024;

fn ensure_durable_session_event_kind(
    kind: &SessionEventKind,
    metrics: Option<&MetricsRegistry>,
) -> Result<(), SessionError> {
    if matches!(
        kind,
        SessionEventKind::DurableInteractionCommitted { .. }
            | SessionEventKind::TurnContinuationCommitted { .. }
    ) {
        return Err(SessionError::EventSerialization(
            "durable interactions require the typed canonical transaction".into(),
        ));
    }
    if matches!(kind, SessionEventKind::InertHistory { .. }) {
        return Err(SessionError::EventSerialization(
            "historical compatibility events cannot be appended".to_owned(),
        ));
    }
    if let Some(event_kind) = live_only_session_event_kind(kind) {
        if let Some(metrics) = metrics {
            metrics.increment_counter("session.event.live_persistence_rejected");
        }
        return Err(SessionError::LiveEventPersistenceRejected { event_kind });
    }
    if let SessionEventKind::ToolInvocationResultRecorded { record } = kind
        && record.presentation.as_ref().is_some_and(|presentation| {
            presentation.retention == bcode_session_models::ToolPresentationRetention::ActiveOnly
        })
    {
        return Err(SessionError::EventSerialization(
            "active-only presentation update cannot be persisted".to_owned(),
        ));
    }
    if matches!(
        kind,
        SessionEventKind::ToolContribution { .. } | SessionEventKind::ToolContributionPlaced { .. }
    ) {
        let payload_bytes = serde_json::to_vec(kind)
            .map_err(|error| SessionError::EventSerialization(error.to_string()))?
            .len();
        if payload_bytes > MAX_DURABLE_GENERIC_EVENT_BYTES {
            if let Some(metrics) = metrics {
                metrics.increment_counter("session.event.oversized_persistence_rejected");
                metrics.record_histogram(
                    "session.event.rejected_payload_bytes",
                    u64::try_from(payload_bytes).unwrap_or(u64::MAX),
                );
            }
            return Err(SessionError::DurableEventPayloadTooLarge {
                event_kind: "tool_contribution",
                payload_bytes,
                max_bytes: MAX_DURABLE_GENERIC_EVENT_BYTES,
            });
        }
    }
    Ok(())
}

fn record_session_event_domain_metrics(metrics: &MetricsRegistry, event: &SessionEvent) {
    if let Ok(payload) = serde_json::to_vec(event) {
        metrics.record_histogram("session.event.payload_bytes", payload.len() as u64);
    }
    if matches!(
        event.kind,
        SessionEventKind::UserMessage { .. }
            | SessionEventKind::AssistantMessage { .. }
            | SessionEventKind::AssistantResponseSegment { .. }
            | SessionEventKind::ToolCallRequested { .. }
            | SessionEventKind::ToolInvocationResultRecorded { .. }
            | SessionEventKind::SystemMessage { .. }
            | SessionEventKind::WorkingDirectoryChanged { .. }
            | SessionEventKind::ContextCompacted { .. }
            | SessionEventKind::ProviderContextCompacted { .. }
            | SessionEventKind::RequestContextObserved { .. }
    ) {
        metrics.increment_counter("session.event.semantic_rows");
    }
    match &event.kind {
        SessionEventKind::ToolInvocationResultRecorded { record } => {
            if let Some(bcode_session_models::ToolInvocationResult::Artifact { artifact }) =
                &record.result
            {
                metrics.add_counter(
                    "session.event.artifact_references",
                    u64::try_from(artifact.refs.len()).unwrap_or(u64::MAX),
                );
            }
        }
        SessionEventKind::ContextCompacted { .. }
        | SessionEventKind::ProviderContextCompacted { .. } => {
            metrics.increment_counter("session.event.compaction_boundaries");
        }
        _ => {}
    }
}

fn ensure_loaded_metric_labels(result: &str) -> MetricLabels {
    let mut labels = MetricLabels::new();
    labels.insert("result".to_owned(), result.to_owned());
    labels
}

fn terminal_session_open_snapshot(
    session_id: SessionId,
    outcome: SessionOpenTerminalOutcome,
    message: String,
) -> SessionOpenOperationSnapshot {
    SessionOpenOperationSnapshot {
        operation_id: SessionOpenOperationId::new(),
        revision: 0,
        session_id,
        source_writer_epoch: None,
        target_writer_epoch: u64::from(db::CURRENT_SESSION_STORAGE_WRITER_EPOCH),
        progress: SessionMigrationProgress {
            stage: if matches!(outcome, SessionOpenTerminalOutcome::Ready) {
                SessionMigrationStage::Complete
            } else {
                SessionMigrationStage::Failed
            },
            completed_units: None,
            total_units: None,
            unit: None,
            message,
        },
        outcome: Some(outcome),
        backup_path: None,
    }
}

fn ready_session_open_snapshot(session_id: SessionId) -> SessionOpenOperationSnapshot {
    terminal_session_open_snapshot(
        session_id,
        SessionOpenTerminalOutcome::Ready,
        "Session storage is ready".to_owned(),
    )
}

fn record_ensure_loaded_duration(metrics: &MetricsRegistry, result: &str, elapsed_ms: u64) {
    metrics.record_histogram_with_labels(
        "session.manager.ensure_loaded.duration_ms",
        elapsed_ms,
        ensure_loaded_metric_labels(result),
    );
}

/// Runtime model and reasoning selections restored from a session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionRuntimeSelection {
    /// Session-specific agent id, when explicitly selected.
    pub agent_id: Option<String>,
    /// Session-specific provider plugin id, when explicitly selected.
    pub provider_plugin_id: Option<String>,
    /// Session-specific model id, when explicitly selected.
    pub model_id: Option<String>,
    /// Why the current model became active.
    ///
    /// Consumers must treat any source other than
    /// [`bcode_session_models::ModelSelectionSource::UserExplicit`] as a resolved default that
    /// should be re-resolved rather than pinned when the session is resumed.
    pub model_selection_source: bcode_session_models::ModelSelectionSource,
    /// Approved external credential connection selected with the current model, if any.
    pub external_auth_binding: Option<String>,
    /// Exact account reference selected with the model, if any.
    pub account_reference: Option<String>,
    /// Session-specific reasoning effort, when explicitly selected.
    pub reasoning_effort: Option<String>,
    /// Session-specific reasoning summary, when explicitly selected.
    pub reasoning_summary: Option<String>,
}

/// Return a shared-session execution target after enforcing explicitly sequential admission.
///
/// # Errors
///
/// Returns an error when provenance is invalid, is not shared-sequential, or does not identify
/// `parent`.
pub fn shared_execution_session(
    parent: SessionId,
    provenance: &ExecutionSessionProvenance,
) -> Result<SessionId, SessionError> {
    validate_execution_session_provenance(Some(provenance))?;
    if provenance.context_mode != ExecutionSessionContextMode::SharedSequential
        || provenance.parent_session_id != parent
    {
        return Err(SessionError::InvalidExecutionSessionProvenance(
            "shared execution must target its declared parent session".to_string(),
        ));
    }
    Ok(parent)
}

/// Owned admission permit for one explicitly shared-sequential execution session.
///
/// Holding this value guarantees that no other shared execution admitted through the same
/// [`SessionManager`] can use the parent session concurrently.
#[derive(Debug)]
pub struct SharedExecutionSessionPermit {
    session_id: SessionId,
    observation: Arc<SharedExecutionSessionObservation>,
    _permit: tokio::sync::OwnedMutexGuard<()>,
}

/// Read-only shared admission identity, invalidated when the sequential permit is released.
#[derive(Debug)]
pub struct SharedExecutionSessionObservation {
    provenance: ExecutionSessionProvenance,
    held: std::sync::atomic::AtomicBool,
}

impl SharedExecutionSessionObservation {
    /// Return provenance only while the admission permit is still held.
    #[must_use]
    pub fn provenance(&self) -> Option<&ExecutionSessionProvenance> {
        self.held
            .load(std::sync::atomic::Ordering::Acquire)
            .then_some(&self.provenance)
    }
}

impl Drop for SharedExecutionSessionPermit {
    fn drop(&mut self) {
        self.observation
            .held
            .store(false, std::sync::atomic::Ordering::Release);
    }
}

impl SharedExecutionSessionPermit {
    /// Observe this admission's provenance only while its sequential permit is retained.
    #[must_use]
    pub fn observation(&self) -> std::sync::Weak<SharedExecutionSessionObservation> {
        Arc::downgrade(&self.observation)
    }

    /// Return the serialized parent session target.
    #[must_use]
    pub const fn session_id(&self) -> SessionId {
        self.session_id
    }
}

const MAX_EXECUTION_PROVENANCE_ID_BYTES: usize = 512;

fn validate_execution_session_provenance(
    provenance: Option<&ExecutionSessionProvenance>,
) -> Result<(), SessionError> {
    let Some(provenance) = provenance else {
        return Ok(());
    };
    if provenance.version != EXECUTION_SESSION_PROVENANCE_VERSION {
        return Err(SessionError::InvalidExecutionSessionProvenance(format!(
            "unsupported provenance version {}; expected {EXECUTION_SESSION_PROVENANCE_VERSION}",
            provenance.version
        )));
    }
    for (label, value) in [
        ("owner", provenance.owner.as_str()),
        ("run_id", provenance.run_id.as_str()),
        ("node_id", provenance.node_id.as_str()),
    ] {
        if value.trim().is_empty() || value.len() > MAX_EXECUTION_PROVENANCE_ID_BYTES {
            return Err(SessionError::InvalidExecutionSessionProvenance(format!(
                "{label} must contain 1..={MAX_EXECUTION_PROVENANCE_ID_BYTES} bytes"
            )));
        }
    }
    if let Some(activation_id) = provenance.activation_id.as_deref()
        && (activation_id.trim().is_empty()
            || activation_id.len() > MAX_EXECUTION_PROVENANCE_ID_BYTES)
    {
        return Err(SessionError::InvalidExecutionSessionProvenance(format!(
            "activation_id must contain 1..={MAX_EXECUTION_PROVENANCE_ID_BYTES} bytes"
        )));
    }
    if provenance.owner == "bcode.workflow" && provenance.activation_id.is_none() {
        return Err(SessionError::InvalidExecutionSessionProvenance(
            "workflow execution sessions require activation_id".to_string(),
        ));
    }
    if provenance.attempt == 0 {
        return Err(SessionError::InvalidExecutionSessionProvenance(
            "attempt must be greater than zero".to_string(),
        ));
    }
    if provenance
        .workspace_snapshot
        .as_ref()
        .is_none_or(|snapshot| {
            snapshot.trim().is_empty() || snapshot.len() > MAX_EXECUTION_PROVENANCE_ID_BYTES
        })
    {
        return Err(SessionError::InvalidExecutionSessionProvenance(format!(
            "workspace_snapshot must contain 1..={MAX_EXECUTION_PROVENANCE_ID_BYTES} bytes"
        )));
    }
    match (provenance.context_mode, provenance.parent_generation) {
        (ExecutionSessionContextMode::FixedGenerationFork, None) => {
            return Err(SessionError::InvalidExecutionSessionProvenance(
                "fixed-generation fork requires parent_generation".to_string(),
            ));
        }
        (
            ExecutionSessionContextMode::FreshIsolated
            | ExecutionSessionContextMode::SharedSequential,
            Some(_),
        ) => {
            return Err(SessionError::InvalidExecutionSessionProvenance(
                "parent_generation is valid only for fixed-generation fork".to_string(),
            ));
        }
        _ => {}
    }
    Ok(())
}

/// Errors returned by session management operations.
#[derive(Debug, Error)]
pub enum SessionError {
    #[error("session not found: {0}")]
    NotFound(SessionId),
    #[error("session event store error: {0}")]
    Store(#[from] SessionStoreError),
    #[error("session has connected clients: {0}")]
    ConnectedClients(SessionId),
    #[error("session is being deleted: {0}")]
    Deleting(SessionId),
    /// A live-only event was passed to the durable append boundary.
    #[error("live-only session event cannot be persisted: {event_kind}")]
    LiveEventPersistenceRejected { event_kind: &'static str },
    /// A bounded durable event exceeded its event-kind-specific payload limit.
    #[error(
        "durable session event payload is too large: {event_kind} payload={payload_bytes} max={max_bytes}"
    )]
    DurableEventPayloadTooLarge {
        event_kind: &'static str,
        payload_bytes: usize,
        max_bytes: usize,
    },
    /// An event could not be serialized, or a request was rejected as invalid or conflicting.
    #[error("session event serialization failed before persistence: {0}")]
    EventSerialization(String),
    #[error("unsupported session projection window request")]
    UnsupportedProjectionWindow,
    #[error(
        "session DB projection is stale: {session_id} {projection} checkpoint={checkpoint:?} expected={expected}"
    )]
    ProjectionStale {
        session_id: SessionId,
        projection: &'static str,
        checkpoint: Option<u64>,
        expected: u64,
    },
    /// An optimistic append observed a different canonical generation under the write lock.
    #[error(
        "session append generation changed: {session_id} expected={expected} current={current}"
    )]
    AppendGenerationChanged {
        session_id: SessionId,
        expected: u64,
        current: u64,
    },
    /// A model selection was committed since the caller read the revision.
    #[error("session model revision conflict: {session_id} expected={expected} current={current}")]
    ModelRevisionConflict {
        session_id: SessionId,
        expected: u64,
        current: u64,
    },
    /// A selection cannot use two different credential routes.
    #[error("a model selection cannot specify both an account and an external binding")]
    AmbiguousModelAccount,
    /// Turn admission metadata is invalid.
    #[error(transparent)]
    TurnAdmission(#[from] bcode_session_models::TurnAdmissionMetadataError),
    /// Session storage is a known legacy generation that requires an explicit maintenance migration.
    #[error(
        "session storage migration required: writer epoch {actual}, expected {expected}; run an explicit session migration/reindex command"
    )]
    StorageMigrationRequired { actual: u64, expected: u64 },
    /// A verified pre-migration backup could not be created.
    #[error("session migration backup failed for {session_id}: {reason}")]
    MigrationBackup {
        session_id: SessionId,
        reason: String,
    },
    /// Session database error: {0}
    #[error("session database error: {0}")]
    Db(#[from] db::SessionDbError),
    /// Session database is unavailable for this operation.
    #[error("session database is unavailable: {0}")]
    DbUnavailable(SessionId),
    /// Selected fork prompt could not be found.
    #[error("selected fork prompt not found in session {session_id}: sequence {sequence}")]
    ForkPromptNotFound {
        session_id: SessionId,
        sequence: u64,
    },
    #[error(
        "session generation changed before clone snapshot: {session_id} expected={expected} current={current}"
    )]
    CloneGenerationChanged {
        session_id: SessionId,
        expected: u64,
        current: u64,
    },
    /// A bounded derivation prompt query exceeded its portable contract limit.
    #[error("session derivation prompt limit {actual} exceeds maximum {maximum}")]
    DerivationPromptLimit { actual: usize, maximum: usize },
    /// The selected derivation prompt does not identify a prompt that candidates can list.
    #[error("session derivation prompt not found: {session_id} sequence={sequence}")]
    DerivationPromptNotFound {
        session_id: SessionId,
        sequence: u64,
    },
    /// A bounded derivation read no longer matches the selected source generation.
    #[error(
        "session derivation source generation changed: {session_id} expected={expected} current={current}"
    )]
    DerivationGenerationChanged {
        session_id: SessionId,
        expected: u64,
        current: u64,
    },
    /// Generic derivation requests require the canonical persistent session store.
    #[error("session derivation requires a persistent session store")]
    DerivationRequiresPersistentStore,
    /// A portable derivation request failed contract validation.
    #[error("invalid session derivation request: {0}")]
    InvalidDerivationRequest(String),
    /// A retry reused an operation identity with different canonical request facts.
    #[error("conflicting duplicate session derivation operation: {0}")]
    DerivationOperationConflict(bcode_session_models::SessionDerivationOperationId),
    /// The requested derivation operation does not exist.
    #[error("session derivation operation not found: {0}")]
    DerivationOperationNotFound(bcode_session_models::SessionDerivationOperationId),
    /// Derivation operation facts could not be serialized safely.
    #[error("session derivation serialization failed: {0}")]
    DerivationSerialization(String),
    /// A running derivation was cancelled before canonical publication.
    #[error("session derivation operation cancelled: {0}")]
    DerivationCancelled(bcode_session_models::SessionDerivationOperationId),
    /// Atomic publication found an unexpected canonical destination.
    #[error("derived session publication conflict: {0}")]
    DerivationPublicationConflict(SessionId),
    /// Filesystem staging or atomic adoption failed.
    #[error("session derivation filesystem error: {0}")]
    DerivationIo(#[from] std::io::Error),
    /// Background execution-session provenance is malformed or inconsistent.
    #[error("invalid execution session provenance: {0}")]
    InvalidExecutionSessionProvenance(String),
    /// The requested session origin is outside the origin contract's bounds.
    #[error("invalid session origin: {0}")]
    InvalidOrigin(#[from] bcode_session_models::SessionOriginError),
    /// Session is owned by another daemon or cannot be leased.
    #[error(transparent)]
    Lease(#[from] lease::SessionLeaseError),
}

impl SessionError {
    /// Return whether a session or database lock another holder kept made this fail, so a later
    /// try may succeed.
    #[must_use]
    pub fn is_lock_error(&self) -> bool {
        match self {
            Self::Db(error) => error.is_lock_error(),
            Self::Lease(error) => error.is_lock_error(),
            _ => false,
        }
    }

    /// Return a secret-safe static category for public observation diagnostics.
    ///
    /// Categories describe failure provenance, not permission to retry or repair.
    /// No error payload, path, identifier, or backend message is returned.
    #[must_use]
    pub fn observation_category(&self) -> &'static str {
        match self {
            _ if self.is_lock_error() => "database_locked",
            Self::Db(error) => match error {
                db::SessionDbError::Connection(_) => "database_connection",
                db::SessionDbError::Database(_) => "database_operation",
                db::SessionDbError::Migration(_) => "database_migration",
                db::SessionDbError::Io(_) => "database_io",
                db::SessionDbError::LogNotEmptied => "database_log_not_empty",
                db::SessionDbError::Lease(_) => "lease_unavailable",
                db::SessionDbError::Serialize(_) => "event_serialization",
                db::SessionDbError::PersistedEvent(_) => "persisted_event_invalid",
                db::SessionDbError::ProjectionStale { .. } => "database_projection_stale",
                db::SessionDbError::ModelContextProjectionStale { .. } => {
                    "model_context_projection_stale"
                }
                db::SessionDbError::ProjectionIncompatible { .. }
                | db::SessionDbError::ModelContextProjectionVersion { .. } => {
                    "projection_incompatible"
                }
                db::SessionDbError::WriterIncompatible { .. } => "writer_incompatible",
                db::SessionDbError::RequiresStorageFeatures { .. } => "requires_storage_features",
                db::SessionDbError::MigrationHistoryIncompatible { .. } => {
                    "migration_history_incompatible"
                }
                db::SessionDbError::InvalidData(_) => "database_invalid_data",
                db::SessionDbError::InvalidCanonicalAppendSequence { .. } => {
                    "canonical_append_sequence_invalid"
                }
                db::SessionDbError::InvalidCanonicalSequence { .. } => "canonical_sequence_invalid",
                db::SessionDbError::InvalidCompactionMarker { .. } => "compaction_marker_invalid",
                db::SessionDbError::InvalidRow { .. } => "database_invalid_row",
                db::SessionDbError::TransientContribution { .. }
                | db::SessionDbError::HistoryReadLimitExceeded { .. } => {
                    "observation_request_rejected"
                }
            },
            Self::ProjectionStale { .. } => "projection_stale",
            Self::StorageMigrationRequired { .. } => "storage_migration_required",
            Self::Lease(_) => "lease_unavailable",
            Self::NotFound(_) => "session_not_found",
            Self::Store(_) => "store_error",
            Self::DbUnavailable(_) => "database_unavailable",
            Self::EventSerialization(_) => "event_serialization",
            _ => "other_session_error",
        }
    }
}

fn session_derivation_prompt_candidate(
    entry: &SessionInputHistoryEntry,
) -> SessionDerivationPromptCandidate {
    let text = derivation::prompt_fork::authored_text(&entry.text);
    let (preview, truncated) =
        bounded_utf8_prefix(text, MAX_SESSION_DERIVATION_PROMPT_PREVIEW_BYTES);
    SessionDerivationPromptCandidate {
        sequence: entry.sequence,
        timestamp_ms: entry.timestamp_ms,
        preview,
        truncated,
    }
}

fn bounded_utf8_prefix(value: &str, maximum_bytes: usize) -> (String, bool) {
    if value.len() <= maximum_bytes {
        return (value.to_owned(), false);
    }
    let mut end = maximum_bytes;
    while !value.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    (value[..end].to_owned(), true)
}

/// Input for appending a tool-call request event.
#[derive(Debug, Clone, Default)]
pub struct AppendToolCallRequestedInput {
    /// Provider tool call identifier.
    pub tool_call_id: String,
    /// Tool name requested by the model.
    pub tool_name: String,
    /// Raw JSON arguments requested by the model.
    pub arguments_json: String,
    /// Producer plugin id, when known.
    pub producer_plugin_id: Option<String>,
    /// Working directory captured for this invocation.
    pub working_directory: Option<std::path::PathBuf>,
}

/// In-memory session manager with optional DB-backed persistence.
#[derive(Debug, Clone)]
pub struct SessionManager {
    inner: Arc<Mutex<SessionManagerInner>>,
    store: Option<SessionStoreExecutor>,
    activity_clock_ms: Arc<AtomicU64>,
    catalog_status_tx: watch::Sender<CatalogLoadStatus>,
    catalog_status_rx: watch::Receiver<CatalogLoadStatus>,
    mutation_tx: broadcast::Sender<SessionMutationCommitted>,
    activity_tx: broadcast::Sender<SessionId>,
    /// Summaries of non-resident sessions, reused while their database files are unchanged.
    summary_cache: Arc<child::SummaryCache>,
    pending_child_counts: Arc<Mutex<BTreeMap<SessionId, usize>>>,
    child_receipts: Arc<Mutex<BTreeMap<(SessionId, SessionId), bool>>>,
    shared_execution_locks: Arc<Mutex<BTreeMap<SessionId, Arc<Mutex<()>>>>>,
    derivation_operations: Arc<
        Mutex<
            BTreeMap<bcode_session_models::SessionDerivationOperationId, DerivationOperationState>,
        >,
    >,
    metrics: MetricsRegistry,
}

#[derive(Debug)]
pub(crate) struct DerivationOperationState {
    pub(crate) request_fingerprint: String,
    pub(crate) request: bcode_session_models::SessionDerivationRequest,
    pub(crate) destination_id: SessionId,
    pub(crate) snapshot: bcode_session_models::SessionDerivationOperationSnapshot,
    pub(crate) cancellation: Arc<AtomicBool>,
    /// Closed once no call runs the operation any more.
    pub(crate) running: watch::Receiver<()>,
}

#[derive(Debug, Default)]
struct SessionManagerInner {
    sessions: BTreeMap<SessionId, SessionHandle>,
    load_gates: BTreeMap<SessionId, Arc<Mutex<()>>>,
}

enum SessionLeaseLoadOutcome {
    Acquired(Box<SessionLeaseGuard>),
    Retry,
}

async fn classify_known_current_session_open(
    session_id: SessionId,
    db: &db::SessionDb,
) -> Result<SessionOpenOperationSnapshot, SessionError> {
    match db.current_open_readiness_known_current().await {
        Ok(()) => Ok(ready_session_open_snapshot(session_id)),
        Err(db::SessionDbError::WriterIncompatible { actual, expected }) => {
            Ok(terminal_session_open_snapshot(
                session_id,
                SessionOpenTerminalOutcome::WriterIncompatible { actual, expected },
                format!(
                    "Session writer epoch {actual:?} is incompatible with expected epoch {expected}"
                ),
            ))
        }
        Err(error @ db::SessionDbError::RequiresStorageFeatures { readable: true, .. }) => {
            Ok(terminal_session_open_snapshot(
                session_id,
                SessionOpenTerminalOutcome::DegradedReadOnly {
                    issue_count: u64::try_from(error.missing_storage_features().len())
                        .unwrap_or(u64::MAX),
                    reason: Some(error.to_string()),
                },
                "Session is read-only for this Bcode build".to_owned(),
            ))
        }
        Err(error @ db::SessionDbError::RequiresStorageFeatures { .. }) => {
            Ok(terminal_session_open_snapshot(
                session_id,
                SessionOpenTerminalOutcome::Failed {
                    kind: bcode_session_models::SessionOpenFailureKind::RequiresStorageFeatures,
                    message: error.to_string(),
                    backup_path: None,
                },
                "Session needs a newer Bcode build".to_owned(),
            ))
        }
        Err(error) => Ok(terminal_session_open_snapshot(
            session_id,
            SessionOpenTerminalOutcome::RepairRequired {
                reason: error.to_string(),
            },
            "Session storage requires repair".to_owned(),
        )),
    }
}

impl Default for SessionManager {
    fn default() -> Self {
        let (catalog_status_tx, catalog_status_rx) = watch::channel(CatalogLoadStatus::Loaded);
        Self {
            inner: Arc::new(Mutex::new(SessionManagerInner::default())),
            store: None,
            activity_clock_ms: Arc::new(AtomicU64::new(current_unix_millis())),
            catalog_status_tx,
            catalog_status_rx,
            mutation_tx: broadcast::channel(1024).0,
            activity_tx: broadcast::channel(1024).0,
            summary_cache: Arc::default(),
            pending_child_counts: Arc::new(Mutex::new(BTreeMap::new())),
            child_receipts: Arc::new(Mutex::new(BTreeMap::new())),
            shared_execution_locks: Arc::new(Mutex::new(BTreeMap::new())),
            derivation_operations: Arc::new(Mutex::new(BTreeMap::new())),
            metrics: MetricsRegistry::default(),
        }
    }
}

impl SessionManager {
    /// Create a session manager backed by a session store root.
    ///
    /// # Errors
    ///
    /// Returns an error if persisted session history cannot be loaded.
    ///
    /// # Panics
    ///
    /// Panics outside a Tokio runtime if the catalog holds any session.
    pub fn persistent(root: impl Into<PathBuf>) -> Result<Self, SessionStoreError> {
        Self::persistent_with_metrics(root, MetricsRegistry::default())
    }

    /// Create a session manager backed by a session store root with metrics instrumentation.
    ///
    /// # Errors
    ///
    /// Returns an error if persisted session history cannot be loaded.
    ///
    /// # Panics
    ///
    /// Panics outside a Tokio runtime if the catalog holds any session.
    pub fn persistent_with_metrics(
        root: impl Into<PathBuf>,
        metrics: MetricsRegistry,
    ) -> Result<Self, SessionStoreError> {
        let store = SessionStore::with_metrics(root, metrics);
        let sessions = store.load_catalog()?;
        Ok(Self::from_store(store, sessions, true))
    }

    /// Create a session manager backed by a session store root with metrics and lease owner
    /// metadata.
    ///
    /// # Errors
    ///
    /// Returns an error if persisted session history cannot be loaded.
    ///
    /// # Panics
    ///
    /// Panics outside a Tokio runtime if the catalog holds any session.
    pub fn persistent_with_metrics_and_lease_owner(
        root: impl Into<PathBuf>,
        metrics: MetricsRegistry,
        lease_owner: SessionLeaseOwnerContext,
    ) -> Result<Self, SessionStoreError> {
        let store = SessionStore::with_metrics(root, metrics).with_lease_owner(lease_owner);
        let sessions = store.load_catalog()?;
        Ok(Self::from_store(store, sessions, true))
    }

    /// Create a session manager whose catalog is loaded on demand.
    #[must_use]
    pub fn persistent_lazy(root: impl Into<PathBuf>) -> Self {
        Self::persistent_lazy_with_metrics(root, MetricsRegistry::default())
    }

    /// Create a lazy persistent session manager with metrics instrumentation.
    #[must_use]
    pub fn persistent_lazy_with_metrics(
        root: impl Into<PathBuf>,
        metrics: MetricsRegistry,
    ) -> Self {
        let store = SessionStore::with_metrics(root, metrics);
        Self::from_store(store, BTreeMap::new(), false)
    }

    /// Create a lazy persistent session manager with lease owner metadata.
    #[must_use]
    pub fn persistent_lazy_with_metrics_and_lease_owner(
        root: impl Into<PathBuf>,
        metrics: MetricsRegistry,
        lease_owner: SessionLeaseOwnerContext,
    ) -> Self {
        let store = SessionStore::with_metrics(root, metrics).with_lease_owner(lease_owner);
        Self::from_store(store, BTreeMap::new(), false)
    }

    /// Create a session manager around an already configured session store.
    fn from_store(
        store: SessionStore,
        sessions: BTreeMap<SessionId, SessionState>,
        catalog_loaded: bool,
    ) -> Self {
        let executor = SessionStoreExecutor::new(store);
        let metrics = executor.metrics();
        let catalog_status = if catalog_loaded {
            CatalogLoadStatus::Loaded
        } else {
            CatalogLoadStatus::NotStarted
        };
        let (catalog_status_tx, catalog_status_rx) = watch::channel(catalog_status);
        let (mutation_tx, _) = broadcast::channel(1024);
        let activity_tx = broadcast::channel(1024).0;
        Self {
            inner: Arc::new(Mutex::new(SessionManagerInner {
                sessions: sessions
                    .into_iter()
                    .map(|(session_id, state)| {
                        (
                            session_id,
                            SessionHandle::new(state, Some(executor.clone()), None)
                                .with_activity_notifications(activity_tx.clone()),
                        )
                    })
                    .collect(),
                load_gates: BTreeMap::new(),
            })),
            store: Some(executor),
            activity_clock_ms: Arc::new(AtomicU64::new(current_unix_millis())),
            catalog_status_tx,
            catalog_status_rx,
            mutation_tx,
            activity_tx,
            summary_cache: Arc::default(),
            pending_child_counts: Arc::new(Mutex::new(BTreeMap::new())),
            child_receipts: Arc::new(Mutex::new(BTreeMap::new())),
            shared_execution_locks: Arc::new(Mutex::new(BTreeMap::new())),
            derivation_operations: Arc::new(Mutex::new(BTreeMap::new())),
            metrics,
        }
    }

    /// Classify whether one session can be opened, without spawning work or migrating storage.
    ///
    /// Returns a terminal snapshot: ready, or the reason the session cannot be opened normally
    /// (incompatible writer, read-only, newer storage features, or repair required).
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] when the session does not exist,
    /// [`SessionError::StorageMigrationRequired`] for known legacy storage that is not owned by
    /// this manager, or a database error when the session database cannot be opened.
    pub async fn prepare_session_open(
        &self,
        session_id: SessionId,
    ) -> Result<SessionOpenOperationSnapshot, SessionError> {
        let Some(store) = &self.store else {
            return if self.inner.lock().await.sessions.contains_key(&session_id) {
                Ok(ready_session_open_snapshot(session_id))
            } else {
                Err(SessionError::NotFound(session_id))
            };
        };
        let root = store.root_path();
        if !db::session_db_path(&root, session_id).exists() {
            return Err(SessionError::NotFound(session_id));
        }
        if self
            .inner
            .lock()
            .await
            .sessions
            .get(&session_id)
            .is_some_and(|handle| handle.snapshot().owned)
        {
            let db = db::SessionDb::open_existing_turso_in_root(session_id, &root).await?;
            return classify_known_current_session_open(session_id, &db).await;
        }
        let db = db::SessionDb::open_existing_turso_in_root(session_id, &root).await?;
        let compatibility = match db.storage_compatibility().await {
            Ok(compatibility) => compatibility,
            Err(db::SessionDbError::WriterIncompatible { actual, expected }) => {
                return Ok(terminal_session_open_snapshot(
                    session_id,
                    SessionOpenTerminalOutcome::WriterIncompatible { actual, expected },
                    format!(
                        "Session writer epoch {actual:?} is incompatible with expected epoch {expected}"
                    ),
                ));
            }
            Err(error) => {
                return Ok(terminal_session_open_snapshot(
                    session_id,
                    SessionOpenTerminalOutcome::RepairRequired {
                        reason: error.to_string(),
                    },
                    "Session storage requires repair".to_owned(),
                ));
            }
        };
        if let db::SessionStorageCompatibility::KnownLegacy { writer_epoch } = compatibility {
            return Err(SessionError::StorageMigrationRequired {
                actual: writer_epoch,
                expected: u64::from(db::CURRENT_SESSION_STORAGE_WRITER_EPOCH),
            });
        }
        classify_known_current_session_open(session_id, &db).await
    }

    /// Load a session through the strict current runtime.
    ///
    /// Loading a session this manager did not yet know applies pending additive storage upgrades
    /// and keeps its runtime lease until the session is released as idle.
    ///
    /// # Errors
    ///
    /// Returns an error when storage is not current-ready or loading fails.
    pub async fn load_current_session(&self, session_id: SessionId) -> Result<(), SessionError> {
        self.ensure_session_loaded(session_id).await
    }

    #[cfg(test)]
    pub(crate) async fn cancel_attach_before_reply(
        &self,
        session_id: SessionId,
        client_id: ClientId,
    ) -> Result<(), SessionError> {
        let handle = self.session_handle(session_id).await?;
        handle
            .cancel_attach_before_reply(client_id, AttachMode::Recent { limit: 8 })
            .await
    }

    /// Return the persistent session store root, when this manager is store-backed.
    #[must_use]
    pub fn session_store_root(&self) -> Option<PathBuf> {
        self.store.as_ref().map(SessionStoreExecutor::root_path)
    }

    /// Sessions this process takes over from now on: each time it acquires a session whose
    /// previous owner ended without releasing it, as a killed daemon does, the session's id
    /// is announced. Work that owner was running is abandoned and needs recovery. `None` for
    /// a manager without persistent storage.
    #[must_use]
    pub fn subscribe_ownership_takeovers(
        &self,
    ) -> Option<tokio::sync::broadcast::Receiver<SessionId>> {
        self.store
            .as_ref()
            .map(SessionStoreExecutor::subscribe_takeovers)
    }

    /// Announce a session that still holds the record of an owner that ended without releasing it,
    /// as [`Self::subscribe_ownership_takeovers`] does a session that is taken over. Returns
    /// whether it holds one.
    #[must_use]
    pub fn announce_dead_owner(&self, session_id: SessionId) -> bool {
        self.store.as_ref().is_some_and(|store| {
            let dead = crate::lease::session_has_dead_owner(&store.root_path(), session_id);
            if dead {
                store.announce_takeover(session_id);
            }
            dead
        })
    }

    /// Sessions in persistent storage still holding the record of an owner that ended without
    /// releasing them, at most `limit`. Reading only; see
    /// [`lease::sessions_with_dead_owners`](crate::lease::sessions_with_dead_owners).
    ///
    /// # Errors
    ///
    /// Returns an error when the lease records cannot be listed.
    pub async fn sessions_with_dead_owners(
        &self,
        limit: usize,
    ) -> Result<Vec<SessionId>, SessionError> {
        let Some(root) = self.session_store_root() else {
            return Ok(Vec::new());
        };
        tokio::task::spawn_blocking(move || crate::lease::sessions_with_dead_owners(&root, limit))
            .await
            .map_err(|error| {
                SessionError::Lease(crate::lease::SessionLeaseError::Io {
                    path: PathBuf::new(),
                    source: std::io::Error::other(error.to_string()),
                })
            })?
            .map_err(SessionError::Lease)
    }

    /// Measure physical session storage without loading canonical history.
    ///
    /// This explicit diagnostic is bounded by `entry_budget` and does not include global search
    /// indexes. The observation is not a transactional snapshot or canonical validation.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid budget, unavailable persistent root, missing canonical
    /// storage, unsafe session roots, or a failed filesystem task.
    pub async fn storage_usage(
        &self,
        session_id: SessionId,
        entry_budget: u32,
    ) -> std::io::Result<bcode_session_models::SessionStorageUsage> {
        let root = self.session_store_root().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "session storage is not persistent",
            )
        })?;
        tokio::task::spawn_blocking(move || {
            storage_usage::measure_session_storage(&root, session_id, entry_budget)
        })
        .await
        .map_err(|_| std::io::Error::other("storage measurement task failed"))?
    }

    /// Record successful application consumption independently of canonical history.
    ///
    /// In-memory sessions have no durable tracking. Callers must not use this for catalog or
    /// index scans. Tracking failures are reported, never converted into old access age.
    ///
    /// # Errors
    ///
    /// Returns an error for unsafe paths, missing storage, tracking contention/damage, or I/O.
    pub async fn record_storage_access(
        &self,
        session_id: SessionId,
        kind: storage_access::StorageAccessKind,
    ) -> std::io::Result<()> {
        let Some(root) = self.session_store_root() else {
            return Ok(());
        };
        let now_ms = current_unix_millis();
        tokio::task::spawn_blocking(move || {
            storage_access::record_session_access(&root, session_id, kind, now_ms).map(|_| ())
        })
        .await
        .map_err(|_| std::io::Error::other("storage access task failed"))?
    }

    /// Return the configured runtime lease owner identity.
    #[must_use]
    pub fn session_lease_owner(&self) -> Option<SessionLeaseOwnerContext> {
        self.store.as_ref().map(|store| store.lease_owner().clone())
    }

    async fn load_db_session_state(
        &self,
        session_id: SessionId,
        db: &db::SessionDb,
    ) -> Result<SessionState, SessionError> {
        Self::read_db_session_state(session_id, db).await
    }

    async fn read_db_session_state(
        session_id: SessionId,
        db: &db::SessionDb,
    ) -> Result<SessionState, SessionError> {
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
            .unwrap_or_else(current_unix_millis);
        let updated_at_ms = db_state
            .updated_at_ms
            .or_else(|| activity_bounds.map(|(_, updated_at_ms)| updated_at_ms))
            .unwrap_or(created_at_ms);
        Ok(SessionState::from_db_state(
            db_state,
            db.loadable_active_skills().await,
            created_at_ms,
            updated_at_ms,
        ))
    }

    async fn session_handle(&self, session_id: SessionId) -> Result<SessionHandle, SessionError> {
        let cached = self.inner.lock().await.sessions.get(&session_id).cloned();
        if let Some(handle) = cached {
            return Ok(handle);
        }
        self.load_session_summary_actor(session_id).await
    }

    async fn load_session_summary_actor(
        &self,
        session_id: SessionId,
    ) -> Result<SessionHandle, SessionError> {
        let gate = self.session_load_gate(session_id).await;
        let _guard = gate.lock().await;
        let cached = self.inner.lock().await.sessions.get(&session_id).cloned();
        if let Some(handle) = cached {
            return Ok(handle);
        }
        let Some(store) = &self.store else {
            return Err(SessionError::NotFound(session_id));
        };
        let phase = bcode_metrics::startup::phase("session.handle.catalog_lookup");
        let result = store.load_catalog_session(session_id).await;
        phase.finish_result(&result);
        let state = result?.ok_or(SessionError::NotFound(session_id))?;
        let handle = SessionHandle::new(state, Some(store.clone()), None)
            .with_activity_notifications(self.activity_tx.clone());
        self.inner
            .lock()
            .await
            .sessions
            .insert(session_id, handle.clone());
        Ok(handle)
    }

    async fn session_load_gate(&self, session_id: SessionId) -> Arc<Mutex<()>> {
        Arc::clone(
            self.inner
                .lock()
                .await
                .load_gates
                .entry(session_id)
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    async fn ensure_session_loaded(&self, session_id: SessionId) -> Result<(), SessionError> {
        let gate = self.session_load_gate(session_id).await;
        let _guard = gate.lock().await;
        self.ensure_session_loaded_inner(session_id).await
    }

    async fn ensure_session_loaded_inner(&self, session_id: SessionId) -> Result<(), SessionError> {
        let total_timer = self.metrics.timer();
        let cached_handle = self.inner.lock().await.sessions.get(&session_id).cloned();
        if let Some(handle) = cached_handle {
            return self
                .ensure_cached_session_loaded(session_id, handle, total_timer)
                .await;
        }
        let Some(store) = &self.store else {
            record_ensure_loaded_duration(&self.metrics, "missing", total_timer.elapsed_ms());
            return Err(SessionError::NotFound(session_id));
        };
        if db::session_db_path(&store.root_path(), session_id).exists() {
            self.load_persistent_session(session_id, store, total_timer)
                .await?;
            return Ok(());
        }
        record_ensure_loaded_duration(&self.metrics, "missing", total_timer.elapsed_ms());
        Err(SessionError::NotFound(session_id))
    }

    async fn ensure_cached_session_loaded(
        &self,
        session_id: SessionId,
        handle: SessionHandle,
        total_timer: bcode_metrics::MetricsTimer,
    ) -> Result<(), SessionError> {
        let Some(store) = &self.store else {
            record_ensure_loaded_duration(&self.metrics, "cached", total_timer.elapsed_ms());
            return Ok(());
        };
        if !db::session_db_path(&store.root_path(), session_id).exists() {
            record_ensure_loaded_duration(&self.metrics, "cached", total_timer.elapsed_ms());
            return Ok(());
        }
        let snapshot = handle.snapshot();
        let refreshed_summary = snapshot.load_status == SessionLoadStatusKind::SummaryOnly;
        let _load_guard = if snapshot.owned {
            None
        } else {
            Some(
                handle
                    .acquire_ownership(SessionOwnershipKind::QueuedCommand)
                    .await?,
            )
        };
        if refreshed_summary {
            // The actor's cached handle (opened once if needed) reloads state and validates
            // readiness; the manager must not open a second connection to the same file. Boxed
            // because session loading sits at the bottom of a deep async chain.
            let refresh_timer = self.metrics.timer();
            Box::pin(handle.reload_state_and_validate_write_readiness()).await?;
            self.metrics.record_histogram(
                "session.manager.ensure_loaded.summary_refresh_duration_ms",
                refresh_timer.elapsed_ms(),
            );
        } else if !snapshot.owned {
            Box::pin(handle.validate_write_readiness()).await?;
        }
        record_ensure_loaded_duration(
            &self.metrics,
            if refreshed_summary {
                "summary_refreshed"
            } else {
                "cached"
            },
            total_timer.elapsed_ms(),
        );
        Ok(())
    }

    /// Acquire the compatibility lease for a persistent session load using one open database.
    ///
    /// The compatibility check before the lease and the re-check after it use the same handle,
    /// which is then returned so the caller can validate readiness, load state, and seed the
    /// actor without reopening the file.
    async fn acquire_session_lease_for_load(
        &self,
        session_id: SessionId,
        store: &SessionStoreExecutor,
    ) -> Result<(SessionLeaseGuard, db::SessionDb), SessionError> {
        use db::SessionStorageCompatibility::{Current, KnownLegacy};

        let root = store.root_path();
        let db = db::SessionDb::open_existing_turso_in_root_observed(
            session_id,
            &root,
            self.metrics.clone(),
        )
        .await?;
        let compatibility = db.storage_compatibility().await?;
        match compatibility {
            Current { .. } => match self
                .acquire_current_session_lease(session_id, store, &root, &db)
                .await?
            {
                SessionLeaseLoadOutcome::Acquired(lease) => Ok((*lease, db)),
                SessionLeaseLoadOutcome::Retry => {
                    let compatibility = db.storage_compatibility().await?;
                    match compatibility {
                        Current { .. } => Err(db::SessionDbError::MigrationHistoryIncompatible {
                            reason: "session storage changed while acquiring ownership".to_owned(),
                        }
                        .into()),
                        KnownLegacy { writer_epoch } => {
                            Err(SessionError::StorageMigrationRequired {
                                actual: writer_epoch,
                                expected: u64::from(db::CURRENT_SESSION_STORAGE_WRITER_EPOCH),
                            })
                        }
                    }
                }
            },
            KnownLegacy { writer_epoch } => Err(SessionError::StorageMigrationRequired {
                actual: writer_epoch,
                expected: u64::from(db::CURRENT_SESSION_STORAGE_WRITER_EPOCH),
            }),
        }
    }

    async fn acquire_current_session_lease(
        &self,
        session_id: SessionId,
        store: &SessionStoreExecutor,
        root: &Path,
        db: &db::SessionDb,
    ) -> Result<SessionLeaseLoadOutcome, SessionError> {
        use db::SessionStorageCompatibility::{Current, KnownLegacy};

        let lease = lease::acquire_session_lease(root, session_id, store.lease_owner())?;
        // Announced even if the load fails from here on: the dead owner's record is gone, so no
        // later load would notice the takeover.
        if lease.took_over() {
            store.announce_takeover(session_id);
        }
        // Re-read through the same connection: a migration that completed between the first
        // check and lease acquisition is visible via the shared WAL without reopening the file.
        let rechecked = db.storage_compatibility().await?;
        match rechecked {
            Current { .. } => Ok(SessionLeaseLoadOutcome::Acquired(Box::new(lease))),
            KnownLegacy { .. } => {
                drop(lease);
                self.metrics
                    .increment_counter("session.manager.storage_migration.race_retry_total");
                Ok(SessionLeaseLoadOutcome::Retry)
            }
        }
    }

    async fn load_persistent_session(
        &self,
        session_id: SessionId,
        store: &SessionStoreExecutor,
        total_timer: bcode_metrics::MetricsTimer,
    ) -> Result<(), SessionError> {
        let load_timer = self.metrics.timer();
        let lease_timer = self.metrics.timer();
        let (lease, db) = self
            .acquire_session_lease_for_load(session_id, store)
            .await?;
        self.metrics.record_histogram(
            "session.manager.ensure_loaded.lease_acquire_duration_ms",
            lease_timer.elapsed_ms(),
        );
        let db_open_timer = self.metrics.timer();
        db.upgrade_storage_on_load().await?;
        db.validate_write_readiness().await?;
        self.metrics.record_histogram(
            "session.manager.ensure_loaded.db_open_duration_ms",
            db_open_timer.elapsed_ms(),
        );
        let state_load_timer = self.metrics.timer();
        let state = self.load_db_session_state(session_id, &db).await?;
        self.metrics.record_histogram(
            "session.manager.ensure_loaded.state_load_duration_ms",
            state_load_timer.elapsed_ms(),
        );
        self.metrics.record_histogram(
            "session.manager.ensure_loaded.load_db_session_duration_ms",
            load_timer.elapsed_ms(),
        );
        let insert_timer = self.metrics.timer();
        let mut inner = self.inner.lock().await;
        // The handle that validated this load becomes the actor's write handle, so the first
        // append does not reopen the file.
        inner.sessions.insert(
            session_id,
            SessionHandle::new_with_db(state, Some(store.clone()), Some(lease), Some(db))
                .with_activity_notifications(self.activity_tx.clone()),
        );
        self.metrics.record_histogram(
            "session.manager.ensure_loaded.insert_handle_duration_ms",
            insert_timer.elapsed_ms(),
        );
        let _ = self.activity_tx.send(session_id);
        record_ensure_loaded_duration(&self.metrics, "db_loaded", total_timer.elapsed_ms());
        Ok(())
    }

    async fn release_persistent_idle_session_resources(&self, session_id: SessionId) {
        if self.store.is_some() {
            let _ = self.release_idle_session_resources(session_id).await;
        }
    }

    /// Return the current persistent catalog discovery status.
    #[must_use]
    pub fn catalog_status(&self) -> CatalogLoadStatus {
        self.catalog_status_rx.borrow().clone()
    }

    /// Subscribe to persistent catalog status changes.
    #[must_use]
    pub fn subscribe_catalog_status(&self) -> watch::Receiver<CatalogLoadStatus> {
        self.catalog_status_rx.clone()
    }

    /// Start loading the persistent catalog in the background if it has not loaded yet.
    ///
    /// # Panics
    ///
    /// Panics outside a Tokio runtime when a persistent catalog load has to be started.
    pub fn start_catalog_load(&self) {
        let Some(store) = self.store.clone() else {
            let _ = self.catalog_status_tx.send(CatalogLoadStatus::Loaded);
            return;
        };
        match self.catalog_status() {
            CatalogLoadStatus::Loaded | CatalogLoadStatus::Loading => return,
            CatalogLoadStatus::NotStarted | CatalogLoadStatus::Failed(_) => {}
        }
        let _ = self.catalog_status_tx.send(CatalogLoadStatus::Loading);
        let registry = Arc::clone(&self.inner);
        let status = self.catalog_status_tx.clone();
        let activity_tx = self.activity_tx.clone();
        tokio::spawn(async move {
            let sessions = match store.load_catalog().await {
                Ok(sessions) => sessions,
                Err(error) => {
                    let _ = status.send(CatalogLoadStatus::Failed(error.to_string()));
                    tracing::warn!(target: "bcode_session::catalog", %error, "failed to load session catalog");
                    return;
                }
            };
            let mut inner = registry.lock().await;
            for (session_id, state) in sessions {
                inner.sessions.entry(session_id).or_insert_with(|| {
                    SessionHandle::new(state, Some(store.clone()), None)
                        .with_activity_notifications(activity_tx.clone())
                });
            }
            drop(inner);
            let _ = status.send(CatalogLoadStatus::Loaded);
        });
    }

    /// Wait until background catalog loading completes.
    ///
    /// # Errors
    ///
    /// Returns an error if catalog loading fails or the catalog status channel closes.
    pub async fn wait_catalog_loaded(&self) -> Result<(), SessionStoreError> {
        self.start_catalog_load();
        let mut status = self.catalog_status_rx.clone();
        loop {
            let value = status.borrow().clone();
            match value {
                CatalogLoadStatus::Loaded => return Ok(()),
                CatalogLoadStatus::Failed(message) => {
                    return Err(SessionStoreError::CatalogLoad(message));
                }
                CatalogLoadStatus::NotStarted | CatalogLoadStatus::Loading => {}
            }
            status.changed().await.map_err(|_| {
                SessionStoreError::CatalogLoad("session catalog status channel closed".to_string())
            })?;
        }
    }

    /// Backfill the current catalog DB from current manifest sidecars and canonical directories.
    ///
    /// This does not open per-session databases or replay event logs.
    ///
    /// # Errors
    ///
    /// Returns an error if catalog backfill fails.
    pub async fn backfill_catalog(&self) -> Result<CatalogBackfill, SessionStoreError> {
        let backfill = self.scan_catalog().await?;
        if let Some(store) = &self.store {
            store.flush_catalog_updates().await;
        }
        Ok(backfill)
    }

    /// Do as [`Self::backfill_catalog`] does, without waiting until the catalog DB is written.
    ///
    /// Afterwards [`Self::discovery_activity_page`] knows every session found.
    ///
    /// # Errors
    ///
    /// Returns an error if the session directories cannot be read.
    pub async fn scan_catalog(&self) -> Result<CatalogBackfill, SessionStoreError> {
        let Some(store) = self.store.clone() else {
            return Ok(CatalogBackfill::default());
        };
        let backfill = store.scan_catalog().await?;
        if backfill.sessions.is_empty() {
            return Ok(backfill);
        }
        let mut inner = self.inner.lock().await;
        for summary in &backfill.sessions {
            inner.sessions.entry(summary.id).or_insert_with(|| {
                SessionHandle::new(
                    SessionState::from_catalog_summary(summary.clone()),
                    Some(store.clone()),
                    None,
                )
                .with_activity_notifications(self.activity_tx.clone())
            });
        }
        Ok(backfill)
    }

    /// Return first-class health for one session without event-log replay or repair.
    pub async fn session_health(&self, session_id: SessionId) -> SessionHealth {
        let Some(store) = &self.store else {
            return if self.inner.lock().await.sessions.contains_key(&session_id) {
                SessionHealth::Ready
            } else {
                SessionHealth::NotFound
            };
        };
        let root = store.root_path();
        let db_path = db::session_db_path(&root, session_id);
        if !db_path.exists() {
            return SessionHealth::NotFound;
        }
        // A loaded session already holds (or will hold) the exclusive Turso file lock through its
        // actor. Probing health through that cached handle avoids a second open that would either
        // wait on our own lock or collide with it; unloaded sessions still probe directly.
        let cached_handle = self.inner.lock().await.sessions.get(&session_id).cloned();
        if let Some(handle) = cached_handle
            && let Ok(health) = handle.health(root.clone()).await
        {
            return health;
        }
        let db = match db::SessionDb::open_existing_turso_in_root(session_id, &root).await {
            Ok(db) => db,
            Err(error) => {
                return SessionHealth::RepairRequired {
                    reason: error.to_string(),
                };
            }
        };
        session_health_from_db(&db, &root, session_id).await
    }
}

/// Compute bounded session health from one open session database.
///
/// Shared by the manager (unloaded sessions) and the session actor (loaded sessions, through the
/// cached write handle) so both report identical classifications.
#[allow(clippy::too_many_lines)]
pub(crate) async fn session_health_from_db(
    db: &db::SessionDb,
    root: &Path,
    session_id: SessionId,
) -> SessionHealth {
    let expected_writer_epoch = u64::from(db::CURRENT_SESSION_STORAGE_WRITER_EPOCH);
    match db.storage_compatibility().await {
        Ok(db::SessionStorageCompatibility::Current { .. }) => {}
        Ok(db::SessionStorageCompatibility::KnownLegacy { writer_epoch }) => {
            let owners = match lease::active_session_owners(root, session_id) {
                Ok(owners) => owners,
                Err(error) => {
                    return SessionHealth::RepairRequired {
                        reason: error.to_string(),
                    };
                }
            };
            if owners.is_empty() {
                return SessionHealth::Migratable {
                    source: writer_epoch,
                    target: expected_writer_epoch,
                };
            }
            return SessionHealth::BlockedOwner {
                source: writer_epoch,
                target: expected_writer_epoch,
                owners,
            };
        }
        Err(db::SessionDbError::WriterIncompatible { actual, expected }) => {
            return SessionHealth::WriterIncompatible { actual, expected };
        }
        Err(error) => {
            return SessionHealth::RepairRequired {
                reason: error.to_string(),
            };
        }
    }
    let expected = match db.last_event_sequence().await {
        Ok(Some(sequence)) => sequence,
        Ok(None) => 0,
        Err(error) => {
            return SessionHealth::RepairRequired {
                reason: error.to_string(),
            };
        }
    };
    let session_state = match db.session_state().await {
        Ok(Some(state)) if state.last_event_seq >= expected => state,
        Ok(Some(state)) => {
            return SessionHealth::ProjectionStale {
                projection: "session_state",
                checkpoint: Some(state.last_event_seq),
                expected,
            };
        }
        Ok(None) => {
            return SessionHealth::ProjectionStale {
                projection: "session_state",
                checkpoint: None,
                expected,
            };
        }
        Err(error) => {
            return SessionHealth::RepairRequired {
                reason: error.to_string(),
            };
        }
    };
    debug_assert!(session_state.last_event_seq >= expected);
    match db
        .materialized_projection_checkpoint(db::MaterializedProjection::ArtifactReferences)
        .await
    {
        Ok(Some(checkpoint)) if checkpoint == expected => SessionHealth::Ready,
        Ok(checkpoint) => SessionHealth::ProjectionStale {
            projection: "artifact_references",
            checkpoint,
            expected,
        },
        Err(error) => SessionHealth::RepairRequired {
            reason: error.to_string(),
        },
    }
}

impl SessionManager {
    /// Require this session to be ready for a durable turn-admission append.
    ///
    /// # Errors
    ///
    /// Returns a session-specific lease, writer-contract, projection, or database error before
    /// user input is persisted.
    pub async fn require_write_readiness(&self, session_id: SessionId) -> Result<(), SessionError> {
        let handle = self.session_handle(session_id).await?;
        handle.validate_write_readiness().await
    }

    /// Create a new session.
    ///
    /// # Errors
    ///
    /// Returns an error if the session-created event cannot be persisted.
    pub async fn create_session(
        &self,
        name: Option<String>,
        working_directory: PathBuf,
    ) -> Result<SessionSummary, SessionError> {
        self.create_session_record(name, working_directory, None, None, None)
            .await
    }

    /// Create a new session that records the application that created it.
    ///
    /// The origin is written once, inside the canonical creation event, and never changes.
    /// It is descriptive only: it does not affect storage, execution or authority.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::InvalidOrigin`] when the origin is out of bounds, before anything
    /// is persisted, or an error if the session-created event cannot be persisted.
    pub async fn create_session_with_origin(
        &self,
        name: Option<String>,
        working_directory: PathBuf,
        origin: Option<bcode_session_models::SessionOrigin>,
    ) -> Result<SessionSummary, SessionError> {
        if let Some(origin) = &origin {
            origin.validate()?;
        }
        self.create_session_record(name, working_directory, None, None, origin)
            .await
    }

    fn create_session_record(
        &self,
        name: Option<String>,
        working_directory: PathBuf,
        execution: Option<ExecutionSessionProvenance>,
        child: Option<bcode_session_models::SessionChildCreateRequest>,
        origin: Option<bcode_session_models::SessionOrigin>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<SessionSummary, SessionError>> + Send + '_>,
    > {
        // Erase the storage implementation's future type at its owning boundary.
        Box::pin(self.create_session_record_inner(
            name,
            working_directory,
            execution,
            child,
            origin,
        ))
    }

    #[allow(clippy::too_many_lines)]
    async fn create_session_record_inner(
        &self,
        name: Option<String>,
        working_directory: PathBuf,
        execution: Option<ExecutionSessionProvenance>,
        child: Option<bcode_session_models::SessionChildCreateRequest>,
        origin: Option<bcode_session_models::SessionOrigin>,
    ) -> Result<SessionSummary, SessionError> {
        let started_at = std::time::Instant::now();
        self.metrics
            .increment_counter("session.manager.create.total");
        let working_directory = normalize_working_directory(&working_directory);
        let id = child
            .as_ref()
            .map_or_else(SessionId::new, |request| request.child_id);
        let (sender, _) = broadcast::channel(512);
        let live_events = SessionLiveEventBroker::new(512);
        let now_ms = self.next_activity_timestamp_ms();
        let summary = SessionSummary {
            parent_id: child.as_ref().map(|request| request.parent_id),
            id,
            name: name.clone(),
            explicit_name: name.clone(),
            derived_title: None,
            automatic_title: None,
            automatic_title_source_sequence: None,
            title_source: if name.is_some() {
                SessionTitleSource::Explicit
            } else {
                SessionTitleSource::EmptyDraft
            },
            client_count: 0,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            working_directory: working_directory.clone(),
            import: None,
            execution: execution.map(|provenance| {
                Box::new(bcode_session_models::ExecutionSessionSummary {
                    provenance,
                    visibility: SessionVisibility::Background,
                })
            }),
            location: None,
            origin: origin.clone(),
        };
        let state = SessionState {
            summary: summary.clone(),
            working_directory: working_directory.clone(),
            clients: BTreeSet::new(),
            events: Some(Vec::new()),
            next_sequence: 0,
            memory_model_revision: 0,
            event_count: 0,
            has_user_message: false,
            current_provider: None,
            current_model: None,
            model_selection_source: bcode_session_models::ModelSelectionSource::default(),
            external_auth_binding: None,
            account_reference: None,
            reasoning_effort: None,
            reasoning_summary: None,
            reasoning_by_model: BTreeMap::new(),
            reasoning_by_model_order: Vec::new(),
            current_agent: None,
            saved_agent: None,
            active_skills: Some(BTreeMap::new()),
            latest_compaction_sequence: None,
            context_epoch: 0,
            context_occupancy: None,
            compaction_checkpoints: BTreeMap::new(),
            turn_evidence: BTreeMap::new(),
            turn_receipts: BTreeMap::new(),
            total_metered_tokens: 0,
            load_status: SessionLoadStatusKind::Current,
            sender,
            live_events,
            live_text_checkpoints: BTreeMap::new(),
            live_text_checkpoint_order: Vec::new(),
            live_text_tombstones: BTreeMap::new(),
            live_text_tombstone_order: Vec::new(),
        };
        let lease = self
            .store
            .as_ref()
            .map(|store| lease::acquire_session_lease(&store.root_path(), id, store.lease_owner()))
            .transpose()?;
        let handle = SessionHandle::new(state, self.store.clone(), lease)
            .with_activity_notifications(self.activity_tx.clone());
        let event = handle
            .append_event(
                SessionEventKind::SessionCreated {
                    name,
                    working_directory,
                    origin: origin.map(Box::new),
                },
                now_ms,
            )
            .await?;
        let child_event = if let Some(request) = child {
            Some(
                handle
                    .append_event(
                        SessionEventKind::ChildSessionCreated {
                            request: Box::new(request),
                            spawning: None,
                        },
                        now_ms,
                    )
                    .await?,
            )
        } else {
            None
        };
        let execution_event = if let Some(execution) = summary.execution.clone() {
            Some(
                handle
                    .append_event(
                        SessionEventKind::ExecutionSessionCreated {
                            provenance: Box::new(execution.provenance),
                            visibility: execution.visibility,
                        },
                        now_ms,
                    )
                    .await?,
            )
        } else {
            None
        };
        self.inner.lock().await.sessions.insert(id, handle);
        self.release_persistent_idle_session_resources(id).await;
        self.publish_committed_mutation(event, summary.clone());
        // In-memory children publish sequence zero, so also deliver the relationship
        // before later prompts. Otherwise contiguous observers wait forever for 1.
        if let Some(event) = child_event {
            self.publish_committed_mutation(event, summary.clone());
        }
        if let Some(event) = execution_event {
            self.publish_committed_mutation(event, summary.clone());
        }
        self.metrics
            .record_histogram("session.manager.create.duration_ms", elapsed_ms(started_at));
        Ok(summary)
    }

    /// Admit one shared-session execution under an exclusive per-parent permit.
    ///
    /// The returned permit must remain alive for the full execution. This is the only supported
    /// admission boundary for `shared_sequential` workflow work.
    ///
    /// # Errors
    ///
    /// Returns an error when provenance is invalid or targets a different parent, or the parent
    /// session is unavailable.
    pub async fn admit_shared_execution_session(
        &self,
        parent: SessionId,
        provenance: &ExecutionSessionProvenance,
    ) -> Result<SharedExecutionSessionPermit, SessionError> {
        let session_id = shared_execution_session(parent, provenance)?;
        self.session_summary(session_id).await?;
        let lock = {
            let mut locks = self.shared_execution_locks.lock().await;
            Arc::clone(
                locks
                    .entry(session_id)
                    .or_insert_with(|| Arc::new(Mutex::new(()))),
            )
        };
        Ok(SharedExecutionSessionPermit {
            session_id,
            observation: Arc::new(SharedExecutionSessionObservation {
                provenance: provenance.clone(),
                held: std::sync::atomic::AtomicBool::new(true),
            }),
            _permit: lock.lock_owned().await,
        })
    }

    /// Create a fresh isolated background execution session.
    ///
    /// The child inherits the parent's normalized working directory. Call
    /// [`Self::create_fresh_execution_session_in_worktree`] for an explicitly declared worktree.
    ///
    /// # Errors
    ///
    /// Returns an error when the parent is unavailable, provenance is invalid, the requested
    /// directory differs from the parent's, or persistence fails.
    pub async fn create_fresh_execution_session(
        &self,
        name: Option<String>,
        mut provenance: ExecutionSessionProvenance,
        working_directory: Option<PathBuf>,
    ) -> Result<SessionSummary, SessionError> {
        provenance.context_mode = ExecutionSessionContextMode::FreshIsolated;
        provenance.parent_generation = None;
        let parent = self.session_summary(provenance.parent_session_id).await?;
        let working_directory = match working_directory {
            None => parent.working_directory.clone(),
            Some(working_directory)
                if normalize_working_directory(&working_directory)
                    == normalize_working_directory(&parent.working_directory) =>
            {
                parent.working_directory.clone()
            }
            Some(_) => {
                return Err(SessionError::InvalidExecutionSessionProvenance(
                    "fresh child working directory must inherit its parent; use the declared-worktree API for isolation"
                        .to_string(),
                ));
            }
        };
        validate_execution_session_provenance(Some(&provenance))?;
        self.create_session_record(name, working_directory, Some(provenance), None, None)
            .await
    }

    /// Create a fresh isolated execution session in an explicitly declared worktree.
    ///
    /// This low-level boundary expects a path already validated by the owning worktree domain and
    /// does not check it. Product hosts must call `bcode_worktree::validate_registered_worktree`
    /// first.
    ///
    /// # Errors
    ///
    /// Returns an error when the parent is unavailable, provenance is invalid, or persistence
    /// fails.
    pub async fn create_fresh_execution_session_in_worktree(
        &self,
        name: Option<String>,
        mut provenance: ExecutionSessionProvenance,
        worktree_directory: &Path,
    ) -> Result<SessionSummary, SessionError> {
        provenance.context_mode = ExecutionSessionContextMode::FreshIsolated;
        provenance.parent_generation = None;
        self.session_summary(provenance.parent_session_id).await?;
        validate_execution_session_provenance(Some(&provenance))?;
        self.create_session_record(
            name,
            worktree_directory.to_path_buf(),
            Some(provenance),
            None,
            None,
        )
        .await
    }

    /// Clone a background execution session from one exact parent generation.
    ///
    /// # Errors
    ///
    /// Returns an error when the parent generation changed, provenance is invalid, the requested
    /// directory is inconsistent, or persistence fails.
    pub async fn create_fixed_generation_execution_session(
        &self,
        name: Option<String>,
        mut provenance: ExecutionSessionProvenance,
        parent_generation: u64,
        working_directory: Option<PathBuf>,
    ) -> Result<SessionSummary, SessionError> {
        provenance.context_mode = ExecutionSessionContextMode::FixedGenerationFork;
        provenance.parent_generation = Some(parent_generation);
        let parent = self.session_summary(provenance.parent_session_id).await?;
        let working_directory = match working_directory {
            None => parent.working_directory.clone(),
            Some(working_directory)
                if normalize_working_directory(&working_directory)
                    == normalize_working_directory(&parent.working_directory) =>
            {
                parent.working_directory.clone()
            }
            Some(_) => {
                return Err(SessionError::InvalidExecutionSessionProvenance(
                    "fixed-generation child working directory must inherit its parent".to_string(),
                ));
            }
        };
        let current = self
            .current_session_generation(provenance.parent_session_id)
            .await?;
        if current != parent_generation {
            return Err(SessionError::CloneGenerationChanged {
                session_id: provenance.parent_session_id,
                expected: parent_generation,
                current,
            });
        }
        let mut request =
            Self::execution_derivation_request(name, &provenance, &parent, parent_generation);
        request.destination_working_directory = Some(working_directory);
        let outcome = self.derive_execution_session(request, provenance).await?;
        let bcode_session_models::SessionDerivationTerminalOutcome::Succeeded { session } = outcome
        else {
            return Err(SessionError::InvalidExecutionSessionProvenance(
                "fixed-generation derivation did not succeed".to_owned(),
            ));
        };
        Ok(*session)
    }

    /// Clone a background execution session from one previously admitted exact parent generation.
    ///
    /// Unlike [`Self::create_fixed_generation_execution_session`], later parent events do not
    /// invalidate this operation. The clone includes only events through `parent_generation`, so
    /// workflow-owned status events appended after start admission cannot contaminate the child.
    ///
    /// # Errors
    ///
    /// Returns an error when the pinned generation is unknown/future, provenance is invalid, the
    /// requested directory is inconsistent, or persistence fails.
    pub async fn create_pinned_generation_execution_session(
        &self,
        name: Option<String>,
        mut provenance: ExecutionSessionProvenance,
        parent_generation: u64,
        working_directory: Option<PathBuf>,
    ) -> Result<SessionSummary, SessionError> {
        provenance.context_mode = ExecutionSessionContextMode::FixedGenerationFork;
        provenance.parent_generation = Some(parent_generation);
        let parent = self.session_summary(provenance.parent_session_id).await?;
        let working_directory = match working_directory {
            None => parent.working_directory.clone(),
            Some(working_directory)
                if normalize_working_directory(&working_directory)
                    == normalize_working_directory(&parent.working_directory) =>
            {
                parent.working_directory.clone()
            }
            Some(_) => {
                return Err(SessionError::InvalidExecutionSessionProvenance(
                    "fixed-generation execution session must inherit its parent's working directory"
                        .to_string(),
                ));
            }
        };
        let current = self
            .current_session_generation(provenance.parent_session_id)
            .await?;
        if parent_generation > current {
            return Err(SessionError::CloneGenerationChanged {
                session_id: provenance.parent_session_id,
                expected: parent_generation,
                current,
            });
        }
        let mut request =
            Self::execution_derivation_request(name, &provenance, &parent, parent_generation);
        request.source_policy = bcode_session_models::SessionDerivationSourcePolicy::StablePrefix;
        request.destination_working_directory = Some(working_directory);
        let outcome = self.derive_execution_session(request, provenance).await?;
        let bcode_session_models::SessionDerivationTerminalOutcome::Succeeded { session } = outcome
        else {
            return Err(SessionError::InvalidExecutionSessionProvenance(
                "pinned-generation derivation did not succeed".to_owned(),
            ));
        };
        Ok(*session)
    }

    /// Clone a fixed-generation execution session into an explicitly declared worktree.
    ///
    /// # Errors
    ///
    /// Returns an error when the parent generation changed, provenance is invalid, or persistence
    /// fails. The worktree directory is not checked here.
    pub async fn create_fixed_generation_execution_session_in_worktree(
        &self,
        name: Option<String>,
        mut provenance: ExecutionSessionProvenance,
        parent_generation: u64,
        worktree_directory: &Path,
    ) -> Result<SessionSummary, SessionError> {
        provenance.context_mode = ExecutionSessionContextMode::FixedGenerationFork;
        provenance.parent_generation = Some(parent_generation);
        let working_directory = worktree_directory.to_path_buf();
        let source = self.session_summary(provenance.parent_session_id).await?;
        let current = self
            .current_session_generation(provenance.parent_session_id)
            .await?;
        if current != parent_generation {
            return Err(SessionError::CloneGenerationChanged {
                session_id: provenance.parent_session_id,
                expected: parent_generation,
                current,
            });
        }
        let mut request =
            Self::execution_derivation_request(name, &provenance, &source, parent_generation);
        request.destination_working_directory = Some(working_directory);
        let outcome = self.derive_execution_session(request, provenance).await?;
        let bcode_session_models::SessionDerivationTerminalOutcome::Succeeded { session } = outcome
        else {
            return Err(SessionError::InvalidExecutionSessionProvenance(
                "worktree fixed-generation derivation did not succeed".to_owned(),
            ));
        };
        Ok(*session)
    }

    /// Set or clear a persisted composer draft for a session.
    ///
    /// Empty text clears the persisted draft without appending a session event.
    ///
    /// # Errors
    ///
    /// Returns an error if the session does not exist or the draft cannot be written. A manager
    /// without persistent storage returns [`SessionError::NotFound`].
    pub async fn set_session_composer_draft(
        &self,
        session_id: SessionId,
        text: String,
    ) -> Result<(), SessionError> {
        let handle = self.session_handle(session_id).await?;
        handle
            .set_composer_draft(text, self.next_activity_timestamp_ms())
            .await
    }

    /// Return a persisted composer draft for a session.
    ///
    /// # Errors
    ///
    /// Returns an error if the session does not exist or the draft cannot be read.
    pub async fn session_composer_draft(
        &self,
        session_id: SessionId,
    ) -> Result<Option<String>, SessionError> {
        let handle = self.session_handle(session_id).await?;
        handle.composer_draft().await
    }

    /// Queue, remove, or list native input held with a session until its native agent can
    /// take it. Returns what remains held, oldest first.
    ///
    /// # Errors
    ///
    /// Returns an error if the session does not exist or the queue cannot be read or written.
    /// A manager without persistent storage lists nothing and returns
    /// [`SessionError::NotFound`] for changes.
    pub async fn native_input_queue(
        &self,
        session_id: SessionId,
        change: actor::NativeInputQueueChange,
    ) -> Result<Vec<bcode_session_models::external_harness::QueuedNativeInput>, SessionError> {
        let handle = self.session_handle(session_id).await?;
        handle.native_input_queue(change).await
    }

    /// Set or clear a launch-cwd-scoped draft-session composer draft.
    ///
    /// Empty text clears the persisted draft without creating a session. A manager without
    /// persistent storage discards the text.
    ///
    /// # Errors
    ///
    /// Returns an error if the draft cannot be written.
    pub async fn set_draft_session_composer_draft(
        &self,
        launch_working_directory: PathBuf,
        text: String,
    ) -> Result<(), SessionError> {
        let Some(store) = &self.store else {
            return Ok(());
        };
        let launch_working_directory = normalize_working_directory(&launch_working_directory);
        let db = db::GlobalSessionDb::initialize_turso_in_root(&store.root_path()).await?;
        let result = db
            .set_draft_session_composer_draft(
                &launch_working_directory,
                &text,
                self.next_activity_timestamp_ms(),
            )
            .await;
        let close = db.close().await;
        result?;
        close?;
        Ok(())
    }

    /// Return a launch-cwd-scoped draft-session composer draft.
    ///
    /// # Errors
    ///
    /// Returns an error if the draft cannot be read.
    pub async fn draft_session_composer_draft(
        &self,
        launch_working_directory: PathBuf,
    ) -> Result<Option<String>, SessionError> {
        let Some(store) = &self.store else {
            return Ok(None);
        };
        let launch_working_directory = normalize_working_directory(&launch_working_directory);
        let db = db::GlobalSessionDb::initialize_turso_in_root(&store.root_path()).await?;
        let draft = db
            .draft_session_composer_draft(&launch_working_directory)
            .await;
        let close = db.close().await;
        let draft = draft?;
        close?;
        Ok(draft)
    }

    /// List known sessions for a working directory, excluding background execution sessions.
    ///
    /// Starts the background catalog load if needed but does not wait for it, so the list can be
    /// incomplete until [`Self::catalog_loaded`].
    pub async fn list_sessions(&self, working_directory: &Path) -> Vec<SessionSummary> {
        self.list_sessions_with_background(working_directory, false)
            .await
    }

    /// List sessions for a working directory, optionally including background execution sessions.
    ///
    /// Like [`Self::list_sessions`], this does not wait for the catalog load.
    pub async fn list_sessions_with_background(
        &self,
        working_directory: &Path,
        include_background: bool,
    ) -> Vec<SessionSummary> {
        self.start_catalog_load();
        let sessions = self.cached_sessions(working_directory).await;
        if include_background {
            sessions
        } else {
            sessions
                .into_iter()
                .filter(SessionSummary::is_picker_visible)
                .collect()
        }
    }

    /// List already-loaded sessions for a working directory, including background execution
    /// sessions, without touching persistent storage.
    pub async fn cached_sessions(&self, working_directory: &Path) -> Vec<SessionSummary> {
        let working_directory = normalize_working_directory(working_directory);
        let handles = {
            let inner = self.inner.lock().await;
            inner.sessions.values().cloned().collect::<Vec<_>>()
        };
        sorted_session_summaries(handles, &working_directory)
    }

    /// Read at most 128 native catalog identities after an exclusive ID cursor.
    /// Discovery must already be complete; no storage loading or repair is triggered.
    /// # Errors
    /// Returns an error while catalog discovery is incomplete or degraded.
    pub async fn usage_catalog_page(
        &self,
        after: Option<SessionId>,
    ) -> Result<Vec<SessionId>, SessionError> {
        use std::ops::Bound::{Excluded, Unbounded};
        if !self.catalog_loaded() {
            return Err(SessionError::EventSerialization(
                "session catalog is not completely loaded".into(),
            ));
        }
        let inner = self.inner.lock().await;
        Ok(inner
            .sessions
            .range((after.map_or(Unbounded, Excluded), Unbounded))
            .take(128)
            .map(|(id, _)| *id)
            .collect())
    }

    /// Return one stable bounded page of native session summaries ordered by update time and ID.
    ///
    /// The order is ascending and the timestamp bounds are inclusive. An empty `session_ids` set
    /// selects from every loaded session. The cursor is exclusive.
    /// This method retains at most `limit + 1` summaries while scanning the loaded catalog, and
    /// returns all of them, so a result longer than `limit` means that more follow.
    pub async fn session_summaries_page(
        &self,
        session_ids: &BTreeSet<SessionId>,
        after_timestamp_ms: Option<u64>,
        before_timestamp_ms: Option<u64>,
        cursor: Option<(u64, SessionId)>,
        limit: usize,
    ) -> Vec<SessionSummary> {
        let inner = self.inner.lock().await;
        let retain = limit.saturating_add(1);
        let mut selected = BTreeMap::new();
        for handle in inner.sessions.values() {
            let summary = handle.snapshot().summary;
            if (!session_ids.is_empty() && !session_ids.contains(&summary.id))
                || after_timestamp_ms.is_some_and(|after| summary.updated_at_ms < after)
                || before_timestamp_ms.is_some_and(|before| summary.updated_at_ms > before)
                || cursor.is_some_and(|cursor| (summary.updated_at_ms, summary.id) <= cursor)
            {
                continue;
            }
            selected.insert((summary.updated_at_ms, summary.id), summary);
            if selected.len() > retain {
                selected.pop_last();
            }
        }
        selected.into_values().collect()
    }

    /// List all already-loaded sessions, including inspectable background execution sessions.
    pub async fn all_session_summaries(&self) -> Vec<SessionSummary> {
        self.all_session_catalog_entries()
            .await
            .into_iter()
            .map(|entry| entry.summary)
            .collect()
    }

    /// Read a bounded window of already-loaded summaries without cloning all handles.
    ///
    /// Returns at most 256 summaries, whatever `limit` asks, in ID order after `after`.
    pub async fn loaded_catalog_page(
        &self,
        after: Option<SessionId>,
        limit: usize,
    ) -> Vec<SessionSummary> {
        use std::ops::Bound::{Excluded, Unbounded};
        let inner = self.inner.lock().await;
        let bounds = (after.map_or(Unbounded, Excluded), Unbounded);
        inner
            .sessions
            .range(bounds)
            .take(limit.min(256))
            .map(|(_, handle)| handle.snapshot().summary)
            .collect()
    }

    /// Read persistent sessions in recent-activity order, with this manager's latest changes.
    ///
    /// The catalog DB is written with a delay. A session this manager created, changed or
    /// deleted is therefore merged into the page from memory until its row is written. Sessions
    /// that are on disk but not in the catalog DB are missing until [`Self::scan_catalog`] ran.
    /// Nothing is written, and no per-session database is opened.
    ///
    /// A manager without persistent storage returns no candidates; see
    /// [`Self::loaded_catalog_activity_page`].
    ///
    /// # Errors
    ///
    /// Returns an error for a `limit` outside 1 to 256, and when the catalog DB cannot be read.
    pub async fn discovery_activity_page(
        &self,
        after: Option<bcode_session_models::SessionCatalogPosition>,
        include_boundary: bool,
        limit: usize,
    ) -> Result<Vec<SessionDiscoveryCandidate>, SessionStoreError> {
        match &self.store {
            Some(store) => {
                store
                    .discovery_activity_page(after, include_boundary, limit)
                    .await
            }
            None => Ok(Vec::new()),
        }
    }

    /// Select a bounded recent-activity window from an in-memory session manager.
    ///
    /// Returns at most 256 candidates, whatever `limit` asks.
    pub async fn loaded_catalog_activity_page(
        &self,
        after: Option<bcode_session_models::SessionCatalogPosition>,
        limit: usize,
    ) -> Vec<SessionDiscoveryCandidate> {
        let inner = self.inner.lock().await;
        let mut selected = BTreeMap::new();
        for handle in inner.sessions.values() {
            let summary = handle.snapshot().summary;
            let position = bcode_session_models::SessionCatalogPosition::of(&summary);
            if after.is_some_and(|after| position.sort_key() <= after.sort_key()) {
                continue;
            }
            selected.insert(
                position.sort_key(),
                SessionDiscoveryCandidate {
                    position,
                    summary: Some(summary),
                },
            );
            if selected.len() > limit.min(256) {
                selected.pop_last();
            }
        }
        selected.into_values().collect()
    }

    /// Return catalog entries, including load status, for all sessions currently in memory.
    ///
    /// Starts the background catalog load if needed but does not wait for it.
    pub async fn all_session_catalog_entries(&self) -> Vec<SessionCatalogEntry> {
        self.start_catalog_load();
        let handles = {
            let inner = self.inner.lock().await;
            inner.sessions.values().cloned().collect::<Vec<_>>()
        };
        handles
            .into_iter()
            .map(|handle| SessionCatalogEntry::from_snapshot(handle.snapshot()))
            .collect()
    }

    #[cfg(test)]
    fn fail_next_catalog_flush_before_commit(&self) {
        if let Some(store) = &self.store {
            store.fail_next_catalog_flush_before_commit();
        }
    }

    #[cfg(test)]
    async fn pending_catalog_updates(&self) -> usize {
        match &self.store {
            Some(store) => store.pending_catalog_updates().await,
            None => 0,
        }
    }

    /// Flush pending derived catalog summaries.
    pub async fn flush_catalog_updates(&self) {
        if let Some(store) = &self.store {
            store.flush_catalog_updates().await;
        }
    }

    /// Stop catalog update scheduling after a final bounded flush.
    pub async fn shutdown_catalog_updates(&self) {
        if let Some(store) = &self.store {
            store.shutdown_catalog_updates().await;
        }
    }

    /// Return true once the persistent session catalog has been discovered.
    #[must_use]
    pub fn catalog_loaded(&self) -> bool {
        matches!(self.catalog_status(), CatalogLoadStatus::Loaded)
    }

    /// Rename a session.
    ///
    /// Whitespace runs in `name` are collapsed; `None` or a blank name clears it.
    ///
    /// # Errors
    ///
    /// Returns an error when:
    ///
    /// * the session does not exist
    /// * the rename event cannot be persisted
    pub async fn rename_session(
        &self,
        session_id: SessionId,
        name: Option<String>,
    ) -> Result<SessionEvent, SessionError> {
        self.ensure_session_loaded(session_id).await?;
        let normalized_name = normalize_session_name(name);
        let result = async {
            let handle = self.session_handle(session_id).await?;
            let activity_timestamp_ms = self.next_activity_timestamp_ms();
            handle
                .append_event(
                    SessionEventKind::SessionRenamed {
                        name: normalized_name,
                    },
                    activity_timestamp_ms,
                )
                .await
        }
        .await;
        self.release_persistent_idle_session_resources(session_id)
            .await;
        result
    }

    /// Change a session's canonical working directory.
    ///
    /// Returns `None`, appending nothing, when the directory is unchanged.
    ///
    /// # Errors
    ///
    /// Returns an error when the session does not exist or the event cannot be persisted.
    pub async fn change_session_working_directory(
        &self,
        session_id: SessionId,
        new_working_directory: PathBuf,
    ) -> Result<Option<SessionEvent>, SessionError> {
        self.ensure_session_loaded(session_id).await?;
        let result = async {
            let handle = self.session_handle(session_id).await?;
            let old_working_directory = handle.working_directory().await?;
            let new_working_directory = normalize_working_directory(&new_working_directory);
            if old_working_directory == new_working_directory {
                return Ok(None);
            }
            let activity_timestamp_ms = self.next_activity_timestamp_ms();
            let event = handle
                .append_event(
                    SessionEventKind::WorkingDirectoryChanged {
                        old_working_directory,
                        new_working_directory,
                    },
                    activity_timestamp_ms,
                )
                .await?;
            Ok(Some(event))
        }
        .await;
        self.release_persistent_idle_session_resources(session_id)
            .await;
        result
    }

    /// Import a fully normalized external session as a native Bcode session.
    ///
    /// Normalized compaction checkpoints summarize the preceding imported prefix;
    /// their boundaries are rebased to committed canonical event sequences.
    ///
    /// The import record and all events are committed together. When that fails, the session
    /// made for them is removed again.
    ///
    /// # Errors
    ///
    /// Returns an error if session creation or event persistence fails.
    pub async fn import_session(
        &self,
        name: Option<String>,
        working_directory: PathBuf,
        import: SessionImportSummary,
        events: Vec<(SessionEventKind, Option<SessionEventProvenance>)>,
    ) -> Result<SessionSummary, SessionError> {
        self.import_session_with_origin(name, working_directory, import, events, None)
            .await
    }

    /// Import a fully normalized external session and record the application it belongs to.
    ///
    /// Commits like [`Self::import_session`].
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::InvalidOrigin`] for an out-of-bounds origin before anything is
    /// persisted, or an error if session creation or event persistence fails.
    pub async fn import_session_with_origin(
        &self,
        name: Option<String>,
        working_directory: PathBuf,
        import: SessionImportSummary,
        events: Vec<(SessionEventKind, Option<SessionEventProvenance>)>,
        origin: Option<bcode_session_models::SessionOrigin>,
    ) -> Result<SessionSummary, SessionError> {
        let session = self
            .create_session_with_origin(name, working_directory, origin)
            .await?;
        let record = SessionEventKind::SessionImported {
            source_id: import.source_id,
            source_display_name: import.source_display_name,
            external_session_id: import.external_session_id,
            imported_at_ms: import.imported_at_ms,
            content_digest: import.content_digest,
        };
        let events = std::iter::once((record, None)).chain(events).collect();
        if let Err(error) = self.append_imported_events(session.id, events).await {
            // Nothing was imported, so nothing may stay in the session list.
            if let Err(cleanup) = self.delete_session(session.id).await {
                tracing::warn!(session_id = %session.id, %cleanup, "a failed import left its session");
            }
            return Err(error);
        }
        self.session_summary(session.id).await
    }

    /// Delete a session.
    ///
    /// The session's directory below `session-artifacts` stays; the caller must remove it.
    ///
    /// # Errors
    ///
    /// Returns an error when:
    ///
    /// * the session does not exist
    /// * the session has connected clients
    /// * the persistent session data cannot be removed
    pub async fn delete_session(
        &self,
        session_id: SessionId,
    ) -> Result<SessionSummary, SessionError> {
        let handle = self.session_handle(session_id).await?;
        // Once the session is out of the map and until its files are gone, a load would bring
        // back a half-deleted session. Loads wait here instead, and then find nothing.
        let gate = self.session_load_gate(session_id).await;
        let _guard = gate.lock().await;
        let session = handle.summary().await?;
        if handle.client_count() != 0 {
            return Err(SessionError::ConnectedClients(session_id));
        }
        self.inner
            .lock()
            .await
            .sessions
            .remove(&session_id)
            .ok_or(SessionError::NotFound(session_id))?;
        handle.shutdown().await?;
        if let Some(store) = &self.store {
            store
                .delete_catalog_session(session_id, session.updated_at_ms)
                .await;
            let session_dir = db::session_dir_path(&store.root_path(), session_id);
            if session_dir.exists() {
                match std::fs::remove_dir_all(&session_dir) {
                    Ok(()) => {}
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(error) => return Err(SessionStoreError::Io(error).into()),
                }
            }
        }
        self.inner.lock().await.load_gates.remove(&session_id);
        let _ = self.activity_tx.send(session_id);
        if let Some(parent) = session.parent_id {
            let _ = self.activity_tx.send(parent);
        }
        Ok(session)
    }

    /// Return a summary for one session.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] when the session does not exist.
    pub async fn session_summary(
        &self,
        session_id: SessionId,
    ) -> Result<SessionSummary, SessionError> {
        let handle = self.session_handle(session_id).await?;
        handle.summary().await
    }

    /// Return the durable working directory associated with a session.
    ///
    /// This is the canonical cwd for all session-scoped server runtime,
    /// including prompts, policy checks, and tool execution.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] when the session does not exist.
    pub async fn session_working_directory(
        &self,
        session_id: SessionId,
    ) -> Result<PathBuf, SessionError> {
        let handle = self.session_handle(session_id).await?;
        handle.working_directory().await
    }

    /// Return the complete durable event history for explicit export/debug/history commands only.
    ///
    /// This API performs a full canonical event read. Do not call it from normal UI, attach,
    /// prompt/model-context, catalog, or background maintenance paths. Use bounded pages,
    /// projection windows, or typed read models for runtime flows.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] when the session does not exist.
    pub async fn session_history(
        &self,
        session_id: SessionId,
    ) -> Result<Vec<SessionEvent>, SessionError> {
        let gate = self.session_load_gate(session_id).await;
        let _guard = gate.lock().await;
        let cached_handle = self.inner.lock().await.sessions.get(&session_id).cloned();
        if let Some(handle) = cached_handle {
            return handle.history().await;
        }
        let Some(store) = &self.store else {
            return Err(SessionError::NotFound(session_id));
        };
        if !db::session_db_path(&store.root_path(), session_id).exists() {
            return Err(SessionError::NotFound(session_id));
        }
        let db = db::SessionDb::open_existing_turso_in_root(session_id, &store.root_path()).await?;
        Ok(db.all_events().await?)
    }

    /// Capture bounded request-only milestone generation input without write admission.
    /// # Errors
    /// Rejects invalid budgets, missing storage or incompatible/stale projections.
    pub async fn session_milestone_context(
        &self,
        session_id: SessionId,
        max_bytes: usize,
        max_turns: usize,
    ) -> Result<bcode_session_models::SessionMilestoneContext, SessionError> {
        let gate = self.session_load_gate(session_id).await;
        let _guard = gate.lock().await;
        let cached_handle = self.inner.lock().await.sessions.get(&session_id).cloned();
        if let Some(handle) = cached_handle {
            return handle.milestone_context(max_bytes, max_turns).await;
        }
        let Some(store) = &self.store else {
            return Err(SessionError::NotFound(session_id));
        };
        if !db::session_db_path(&store.root_path(), session_id).exists() {
            return Err(SessionError::NotFound(session_id));
        }
        let db = db::SessionDb::open_existing_turso_in_root(session_id, &store.root_path()).await?;
        db.validate_read_readiness().await?;
        Ok(db.milestone_context(max_bytes, max_turns).await?)
    }

    /// List durable milestones without admitting a writer or loading a generation plugin.
    /// # Errors
    /// Returns invalid-query, missing-session, compatibility or storage errors. Sessions without
    /// persistent storage return [`SessionError::NotFound`].
    pub async fn session_milestones(
        &self,
        session_id: SessionId,
        query: bcode_session_models::SessionMilestoneQuery,
    ) -> Result<bcode_session_models::SessionMilestonePage, SessionError> {
        let gate = self.session_load_gate(session_id).await;
        let _guard = gate.lock().await;
        let cached_handle = self.inner.lock().await.sessions.get(&session_id).cloned();
        if let Some(handle) = cached_handle {
            return handle.milestones(query).await;
        }
        let Some(store) = &self.store else {
            return Err(SessionError::NotFound(session_id));
        };
        if !db::session_db_path(&store.root_path(), session_id).exists() {
            return Err(SessionError::NotFound(session_id));
        }
        let db = db::SessionDb::open_existing_turso_in_root(session_id, &store.root_path()).await?;
        Ok(db.milestones(query).await?)
    }

    /// Inspect an exact durable evaluation job without write admission.
    /// # Errors
    /// Returns missing-session, compatibility or storage errors.
    pub async fn session_milestone_evaluation(
        &self,
        session_id: SessionId,
        evaluation_id: &str,
    ) -> Result<Option<bcode_session_models::SessionMilestoneEvaluationStatus>, SessionError> {
        let gate = self.session_load_gate(session_id).await;
        let _guard = gate.lock().await;
        let cached_handle = self.inner.lock().await.sessions.get(&session_id).cloned();
        if let Some(handle) = cached_handle {
            return handle.milestone_evaluation_status(evaluation_id).await;
        }
        let Some(store) = &self.store else {
            return Err(SessionError::NotFound(session_id));
        };
        if !db::session_db_path(&store.root_path(), session_id).exists() {
            return Err(SessionError::NotFound(session_id));
        }
        let db = db::SessionDb::open_existing_turso_in_root(session_id, &store.root_path()).await?;
        Ok(db.milestone_evaluation_status(evaluation_id).await?)
    }

    /// Inspect the latest durable scheduling checkpoint with bounded indexed work.
    /// # Errors
    /// Returns missing-session, compatibility or storage errors.
    pub async fn session_milestone_evaluation_checkpoint(
        &self,
        session_id: SessionId,
    ) -> Result<Option<bcode_session_models::SessionMilestoneEvaluationStatus>, SessionError> {
        let gate = self.session_load_gate(session_id).await;
        let _guard = gate.lock().await;
        let cached_handle = self.inner.lock().await.sessions.get(&session_id).cloned();
        if let Some(handle) = cached_handle {
            return handle.milestone_evaluation_checkpoint().await;
        }
        let Some(store) = &self.store else {
            return Err(SessionError::NotFound(session_id));
        };
        if !db::session_db_path(&store.root_path(), session_id).exists() {
            return Err(SessionError::NotFound(session_id));
        }
        let db = db::SessionDb::open_existing_turso_in_root(session_id, &store.root_path()).await?;
        Ok(db.milestone_evaluation_checkpoint().await?)
    }

    /// Admit a durable milestone evaluation through the owning session actor.
    ///
    /// Returns `false` for an exact retry of an evaluation already admitted.
    /// # Errors
    /// Rejects stale admission, invalid boundaries, ownership and storage failures.
    pub async fn request_session_milestone_evaluation(
        &self,
        session_id: SessionId,
        request: bcode_session_models::SessionMilestoneEvaluationRequest,
    ) -> Result<bool, SessionError> {
        self.ensure_session_loaded(session_id).await?;
        let result = async {
            self.session_handle(session_id)
                .await?
                .request_milestone_evaluation(request)
                .await
        }
        .await;
        self.release_persistent_idle_session_resources(session_id)
            .await;
        result
    }
    /// Publish a durable milestone through the owning actor.
    /// # Errors
    /// Rejects stale or conflicting results and ownership/storage failures.
    pub async fn publish_session_milestone(
        &self,
        session_id: SessionId,
        request: bcode_session_models::SessionMilestonePublicationRequest,
    ) -> Result<(), SessionError> {
        self.ensure_session_loaded(session_id).await?;
        let result = async {
            self.session_handle(session_id)
                .await?
                .publish_milestone(request)
                .await
        }
        .await;
        self.release_persistent_idle_session_resources(session_id)
            .await;
        result
    }
    /// Complete an evaluation, including successful no-milestone outcomes.
    /// # Errors
    /// Rejects stale/unknown jobs and ownership/storage failures.
    pub async fn complete_session_milestone_evaluation(
        &self,
        session_id: SessionId,
        completion: bcode_session_models::SessionMilestoneEvaluationCompletion,
    ) -> Result<(), SessionError> {
        self.ensure_session_loaded(session_id).await?;
        let result = async {
            self.session_handle(session_id)
                .await?
                .complete_milestone_evaluation(completion)
                .await
        }
        .await;
        self.release_persistent_idle_session_resources(session_id)
            .await;
        result
    }

    /// Return the current canonical session generation using a bounded one-event tail read.
    ///
    /// Empty sessions have generation `0`.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] when the session does not exist or an error when the
    /// canonical tail cannot be read boundedly.
    pub async fn current_session_generation(
        &self,
        session_id: SessionId,
    ) -> Result<u64, SessionError> {
        let page = self
            .session_history_page(
                session_id,
                SessionHistoryQuery {
                    cursor: None,
                    limit: 1,
                    direction: SessionHistoryDirection::Backward,
                },
            )
            .await?;
        Ok(page.events.first().map_or(0, |event| event.sequence))
    }

    /// Return a bounded page of replayable history for a session.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] when the session does not exist, or an error if the
    /// requested limit exceeds the normal-read bound or canonical events cannot be read.
    pub async fn session_history_page(
        &self,
        session_id: SessionId,
        query: SessionHistoryQuery,
    ) -> Result<SessionHistoryPage, SessionError> {
        let gate = self.session_load_gate(session_id).await;
        let _guard = gate.lock().await;
        let cached_handle = self.inner.lock().await.sessions.get(&session_id).cloned();
        if let Some(handle) = cached_handle {
            return handle.history_page(query).await;
        }
        let Some(store) = &self.store else {
            return Err(SessionError::NotFound(session_id));
        };
        if !db::session_db_path(&store.root_path(), session_id).exists() {
            return Err(SessionError::NotFound(session_id));
        }
        let db = db::SessionDb::open_existing_turso_in_root(session_id, &store.root_path()).await?;
        Ok(db.history_page(query).await?)
    }

    /// Return a bounded canonical history page without waiting for another process.
    ///
    /// Reads like [`Self::session_history_page`], but tries only once to open the session
    /// database. Use it for best-effort reads that must not wait while another daemon has the
    /// session open.
    ///
    /// # Errors
    ///
    /// * [`SessionError::NotFound`] when the session does not exist.
    /// * [`SessionError::Db`] when the database cannot be opened or read. Its
    ///   [`is_lock_error`](db::SessionDbError::is_lock_error) tells that another process has it
    ///   open.
    pub async fn try_session_history_page(
        &self,
        session_id: SessionId,
        query: SessionHistoryQuery,
    ) -> Result<SessionHistoryPage, SessionError> {
        let gate = self.session_load_gate(session_id).await;
        let _guard = gate.lock().await;
        let cached_handle = self.inner.lock().await.sessions.get(&session_id).cloned();
        if let Some(handle) = cached_handle {
            return handle.try_history_page(query).await;
        }
        let Some(store) = &self.store else {
            return Err(SessionError::NotFound(session_id));
        };
        if !db::session_db_path(&store.root_path(), session_id).exists() {
            return Err(SessionError::NotFound(session_id));
        }
        db_connection::without_open_retries(async {
            let db =
                db::SessionDb::open_existing_turso_in_root(session_id, &store.root_path()).await?;
            Ok(db.history_page(query).await?)
        })
        .await
    }

    /// Return a bounded canonical history window around one event sequence.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] when the session does not exist, or an error if the
    /// requested window exceeds the normal-read bound.
    pub async fn session_history_around(
        &self,
        session_id: SessionId,
        query: SessionHistoryAroundQuery,
    ) -> Result<SessionHistoryWindow, SessionError> {
        let gate = self.session_load_gate(session_id).await;
        let _guard = gate.lock().await;
        let cached_handle = self.inner.lock().await.sessions.get(&session_id).cloned();
        if let Some(handle) = cached_handle {
            return handle.history_around(query).await;
        }
        let Some(store) = &self.store else {
            return Err(SessionError::NotFound(session_id));
        };
        if !db::session_db_path(&store.root_path(), session_id).exists() {
            return Err(SessionError::NotFound(session_id));
        }
        let db = db::SessionDb::open_existing_turso_in_root(session_id, &store.root_path()).await?;
        Ok(db.history_around(query).await?)
    }

    /// Read one bounded persisted accounting page through the session owner.
    ///
    /// This does not acquire runtime write ownership, replay events, or reprice requests.
    ///
    /// # Errors
    /// Returns an error for invalid queries, missing storage, stale accounting, or changed generations.
    pub async fn session_usage_page(
        &self,
        session_id: SessionId,
        query: bcode_session_models::SessionUsageQuery,
    ) -> Result<bcode_session_models::SessionUsagePage, SessionError> {
        query.validate().map_err(SessionError::EventSerialization)?;
        let gate = self.session_load_gate(session_id).await;
        let _guard = gate.lock().await;
        let cached_handle = self.inner.lock().await.sessions.get(&session_id).cloned();
        if let Some(handle) = cached_handle {
            return handle.usage_page(query).await;
        }
        let Some(store) = &self.store else {
            return Err(SessionError::NotFound(session_id));
        };
        if !db::session_db_path(&store.root_path(), session_id).exists() {
            return Err(SessionError::NotFound(session_id));
        }
        let db = db::SessionDb::open_existing_turso_in_root(session_id, &store.root_path()).await?;
        Ok(db.usage_page(&query).await?)
    }

    /// Inspect secret-safe compaction evidence through a bounded non-mutating query.
    ///
    /// # Errors
    /// Returns an error for missing or unavailable storage, invalid bounds or database failure.
    /// Unknown canonical evidence is surfaced as a degraded page without raw decoder detail.
    pub async fn session_compaction_inspection_page(
        &self,
        session_id: SessionId,
        query: bcode_session_models::SessionCompactionInspectionQuery,
    ) -> Result<bcode_session_models::SessionCompactionInspectionPage, SessionError> {
        let gate = self.session_load_gate(session_id).await;
        let _guard = gate.lock().await;
        let cached_handle = self.inner.lock().await.sessions.get(&session_id).cloned();
        if let Some(handle) = cached_handle {
            return handle.compaction_inspection_page(query).await;
        }
        let Some(store) = &self.store else {
            return Err(SessionError::NotFound(session_id));
        };
        if !db::session_db_path(&store.root_path(), session_id).exists() {
            return Err(SessionError::NotFound(session_id));
        }
        let db = db::SessionDb::open_existing_turso_in_root(session_id, &store.root_path()).await?;
        Ok(db.compaction_inspection_page(query).await?)
    }

    /// Return one bounded structured session investigation page.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] when the session does not exist, or an error if the
    /// request exceeds normal-read bounds or canonical candidate events cannot be decoded.
    /// Sessions without persistent storage return [`SessionError::DbUnavailable`].
    pub async fn session_inspection_page(
        &self,
        session_id: SessionId,
        query: SessionInspectionQuery,
    ) -> Result<SessionInspectionPage, SessionError> {
        let gate = self.session_load_gate(session_id).await;
        let _guard = gate.lock().await;
        let cached_handle = self.inner.lock().await.sessions.get(&session_id).cloned();
        if let Some(handle) = cached_handle {
            return handle.inspection_page(query).await;
        }
        let Some(store) = &self.store else {
            return Err(SessionError::NotFound(session_id));
        };
        if !db::session_db_path(&store.root_path(), session_id).exists() {
            return Err(SessionError::NotFound(session_id));
        }
        let db = db::SessionDb::open_existing_turso_in_root(session_id, &store.root_path()).await?;
        Ok(db.inspection_page(query).await?)
    }

    /// Validate frozen source and atomically publish a final marker plus retirement.
    ///
    /// # Errors
    /// Returns an error for stale identities, excessive source bounds, missing checkpoints,
    /// or unavailable canonical storage. Ephemeral sessions publish the pair atomically
    /// through the serialized actor without creating persistent storage.
    pub async fn commit_compaction_checkpoint(
        &self,
        session_id: SessionId,
        request: CompactionCheckpointCommit,
    ) -> Result<SessionEvent, SessionError> {
        self.session_handle(session_id)
            .await?
            .commit_compaction_checkpoint(request, self.next_activity_timestamp_ms())
            .await
    }

    /// Atomically supersede an unpublished current-format checkpoint without erasing evidence.
    ///
    /// Exact retries return the original replacement event. A conflicting retry, changed
    /// source/marker/checkpoint/rejection generation, or unsupported evidence fails closed.
    /// The host must validate opaque payloads and complete-rejection semantics beforehand.
    ///
    /// # Errors
    /// Returns an error for invalid or stale fences, incompatible storage, lost ownership,
    /// unavailable storage, or transaction failure. No partial retirement is published.
    pub async fn restart_compaction_checkpoint(
        &self,
        session_id: SessionId,
        request: CompactionCheckpointRestart,
    ) -> Result<SessionEvent, SessionError> {
        self.session_handle(session_id)
            .await?
            .restart_compaction_checkpoint(request, self.next_activity_timestamp_ms())
            .await
    }

    /// Append bounded operational compaction evidence through the serialized session writer.
    /// `None` retires a key without erasing its canonical evidence. No model context changes.
    ///
    /// # Errors
    /// Returns an error for invalid bounds, missing sessions or unavailable writable storage.
    pub async fn append_compaction_checkpoint(
        &self,
        session_id: SessionId,
        key: &str,
        payload: Option<String>,
    ) -> Result<SessionEvent, SessionError> {
        let timestamp_ms = self.next_activity_timestamp_ms();
        let kind = bcode_session_models::CompactionSynthesisCheckpoint {
            version: 1,
            operation_key: key.to_owned(),
            host_payload: payload,
        }
        .into_event_kind(timestamp_ms)
        .map_err(SessionError::EventSerialization)?;
        self.session_handle(session_id)
            .await?
            .append_event(kind, timestamp_ms)
            .await
    }

    /// Read the latest exact-key canonical compaction evidence, including retirement.
    /// Turn cancellation and unrelated history do not hide a checkpoint.
    ///
    /// # Errors
    /// Returns an error for invalid keys, incompatible evidence, or damaged/missing storage.
    pub async fn session_compaction_checkpoint(
        &self,
        session_id: SessionId,
        key: &str,
    ) -> Result<Option<SessionEvent>, SessionError> {
        bcode_session_models::CompactionSynthesisCheckpoint::validate_key(key)
            .map_err(SessionError::EventSerialization)?;
        let gate = self.session_load_gate(session_id).await;
        let _guard = gate.lock().await;
        let cached = self.inner.lock().await.sessions.get(&session_id).cloned();
        if let Some(handle) = cached {
            return handle.compaction_checkpoint(key.to_owned()).await;
        }
        let Some(store) = &self.store else {
            return Err(SessionError::NotFound(session_id));
        };
        if !db::session_db_path(&store.root_path(), session_id).exists() {
            return Err(SessionError::NotFound(session_id));
        }
        let db = db::SessionDb::open_existing_turso_in_root(session_id, &store.root_path()).await?;
        Ok(db.compaction_checkpoint(key).await?)
    }

    /// Read exact canonical outcome and correlated output evidence for one turn.
    ///
    /// # Errors
    /// Returns an error when session storage or its current evidence projection is unavailable.
    pub async fn session_turn_evidence(
        &self,
        session_id: SessionId,
        turn_id: &str,
    ) -> Result<Vec<SessionEvent>, SessionError> {
        let gate = self.session_load_gate(session_id).await;
        let _guard = gate.lock().await;
        let cached = self.inner.lock().await.sessions.get(&session_id).cloned();
        if let Some(handle) = cached {
            return handle.turn_evidence(turn_id.to_owned()).await;
        }
        let store = self
            .store
            .as_ref()
            .ok_or(SessionError::NotFound(session_id))?;
        if !db::session_db_path(&store.root_path(), session_id).exists() {
            return Err(SessionError::NotFound(session_id));
        }
        let db = db::SessionDb::open_existing_turso_in_root(session_id, &store.root_path()).await?;
        Ok(db.turn_evidence(turn_id).await?)
    }

    /// Return canonical plugin status-note events for one stable note identity.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] when the session does not exist.
    pub async fn plugin_status_note_events(
        &self,
        session_id: SessionId,
        plugin_id: &str,
        note_id: &str,
    ) -> Result<Vec<SessionEvent>, SessionError> {
        let gate = self.session_load_gate(session_id).await;
        let _guard = gate.lock().await;
        let cached = self.inner.lock().await.sessions.get(&session_id).cloned();
        if let Some(handle) = cached {
            return handle
                .plugin_status_note_events(plugin_id.to_owned(), note_id.to_owned())
                .await;
        }
        let Some(store) = &self.store else {
            return Err(SessionError::NotFound(session_id));
        };
        let db_path = db::session_db_path(&store.root_path(), session_id);
        if !db_path.exists() {
            return Err(SessionError::NotFound(session_id));
        }
        let db = db::SessionDb::open_existing_turso_in_root(session_id, &store.root_path()).await?;
        Ok(db.plugin_status_note_events(plugin_id, note_id).await?)
    }

    /// Return a semantic projection window for a session.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] when the session does not exist.
    /// Returns [`SessionError::UnsupportedProjectionWindow`] when the request shape is not supported
    /// by the first-pass projection implementation.
    pub async fn session_projection_window(
        &self,
        session_id: SessionId,
        request: ProjectionWindowRequest,
    ) -> Result<ProjectionWindow, SessionError> {
        let handle = self.session_handle(session_id).await?;
        let projection_window = match handle.projection_window(request.clone()).await {
            Ok(window) => {
                self.metrics
                    .increment_counter("session.manager.projection_window.fast_path_total");
                Ok(window)
            }
            Err(SessionError::UnsupportedProjectionWindow) => {
                self.metrics
                    .increment_counter("session.manager.projection_window.fallback_total");
                self.projection_window_from_recent_history(session_id, request)
                    .await
            }
            Err(error) => Err(error),
        }?;
        Ok(projection_window)
    }

    async fn projection_window_from_recent_history(
        &self,
        session_id: SessionId,
        request: ProjectionWindowRequest,
    ) -> Result<ProjectionWindow, SessionError> {
        let limit = request
            .limits
            .max_events_scanned
            .clamp(1, bcode_session_models::MAX_SESSION_HISTORY_READ_EVENTS);
        if !matches!(
            request.anchor,
            bcode_session_models::ProjectionWindowAnchor::Latest
        ) {
            return Err(SessionError::UnsupportedProjectionWindow);
        }
        let page = self
            .session_history_page(
                session_id,
                SessionHistoryQuery {
                    cursor: None,
                    limit,
                    direction: SessionHistoryDirection::Backward,
                },
            )
            .await?;
        let mut window = crate::projection::projection_window_from_events(&page.events, &request)
            .ok_or(SessionError::UnsupportedProjectionWindow)?;
        window.has_older = window.has_older || page.has_more;
        window.has_newer = false;
        Ok(window)
    }

    /// Load initial observation events with a shared decode budget; ordinary history is unchanged.
    /// # Errors
    /// Separates resource policy exhaustion from existing canonical read failures.
    pub async fn session_history_page_with_decode_budget(
        &self,
        session_id: SessionId,
        query: SessionHistoryQuery,
        budget: crate::persisted::EventDecodeBudget,
    ) -> Result<
        (SessionHistoryPage, crate::persisted::EventDecodeBudget),
        InitialObservationPageError,
    > {
        let gate = self.session_load_gate(session_id).await;
        let _guard = gate.lock().await;
        let cached = self.inner.lock().await.sessions.get(&session_id).cloned();
        if let Some(handle) = cached {
            return handle.history_page_with_decode_budget(query, budget).await;
        }
        let store = self
            .store
            .as_ref()
            .ok_or(SessionError::NotFound(session_id))?;
        if !db::session_db_path(&store.root_path(), session_id).exists() {
            return Err(SessionError::NotFound(session_id).into());
        }
        let db = db::SessionDb::open_existing_turso_in_root(session_id, &store.root_path())
            .await
            .map_err(SessionError::from)?;
        let mut budget = budget;
        let page = db
            .history_page_with_decode_budget(query, &mut budget)
            .await?;
        Ok((page, budget))
    }

    /// Load a projection initial page after budget admission of source events.
    /// The second history read shares the aggregate budget with the first scan.
    /// # Errors
    /// Separates resource exhaustion from canonical/session damage; never repairs state.
    pub async fn session_projection_history_page_with_decode_budget(
        &self,
        session_id: SessionId,
        request: ProjectionWindowRequest,
        budget: crate::persisted::EventDecodeBudget,
    ) -> Result<ProjectionHistoryPage, InitialObservationPageError> {
        let handle = self.session_handle(session_id).await?;
        handle
            .projection_history_page_with_decode_budget(request, budget)
            .await
    }

    /// Return one read-only bounded projection page with its canonical source events.
    ///
    /// # Errors
    /// Returns an error for missing or incompatible storage, unsupported projection requests,
    /// or a canonical read that cannot be verified against the selected source range.
    pub async fn session_projection_history_page(
        &self,
        session_id: SessionId,
        request: ProjectionWindowRequest,
    ) -> Result<ProjectionHistoryPage, SessionError> {
        let window = self.session_projection_window(session_id, request).await?;
        let Some(range) = window.source_range else {
            return Ok(ProjectionHistoryPage {
                session_id,
                window,
                events: Vec::new(),
            });
        };
        let page = self
            .session_history_page(
                session_id,
                SessionHistoryQuery {
                    cursor: Some(bcode_session_models::SessionHistoryCursor {
                        sequence: range.start_sequence,
                    }),
                    limit: window.scanned_events.max(1),
                    direction: SessionHistoryDirection::Forward,
                },
            )
            .await?;
        let events = page
            .events
            .into_iter()
            .take_while(|event| event.sequence <= range.end_sequence)
            .collect::<Vec<_>>();
        if !page.compatibility_issues.is_empty()
            || events.first().map(|event| event.sequence) != Some(range.start_sequence)
            || events.last().map(|event| event.sequence) != Some(range.end_sequence)
        {
            return Err(SessionError::UnsupportedProjectionWindow);
        }
        Ok(ProjectionHistoryPage {
            session_id,
            window,
            events,
        })
    }

    /// Return the latest canonical event of `event_type` (a persisted event kind name), found
    /// through the event-type index without replaying history.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] when the session does not exist, or read and strict
    /// decoding errors.
    pub async fn latest_event_of_type(
        &self,
        session_id: SessionId,
        event_type: &'static str,
    ) -> Result<Option<SessionEvent>, SessionError> {
        self.session_handle(session_id)
            .await?
            .latest_event_of_type(event_type)
            .await
    }

    /// Return source events in an inclusive sequence range, at most `max_events` of them from
    /// the start of the range.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] when the session does not exist.
    pub async fn session_events_range(
        &self,
        session_id: SessionId,
        start_sequence: u64,
        end_sequence: u64,
        max_events: usize,
    ) -> Result<Vec<SessionEvent>, SessionError> {
        let handle = self.session_handle(session_id).await?;
        handle
            .events_range(start_sequence, end_sequence, max_events)
            .await
    }

    /// Capture a bounded stable snapshot of one current source session.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] when the session does not exist or a bounded tail read
    /// fails.
    pub async fn session_derivation_snapshot(
        &self,
        session_id: SessionId,
    ) -> Result<SessionDerivationSourceSnapshot, SessionError> {
        let summary = self.session_summary(session_id).await?;
        let generation = self.current_session_generation(session_id).await?;
        Ok(SessionDerivationSourceSnapshot {
            version: SESSION_DERIVATION_CONTRACT_VERSION,
            session_id,
            generation,
            latest_sequence: generation,
            title: Some(summary.display_title().to_owned()),
            working_directory: summary.working_directory,
        })
    }

    /// Return a bounded newest-first page of prompt candidates pinned to one source generation.
    ///
    /// Candidate previews are UTF-8 safe and bounded. The generation is checked before and after
    /// the bounded projection read so concurrent source mutation fails closed.
    ///
    /// # Errors
    ///
    /// Returns an error when the source does not exist, the requested limit exceeds the portable
    /// bound, or the source generation differs from the requested generation.
    pub async fn session_derivation_prompt_candidates(
        &self,
        session_id: SessionId,
        query: SessionDerivationPromptQuery,
    ) -> Result<SessionDerivationPromptPage, SessionError> {
        if query.limit > MAX_SESSION_DERIVATION_PROMPT_CANDIDATES {
            return Err(SessionError::DerivationPromptLimit {
                actual: query.limit,
                maximum: MAX_SESSION_DERIVATION_PROMPT_CANDIDATES,
            });
        }
        let before = self.current_session_generation(session_id).await?;
        if before != query.generation {
            return Err(SessionError::DerivationGenerationChanged {
                session_id,
                expected: query.generation,
                current: before,
            });
        }
        let fetch_limit = query.limit.saturating_add(1);
        let history = self
            .session_handle(session_id)
            .await?
            .input_history_page(query.before_sequence, fetch_limit)
            .await?;
        let has_more = history.len() > query.limit;
        let candidates = history
            .into_iter()
            .take(query.limit)
            .map(|entry| session_derivation_prompt_candidate(&entry))
            .collect::<Vec<_>>();
        let after = self.current_session_generation(session_id).await?;
        if after != query.generation {
            return Err(SessionError::DerivationGenerationChanged {
                session_id,
                expected: query.generation,
                current: after,
            });
        }
        Ok(SessionDerivationPromptPage {
            session_id,
            generation: query.generation,
            next_before_sequence: has_more
                .then(|| candidates.last().map(|candidate| candidate.sequence))
                .flatten(),
            candidates,
            has_more,
        })
    }

    /// Return the complete selected user prompt pinned to one source generation.
    ///
    /// This is a bounded one-event canonical read. It is separate from preview paging so a
    /// renderer never turns truncated presentation text into authoritative draft state.
    ///
    /// # Errors
    ///
    /// Returns an error when the generation changed or the selected sequence is not a prompt.
    pub async fn session_derivation_prompt(
        &self,
        session_id: SessionId,
        generation: u64,
        sequence: u64,
    ) -> Result<String, SessionError> {
        self.session_derivation_prompt_position(session_id, generation, sequence)
            .await
            .map(|position| position.text)
    }

    /// Return user-submitted prompts for input-history navigation.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] when the session does not exist.
    pub async fn session_input_history(
        &self,
        session_id: SessionId,
    ) -> Result<Vec<SessionInputHistoryEntry>, SessionError> {
        let handle = self.session_handle(session_id).await?;
        handle.input_history().await
    }

    /// Return the page of prompts before `before` that an attachment left out, given by
    /// [`SessionAttachment::input_history_older_before`] or the previous page.
    ///
    /// # Errors
    ///
    /// Returns an error when the session does not exist or its input history is stale.
    pub async fn session_input_history_before(
        &self,
        session_id: SessionId,
        before: u64,
    ) -> Result<SessionInputHistoryPage, SessionError> {
        let handle = self.session_handle(session_id).await?;
        handle.input_history_before(before).await
    }

    /// Return the latest session-specific runtime selection state.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] when the session does not exist.
    pub async fn current_runtime_selection(
        &self,
        session_id: SessionId,
    ) -> Result<SessionRuntimeSelection, SessionError> {
        self.ensure_session_loaded(session_id).await?;
        let result = async {
            self.session_handle(session_id)
                .await?
                .current_runtime_selection()
                .await
        }
        .await;
        self.release_persistent_idle_session_resources(session_id)
            .await;
        result
    }

    /// Return the latest session-specific model selection, as `(provider plugin id, model id)`.
    ///
    /// This does not load the session: a persistent one reports no selection until
    /// [`Self::load_current_session`] or another operation has loaded it.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] when the session does not exist.
    pub async fn current_model_selection(
        &self,
        session_id: SessionId,
    ) -> Result<(Option<String>, Option<String>), SessionError> {
        let handle = self.session_handle(session_id).await?;
        handle.current_model_selection().await
    }

    /// Return the latest session-specific reasoning selection, as `(effort, summary)`.
    ///
    /// Like [`Self::current_model_selection`], this does not load the session.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] when the session does not exist.
    pub async fn current_reasoning_selection(
        &self,
        session_id: SessionId,
    ) -> Result<(Option<String>, Option<String>), SessionError> {
        let handle = self.session_handle(session_id).await?;
        handle.current_reasoning_selection().await
    }

    /// Return the reasoning selection remembered for one provider/model pair, when present.
    ///
    /// Like [`Self::current_model_selection`], this does not load the session.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] when the session does not exist.
    pub async fn remembered_reasoning_for_model(
        &self,
        session_id: SessionId,
        scope: bcode_session_models::ModelScopeKey,
    ) -> Result<Option<RememberedReasoning>, SessionError> {
        let handle = self.session_handle(session_id).await?;
        handle.remembered_reasoning_for_model(scope).await
    }

    /// Return the latest session-specific agent selection if one has been set.
    ///
    /// Like [`Self::current_model_selection`], this does not load the session.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] when the session does not exist.
    pub async fn current_agent_selection(
        &self,
        session_id: SessionId,
    ) -> Result<Option<String>, SessionError> {
        let handle = self.session_handle(session_id).await?;
        handle.current_agent_selection().await
    }

    /// Return the skills active in the session: activated, and not deactivated since.
    ///
    /// The set loads when the session opens and follows its canonical events, whichever daemon
    /// appended them. Attaching, detaching and releasing the session do not change it.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] when the session does not exist, or a storage error when
    /// the set cannot be read, which leaves the rest of the session usable. An error never means
    /// that no skill is active.
    pub async fn active_skills(
        &self,
        session_id: SessionId,
    ) -> Result<BTreeSet<bcode_skill_models::SkillId>, SessionError> {
        Ok(self
            .active_skill_activations(session_id)
            .await?
            .into_keys()
            .collect())
    }

    /// Return the skills active in the session, each with the sequence of the event that
    /// activated it last.
    ///
    /// # Errors
    ///
    /// As [`Self::active_skills`].
    pub async fn active_skill_activations(
        &self,
        session_id: SessionId,
    ) -> Result<BTreeMap<bcode_skill_models::SkillId, u64>, SessionError> {
        self.session_handle(session_id)
            .await?
            .active_skill_activations()
            .await
    }

    /// Return the last model change that no skill made, or `None` when there is none.
    ///
    /// The read is bounded: a projection keeps the event's sequence. Where an older build appended
    /// after it, only the model changes since are looked at.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] when the session does not exist, or a storage error when
    /// the choice cannot be read, which never means that there is none.
    pub async fn last_model_choice(
        &self,
        session_id: SessionId,
    ) -> Result<Option<SessionEvent>, SessionError> {
        self.session_handle(session_id)
            .await?
            .last_model_choice()
            .await
    }

    /// Return whether the actor currently holds a runtime lease.
    pub async fn session_is_owned(&self, session_id: SessionId) -> bool {
        self.inner
            .lock()
            .await
            .sessions
            .get(&session_id)
            .is_some_and(|handle| handle.snapshot().owned)
    }

    /// Adopt a migration-held runtime lease into the session actor without an ownership gap.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] when the session actor cannot be loaded.
    pub async fn adopt_session_lease(
        &self,
        session_id: SessionId,
        lease: SessionLeaseGuard,
    ) -> Result<(), SessionError> {
        let took_over = lease.took_over();
        let adopted = match self.session_handle(session_id).await {
            Ok(handle) => handle.adopt_lease(lease).await,
            Err(error) => Err(error),
        };
        // Announced even if it was not adopted: the dead owner's record is gone.
        if took_over && let Some(store) = &self.store {
            store.announce_takeover(session_id);
        }
        adopted
    }

    /// Acquire a long-lived ownership guard for server work.
    ///
    /// # Errors
    ///
    /// Returns an error when the session cannot be loaded or leased.
    pub async fn acquire_session_ownership(
        &self,
        session_id: SessionId,
        kind: SessionOwnershipKind,
    ) -> Result<SessionOwnershipGuard, SessionError> {
        let handle = self.session_handle(session_id).await?;
        handle.acquire_ownership(kind).await
    }

    /// Return authoritative actor ownership blockers.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] when the session actor is unavailable.
    pub async fn session_ownership_snapshot(
        &self,
        session_id: SessionId,
    ) -> Result<SessionOwnershipSnapshot, SessionError> {
        let handle = self
            .inner
            .lock()
            .await
            .sessions
            .get(&session_id)
            .cloned()
            .ok_or(SessionError::NotFound(session_id))?;
        handle.ownership_snapshot().await
    }

    /// Atomically release persistent ownership if the actor is quiescent.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] when the session actor is unavailable.
    pub async fn release_session_ownership(
        &self,
        session_id: SessionId,
    ) -> Result<SessionOwnershipRelease, SessionError> {
        let handle = self
            .inner
            .lock()
            .await
            .sessions
            .get(&session_id)
            .cloned()
            .ok_or(SessionError::NotFound(session_id))?;
        handle.release_ownership_if_quiescent().await
    }

    /// Release cached per-session resources when no clients or ownership guards remain attached.
    ///
    /// The session stays visible through its lightweight summary. When no clients or long-lived
    /// ownership guards remain, the actor releases cached database/event state and its runtime
    /// compatibility lease. A later ownership-requiring command reacquires through the actor.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] when the session actor is unavailable.
    pub async fn release_idle_session_resources(
        &self,
        session_id: SessionId,
    ) -> Result<bool, SessionError> {
        let started_at = Instant::now();
        let handle = self
            .inner
            .lock()
            .await
            .sessions
            .get(&session_id)
            .cloned()
            .ok_or(SessionError::NotFound(session_id))?;
        let released = handle.release_idle_resources().await?;
        self.metrics.record_histogram(
            "session.manager.release_idle.duration_ms",
            elapsed_ms(started_at),
        );
        if released {
            self.metrics
                .increment_counter("session.manager.release_idle.released_total");
        }
        Ok(released)
    }

    /// Release the cached database handle without detaching clients.
    ///
    /// The actor remains attached and reopens the database lazily on its next durable operation.
    /// Callers must ensure no model turn, runtime work, migration, or queued write is active.
    /// Returns whether a cached handle was closed.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] when the session actor is unavailable.
    pub async fn release_session_database_resources(
        &self,
        session_id: SessionId,
    ) -> Result<bool, SessionError> {
        let handle = self
            .inner
            .lock()
            .await
            .sessions
            .get(&session_id)
            .cloned()
            .ok_or(SessionError::NotFound(session_id))?;
        handle.release_database_resources().await
    }
}

fn sorted_session_summaries(
    handles: Vec<SessionHandle>,
    working_directory: &Path,
) -> Vec<SessionSummary> {
    let mut sessions = handles
        .into_iter()
        .map(|handle| handle.snapshot())
        .filter(|snapshot| {
            normalize_working_directory(&snapshot.working_directory) == working_directory
        })
        .map(|snapshot| snapshot.summary)
        .collect::<Vec<_>>();
    sessions.sort_by(|left, right| {
        right
            .updated_at_ms
            .cmp(&left.updated_at_ms)
            .then_with(|| right.created_at_ms.cmp(&left.created_at_ms))
            .then_with(|| left.id.cmp(&right.id))
    });
    sessions
}

fn input_history_from_events(history: &[SessionEvent]) -> Vec<SessionInputHistoryEntry> {
    history
        .iter()
        .filter_map(|event| {
            let text = match &event.kind {
                // Managed deliveries join only the durable history, not this storage-free view.
                SessionEventKind::ExternalHarnessOperation { .. } => None,
                kind => user_input_text(kind),
            }?;
            Some(SessionInputHistoryEntry {
                sequence: event.sequence,
                timestamp_ms: event.timestamp_ms,
                text: text.to_owned(),
            })
        })
        .collect()
}

fn model_context_events_from_history(history: &[SessionEvent]) -> Vec<SessionEvent> {
    crate::db_context::canonical_model_context_from_events(history.iter().cloned())
}

fn current_unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

fn canonical_session_id_from_dir(path: &Path) -> Option<SessionId> {
    path.is_dir()
        .then(|| path.file_name()?.to_str()?.parse::<SessionId>().ok())
        .flatten()
}

fn elapsed_ms(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn usize_to_u64(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

fn normalize_session_name(name: Option<String>) -> Option<String> {
    name.map(|value| squish_whitespace(&value))
        .filter(|value| !value.is_empty())
}

fn normalize_working_directory(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// Text the user sent to a managed native executor, recorded when its delivery is claimed.
///
/// Managed input never becomes a `UserMessage`, so titles and input history read it here.
fn managed_submission_text(kind: &SessionEventKind) -> Option<&str> {
    use bcode_session_models::external_harness::{
        ExternalHarnessOperationRecord, ExternalHarnessRequestKind,
    };
    let SessionEventKind::ExternalHarnessOperation { operation } = kind else {
        return None;
    };
    let ExternalHarnessOperationRecord::DeliveryClaimed { request } = &operation.record else {
        return None;
    };
    match &request.kind {
        ExternalHarnessRequestKind::Submit { submission, .. } => Some(&submission.text),
        _ => None,
    }
}

/// The text of an input the user wrote themselves, for input history and `has_user_message`.
///
/// A submission whose admission carries a turn origin was produced for the session (a host
/// notification, an observer follow-up, a workflow turn, a CLI producer) and is attributed to
/// that producer, as the shared session view's `attributed_producer` does; it is not the user's
/// input. Managed harness deliveries carry no origin and count as the user's input.
fn user_input_text(kind: &SessionEventKind) -> Option<&str> {
    match kind {
        SessionEventKind::UserMessage {
            text, admission, ..
        } => admission.origin.is_none().then_some(text.as_str()),
        SessionEventKind::SubmissionAccepted { submission } => submission
            .admission
            .origin
            .is_none()
            .then_some(submission.text.as_str()),
        kind => managed_submission_text(kind),
    }
}

fn title_from_first_prompt(prompt: &str) -> String {
    // The agent announcement Bcode adds for a native agent is not what the user wrote.
    let (_, prompt) = bcode_session_models::external_harness::split_agent_block(prompt);
    let first_content_line = prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("```") && !line.starts_with("---"))
        .unwrap_or(prompt);
    let cleaned = first_content_line
        .trim_start_matches(|character: char| {
            matches!(character, '#' | '-' | '*' | '>' | '`' | ':' | ';')
                || character.is_whitespace()
        })
        .trim();
    let squished = squish_whitespace(cleaned);
    if squished.is_empty() {
        return "New session".to_string();
    }
    truncate_title(&squished, 64)
}

fn squish_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_title(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars();
    let truncated = chars.by_ref().take(max_chars).collect::<String>();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

#[cfg(test)]
mod title_tests {
    #[test]
    fn a_title_comes_from_what_the_user_wrote_not_the_agent_announcement() {
        let prompt = "<bcode-agent name=\"build\">\nThe Bcode agent for this conversation is now build.\n</bcode-agent>\n\nFix the flaky test";
        assert_eq!(super::title_from_first_prompt(prompt), "Fix the flaky test");
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AppendToolCallRequestedInput, CURRENT_SESSION_FORMAT_EPOCH, SESSION_FORMAT_FAMILY,
        SESSION_MANIFEST_SCHEMA_VERSION, SessionCatalogLoadStatus, SessionError, SessionHealth,
        SessionLeaseOwnerContext, SessionLoadStatusKind, SessionManager, SessionMigrationStage,
        SessionOpenTerminalOutcome, SessionStore, db, lease, persisted, shared_execution_session,
    };
    use bcode_metrics::MetricsRegistry;
    use bcode_session_models::{
        ExecutionSessionContextMode, ExecutionSessionProvenance, SessionSummary,
        SessionTitleSource, SessionVisibility,
    };
    use std::collections::BTreeSet;
    use std::time::Duration;
    use switchy::database::query::FilterableQuery;

    #[tokio::test]
    async fn imported_compaction_uses_committed_prefix_not_checkpoint_ordinal() {
        let manager = SessionManager::default();
        let mut input = Vec::new();
        for text in ["first contract", "second contract"] {
            input.push((SessionEventKind::SystemMessage { text: text.into() }, None));
        }
        input.push((
            SessionEventKind::ContextCompacted {
                summary: "summary".into(),
                compacted_through_sequence: 1,
            },
            None,
        ));
        input.push((
            SessionEventKind::SystemMessage {
                text: "tail".into(),
            },
            None,
        ));
        let session = manager
            .import_session(
                Some("checkpoint import".into()),
                test_working_directory(),
                bcode_session_models::SessionImportSummary {
                    content_digest: None,
                    source_id: "test".into(),
                    source_display_name: "test".into(),
                    external_session_id: "checkpoint".into(),
                    imported_at_ms: 1,
                },
                input,
            )
            .await
            .expect("import");
        let page = manager
            .session_history_page(
                session.id,
                bcode_session_models::SessionHistoryQuery {
                    cursor: None,
                    limit: 20,
                    direction: bcode_session_models::SessionHistoryDirection::Forward,
                },
            )
            .await
            .expect("bounded canonical history");
        let index = page
            .events
            .iter()
            .position(|event| matches!(event.kind, SessionEventKind::ContextCompacted { .. }))
            .expect("checkpoint");
        assert!(matches!(&page.events[index].kind,
            SessionEventKind::ContextCompacted { compacted_through_sequence, .. }
            if *compacted_through_sequence == page.events[index - 1].sequence
                && *compacted_through_sequence > 1
                && *compacted_through_sequence < page.events[index].sequence));
        assert!(matches!(&page.events.last().expect("tail").kind,
            SessionEventKind::SystemMessage { text } if text == "tail"));
    }

    #[tokio::test]
    async fn a_large_import_is_stored_together_and_subscribers_follow_it() {
        const MESSAGES: u64 = 500;
        let root = tempfile::tempdir().unwrap();
        let manager = SessionManager::persistent(root.path()).unwrap();
        let mut mutations = manager.subscribe_mutations();
        let follower = tokio::spawn(async move {
            let mut sequences = Vec::new();
            while sequences.last() != Some(&(MESSAGES + 2)) {
                sequences.push(mutations.recv().await.expect("no lag").event.sequence);
            }
            sequences
        });
        let mut events = (0..MESSAGES)
            .map(|index| {
                (
                    SessionEventKind::AssistantMessage {
                        text: format!("answer {index}"),
                    },
                    Some(bcode_session_models::SessionEventProvenance {
                        source_event_id: Some(index.to_string()),
                        source_timestamp_ms: Some(1_000 + index),
                        source_locator: None,
                    }),
                )
            })
            .collect::<Vec<_>>();
        events.push((
            SessionEventKind::ContextCompacted {
                summary: "summary".into(),
                compacted_through_sequence: 1,
            },
            None,
        ));
        let session = manager
            .import_session(
                Some("large".into()),
                test_working_directory(),
                bcode_session_models::SessionImportSummary {
                    content_digest: None,
                    source_id: "test".into(),
                    source_display_name: "test".into(),
                    external_session_id: "large".into(),
                    imported_at_ms: 1,
                },
                events,
            )
            .await
            .unwrap();
        assert_eq!(
            follower.await.unwrap(),
            (0..=MESSAGES + 2).collect::<Vec<_>>()
        );
        manager.shutdown_catalog_updates().await;
        drop(manager);

        let manager = SessionManager::persistent(root.path()).unwrap();
        manager.wait_catalog_loaded().await.unwrap();
        let summary = manager.session_summary(session.id).await.unwrap();
        assert_eq!(summary.import.unwrap().external_session_id, "large");
        let history = manager.session_history(session.id).await.unwrap();
        assert_eq!(history.last().unwrap().sequence, MESSAGES + 2);
        let last = &history[history.len() - 2];
        assert_eq!(last.timestamp_ms, 1_000 + MESSAGES - 1);
        assert_eq!(
            last.provenance.as_ref().unwrap().source_event_id.as_deref(),
            Some("499")
        );
        assert!(matches!(
            history.last().unwrap().kind,
            SessionEventKind::ContextCompacted {
                compacted_through_sequence: 501,
                ..
            }
        ));
        manager.shutdown_catalog_updates().await;
    }

    #[tokio::test]
    async fn a_failed_import_leaves_no_session() {
        let root = tempfile::tempdir().unwrap();
        for manager in [
            SessionManager::default(),
            SessionManager::persistent(root.path()).unwrap(),
        ] {
            for _ in 0..2 {
                let result = manager
                    .import_session(
                        Some("broken".into()),
                        test_working_directory(),
                        bcode_session_models::SessionImportSummary {
                            content_digest: None,
                            source_id: "test".into(),
                            source_display_name: "test".into(),
                            external_session_id: "broken".into(),
                            imported_at_ms: 1,
                        },
                        vec![
                            (
                                SessionEventKind::AssistantMessage { text: "a".into() },
                                None,
                            ),
                            // Such an event is refused, and the whole import with it.
                            (
                                SessionEventKind::InertHistory {
                                    event_type: "old".into(),
                                    payload: serde_json::Value::Null,
                                },
                                None,
                            ),
                        ],
                    )
                    .await;
                assert!(result.is_err());
                assert_eq!(
                    manager.list_sessions(&test_working_directory()).await,
                    [] as [SessionSummary; 0]
                );
            }
            manager.shutdown_catalog_updates().await;
        }
        let restored = SessionManager::persistent(root.path()).unwrap();
        restored.wait_catalog_loaded().await.unwrap();
        assert_eq!(
            restored.list_sessions(&test_working_directory()).await,
            [] as [SessionSummary; 0]
        );
        restored.shutdown_catalog_updates().await;
    }

    #[test]
    fn observation_categories_do_not_expose_nested_payloads() {
        let errors = [
            (
                db::SessionDbError::InvalidData("secret/path".into()),
                "database_invalid_data",
            ),
            (
                db::SessionDbError::InvalidRow {
                    column: "secret/path".into(),
                },
                "database_invalid_row",
            ),
            (
                db::SessionDbError::InvalidCanonicalAppendSequence {
                    expected: 1,
                    actual: 2,
                },
                "canonical_append_sequence_invalid",
            ),
            (
                db::SessionDbError::InvalidCanonicalSequence {
                    expected: 1,
                    actual: 2,
                },
                "canonical_sequence_invalid",
            ),
            (
                db::SessionDbError::InvalidCompactionMarker {
                    sequence: 1,
                    message: "secret/path".into(),
                },
                "compaction_marker_invalid",
            ),
            (
                db::SessionDbError::ProjectionStale {
                    projection: "secret",
                    checkpoint: None,
                    expected: 7,
                },
                "database_projection_stale",
            ),
            (
                db::SessionDbError::WriterIncompatible {
                    actual: Some(999),
                    expected: 4,
                },
                "writer_incompatible",
            ),
            (
                db::SessionDbError::Io(std::io::Error::other("secret/path")),
                "database_io",
            ),
            (db::SessionDbError::LogNotEmptied, "database_log_not_empty"),
        ];
        for (error, expected) in errors {
            assert_eq!(SessionError::Db(error).observation_category(), expected);
        }
    }

    #[tokio::test]
    async fn concurrent_canonical_append_and_non_owning_child_observation() {
        let root = tempfile::tempdir().unwrap();
        let manager = SessionManager::persistent(root.path()).unwrap();
        let session = manager
            .create_session(None, root.path().to_path_buf())
            .await
            .unwrap();
        let writer = async {
            for _ in 0..16 {
                manager
                    .append_context_compacted(session.id, "context".into(), 0)
                    .await
                    .unwrap_or_else(|error| {
                        panic!("append category: {}", error.observation_category())
                    });
                tokio::task::yield_now().await;
            }
        };
        let reader = async {
            for _ in 0..16 {
                let page = manager
                    .query_child_sessions(bcode_session_models::SessionChildQuery {
                        parent_id: session.id,
                        after: None,
                        limit: 1,
                    })
                    .await
                    .unwrap_or_else(|error| {
                        panic!("observation category: {}", error.observation_category())
                    });
                assert!(page.complete);
                assert_eq!(
                    page.children,
                    [] as [bcode_session_models::SessionSummary; 0]
                );
                tokio::task::yield_now().await;
            }
        };
        tokio::join!(writer, reader);
    }

    #[tokio::test]
    async fn usage_catalog_identity_pages_are_exclusive_and_complete() {
        let manager = SessionManager::default();
        let mut expected = std::collections::BTreeSet::new();
        for _ in 0..130 {
            expected.insert(
                manager
                    .create_session(None, test_working_directory())
                    .await
                    .unwrap()
                    .id,
            );
        }
        let first = manager.usage_catalog_page(None).await.unwrap();
        assert_eq!(first.len(), 128);
        assert!(first.windows(2).all(|pair| pair[0] < pair[1]));
        let second = manager
            .usage_catalog_page(first.last().copied())
            .await
            .unwrap();
        assert_eq!(second.len(), 2);
        assert_eq!(
            manager
                .usage_catalog_page(second.last().copied())
                .await
                .unwrap(),
            [] as [bcode_session_models::SessionId; 0]
        );
        let actual: std::collections::BTreeSet<_> = first.into_iter().chain(second).collect();
        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn repricing_memory_session_changes_valuation_not_usage() {
        let manager = SessionManager::default();
        let session = manager
            .create_session(None, test_working_directory())
            .await
            .unwrap();
        let usage = bcode_session_models::SessionTokenUsage {
            request_id: Some("request".into()),
            observation_id: Some("request:final".into()),
            terminal: true,
            input_tokens: Some(10),
            output_tokens: Some(0),
            ..Default::default()
        };
        let estimate = |value| bcode_session_models::SessionCostEstimate::Estimated {
            currency: "USD".into(),
            total_micros: value,
            source: "fixture".into(),
            revision: None,
            components: vec![bcode_session_models::SessionCostComponent {
                bucket: "input".into(),
                modality: None,
                tokens: 10,
                price_micros: value * 100_000,
                cost_micros: value,
            }],
        };
        manager
            .append_priced_model_usage(session.id, "turn".into(), usage, estimate(10))
            .await
            .unwrap();
        let before = manager.session_history(session.id).await.unwrap();
        let range = bcode_session_models::SessionCostRange {
            from_timestamp_ms: 0,
            to_timestamp_ms: i64::MAX.cast_unsigned(),
        };
        let (count, summary) = manager
            .reprice_usage(
                session.id,
                range,
                std::sync::Arc::new(move |facts| {
                    assert!(facts.cost.is_none());
                    estimate(2)
                }),
            )
            .await
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(summary.totals_micros["USD"], 2);
        assert_eq!(summary.cost_revision, 1);
        assert_eq!(manager.session_history(session.id).await.unwrap(), before);
    }

    #[tokio::test]
    async fn usage_pending_and_final_commits_publish_checkpointed_totals() {
        let manager = SessionManager::default();
        let session = manager
            .create_session(None, test_working_directory())
            .await
            .unwrap();
        let mut subscription = manager.subscribe_session_events(session.id).await.unwrap();
        let mut usage = bcode_session_models::SessionTokenUsage {
            request_id: Some("attempt".into()),
            observation_id: Some("attempt:pending".into()),
            cost: Some(bcode_session_models::SessionCostEstimate::Unavailable {
                reason: bcode_session_models::SessionCostUnavailableReason::ProviderUsageIncomplete,
            }),
            ..Default::default()
        };
        let pending = manager
            .append_model_usage(session.id, "turn".into(), usage.clone())
            .await
            .unwrap();
        let bcode_session_models::SessionLiveEventKind::UsageSummaryChanged { summary } =
            subscription.live_events.recv().await.unwrap().kind
        else {
            panic!("accounting update")
        };
        assert_eq!(summary.through_sequence, Some(pending.sequence));
        assert_eq!(summary.unavailable_usage_count, 1);
        assert!(summary.totals_micros.is_empty());
        usage.observation_id = Some("attempt:usage".into());
        usage.observation_ordinal = 1;
        usage.terminal = true;
        usage.cost = Some(bcode_session_models::SessionCostEstimate::Estimated {
            currency: "USD".into(),
            total_micros: 10,
            source: "fixture".into(),
            revision: None,
            components: vec![bcode_session_models::SessionCostComponent {
                bucket: "input".into(),
                modality: None,
                tokens: 10,
                price_micros: 1_000_000,
                cost_micros: 10,
            }],
        });
        let final_event = manager
            .append_priced_model_usage(
                session.id,
                "turn".into(),
                usage.clone(),
                usage.cost.clone().unwrap(),
            )
            .await
            .unwrap();
        let bcode_session_models::SessionLiveEventKind::UsageSummaryChanged { summary } =
            subscription.live_events.recv().await.unwrap().kind
        else {
            panic!("accounting update")
        };
        assert_eq!(summary.through_sequence, Some(final_event.sequence));
        assert_eq!(summary.totals_micros["USD"], 10);
        assert_eq!(summary.unavailable_usage_count, 0);
        assert_eq!(summary.observed_usage_count, 1);
        usage.output_tokens = Some(1);
        assert!(
            manager
                .append_model_usage(session.id, "turn".into(), usage)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn model_usage_append_returns_the_same_event_stored_and_broadcast() {
        let manager = SessionManager::default();
        let session = manager
            .create_session(Some("usage".to_string()), test_working_directory())
            .await
            .expect("session");
        let mut subscription = manager
            .subscribe_session_events(session.id)
            .await
            .expect("subscription")
            .events;
        let usage = bcode_session_models::SessionTokenUsage {
            request_id: Some("request-1".to_string()),
            observation_id: Some("request-1:usage".to_string()),
            terminal: true,
            cost: Some(bcode_session_models::SessionCostEstimate::Unavailable {
                reason:
                    bcode_session_models::SessionCostUnavailableReason::RequestPricingUnavailable,
            }),
            ..bcode_session_models::SessionTokenUsage::default()
        };

        let appended = manager
            .append_model_usage(session.id, "turn-1".to_string(), usage)
            .await
            .expect("usage append");
        let broadcast = subscription.recv().await.expect("broadcast event");
        let history = manager.session_history(session.id).await.expect("history");

        assert_eq!(broadcast, appended);
        assert_eq!(history.last(), Some(&appended));
    }

    #[tokio::test]
    async fn catalog_shutdown_failure_is_bounded_and_repeated_shutdown_is_safe() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("persistent manager");
        let session = manager
            .create_session(Some("shutdown".into()), test_working_directory())
            .await
            .expect("create");
        manager.flush_catalog_updates().await;
        manager.fail_next_catalog_flush_before_commit();
        manager
            .append_event(
                session.id,
                SessionEventKind::SystemMessage {
                    text: "canonical event survives derived failure".into(),
                },
            )
            .await
            .expect("canonical append");
        tokio::time::timeout(Duration::from_secs(3), manager.shutdown_catalog_updates())
            .await
            .expect("failed derived flush must not hang shutdown");
        tokio::time::timeout(Duration::from_secs(1), manager.shutdown_catalog_updates())
            .await
            .expect("repeat shutdown");
        tokio::time::timeout(Duration::from_secs(1), manager.flush_catalog_updates())
            .await
            .expect("flush after stop");
        assert!(manager.session_history(session.id).await.expect("history").iter().any(|event| {
            matches!(&event.kind, SessionEventKind::SystemMessage { text } if text == "canonical event survives derived failure")
        }));
    }

    #[tokio::test]
    async fn catalog_draft_listing_and_timestamp_conflicts_preserve_newer_state() {
        let root = unique_temp_dir();
        let catalog = db::GlobalSessionDb::initialize_turso_in_root(&root)
            .await
            .expect("catalog initializes");
        let working_directory = test_working_directory();
        catalog
            .set_draft_session_composer_draft(&working_directory, "newer", 20)
            .await
            .expect("newer draft writes");
        catalog
            .set_draft_session_composer_draft(&working_directory, "older", 10)
            .await
            .expect("older draft is skipped");
        let drafts = catalog
            .list_draft_session_composer_drafts()
            .await
            .expect("drafts list");
        assert_eq!(drafts.len(), 1);
        assert_eq!(drafts[0].text, "newer");
        assert_eq!(drafts[0].updated_at_ms, 20);
        catalog.close().await.expect("catalog closes");
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn model_selection_source_persists_across_manager_restart() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(Some("provenance".to_owned()), test_working_directory())
            .await
            .expect("session should be created");
        manager
            .append_model_changed(
                session.id,
                "provider-a".to_owned(),
                "model-a".to_owned(),
                bcode_session_models::ModelSelectionSource::UserExplicit,
            )
            .await
            .expect("explicit selection appends");
        manager.shutdown_catalog_updates().await;
        drop(manager);

        let restored = SessionManager::persistent(&root).expect("manager restores");
        let selection = restored
            .current_runtime_selection(session.id)
            .await
            .expect("runtime selection reads");
        assert_eq!(
            selection.model_selection_source,
            bcode_session_models::ModelSelectionSource::UserExplicit
        );
        assert!(selection.model_selection_source.is_sticky());
        restored.shutdown_catalog_updates().await;
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn external_connection_selection_persists_and_clears_across_manager_restart() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(Some("connection".to_owned()), test_working_directory())
            .await
            .expect("session should be created");
        let binding = "ab".repeat(32);
        manager
            .append_model_changed_with_connection(
                session.id,
                "provider-a".to_owned(),
                "model-a".to_owned(),
                bcode_session_models::ModelSelectionSource::UserExplicit,
                Some(binding.clone()),
            )
            .await
            .expect("connection selection appends");
        manager.shutdown_catalog_updates().await;
        drop(manager);

        let restored = SessionManager::persistent(&root).expect("manager restores");
        let selection = restored
            .current_runtime_selection(session.id)
            .await
            .expect("runtime selection reads");
        assert_eq!(selection.external_auth_binding, Some(binding));
        assert_eq!(selection.model_id.as_deref(), Some("model-a"));
        // A later model change without a connection clears it.
        restored
            .append_model_changed(
                session.id,
                "provider-a".to_owned(),
                "model-b".to_owned(),
                bcode_session_models::ModelSelectionSource::UserExplicit,
            )
            .await
            .expect("plain selection appends");
        restored.shutdown_catalog_updates().await;
        drop(restored);

        let restored = SessionManager::persistent(&root).expect("manager restores again");
        let selection = restored
            .current_runtime_selection(session.id)
            .await
            .expect("runtime selection reads");
        assert_eq!(selection.external_auth_binding, None);
        restored.shutdown_catalog_updates().await;
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn model_revision_tracks_unchecked_changes_but_not_other_events() {
        let manager = SessionManager::default();
        let id = manager
            .create_session(None, test_working_directory())
            .await
            .expect("session")
            .id;
        let first = manager
            .set_model_checked(id, "p".into(), "m".into(), None, Some("one".into()), 0)
            .await
            .expect("account");
        manager
            .append_assistant_message(id, "unrelated".into())
            .await
            .expect("message");
        assert_eq!(
            manager.session_model_revision(id).await.expect("revision"),
            first
        );
        let second = manager
            .set_model_checked(id, "p".into(), "m".into(), None, Some("two".into()), first)
            .await
            .expect("account only");
        assert!(second > first);
        let binding = manager
            .append_model_changed_with_connection(
                id,
                "p".into(),
                "m".into(),
                bcode_session_models::ModelSelectionSource::UserExplicit,
                Some("ab".repeat(32)),
            )
            .await
            .expect("binding");
        assert_eq!(
            manager.session_model_revision(id).await.expect("revision"),
            binding.sequence
        );
        assert!(
            matches!(manager.set_model_checked(id, "p".into(), "other".into(), None, None, second).await, Err(SessionError::ModelRevisionConflict { expected, current, .. }) if expected == second && current == binding.sequence)
        );
    }

    #[tokio::test]
    async fn concurrent_model_cas_has_one_winner_and_survives_reopen() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager");
        let id = manager
            .create_session(None, test_working_directory())
            .await
            .expect("session")
            .id;
        manager.shutdown_catalog_updates().await;
        drop(manager);
        let store = SessionStore::new(&root);
        let initial = store.session_model_revision(id).await.expect("initial");
        assert_eq!(initial, 0);
        let other = store.clone();
        let (left, right) = tokio::join!(
            store.set_model_checked(
                id,
                "p".into(),
                "m".into(),
                None,
                Some("one".into()),
                initial
            ),
            other.set_model_checked(
                id,
                "p".into(),
                "m".into(),
                None,
                Some("two".into()),
                initial
            ),
        );
        let (revision, loser, account) = match (left, right) {
            (Ok(revision), Err(error)) => (revision, error, "one"),
            (Err(error), Ok(revision)) => (revision, error, "two"),
            results => panic!("expected one committed selection: {results:?}"),
        };
        assert!(revision > initial);
        assert!(
            matches!(loser, SessionError::ModelRevisionConflict {session_id, expected, current} if session_id == id && expected == initial && current == revision)
        );
        drop(other);
        drop(store);
        let reopened = SessionManager::persistent(&root).expect("reopen");
        assert_eq!(
            reopened.session_model_revision(id).await.expect("revision"),
            revision
        );
        assert_eq!(
            reopened
                .current_runtime_selection(id)
                .await
                .expect("selection")
                .account_reference
                .as_deref(),
            Some(account)
        );
        let next = reopened
            .set_model_checked(
                id,
                "p".into(),
                "m".into(),
                Some("ab".repeat(32)),
                None,
                revision,
            )
            .await
            .expect("binding");
        assert!(next > revision);
        reopened.shutdown_catalog_updates().await;
        drop(reopened);
        let store = SessionStore::new(&root);
        assert_eq!(
            store
                .session_model_revision(id)
                .await
                .expect("binding revision"),
            next
        );
        assert!(
            matches!(store.set_model_checked(id, "p".into(), "m".into(), None, None, revision).await, Err(SessionError::ModelRevisionConflict { current, .. }) if current == next)
        );
        drop(store);
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn account_selection_resumes_from_projection_and_other_selections_clear_it() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager");
        let session = manager
            .create_session(None, test_working_directory())
            .await
            .expect("session");
        manager
            .append_event(
                session.id,
                SessionEventKind::ModelChanged {
                    provider: "bcode.openai-compatible".into(),
                    model: "account-model".into(),
                    selection_source: bcode_session_models::ModelSelectionSource::UserExplicit,
                    external_auth_binding: None,
                    account_reference: Some("go-account".into()),
                    execution_fingerprint: None,
                },
            )
            .await
            .expect("account selection");
        manager.shutdown_catalog_updates().await;
        drop(manager);
        let manager = SessionManager::persistent(&root).expect("restore");
        let selected = manager
            .current_runtime_selection(session.id)
            .await
            .expect("bounded projection");
        assert_eq!(selected.account_reference.as_deref(), Some("go-account"));
        assert_eq!(selected.model_id.as_deref(), Some("account-model"));
        assert!(selected.external_auth_binding.is_none());
        manager
            .append_model_changed_with_connection(
                session.id,
                "bcode.openai-compatible".into(),
                "external-model".into(),
                bcode_session_models::ModelSelectionSource::UserExplicit,
                Some("ab".repeat(32)),
            )
            .await
            .expect("external selection");
        let selected = manager
            .current_runtime_selection(session.id)
            .await
            .expect("projection");
        assert!(selected.account_reference.is_none());
        assert!(selected.external_auth_binding.is_some());
        manager
            .append_event(
                session.id,
                SessionEventKind::ModelChanged {
                    provider: "bcode.openai-compatible".into(),
                    model: "account-model".into(),
                    selection_source: bcode_session_models::ModelSelectionSource::UserExplicit,
                    external_auth_binding: None,
                    account_reference: Some("go-account".into()),
                    execution_fingerprint: None,
                },
            )
            .await
            .expect("account selection again");
        manager
            .append_model_changed(
                session.id,
                "<auto>".into(),
                "<auto>".into(),
                bcode_session_models::ModelSelectionSource::UserExplicit,
            )
            .await
            .expect("default selection");
        manager.shutdown_catalog_updates().await;
        drop(manager);
        let manager = SessionManager::persistent(&root).expect("restore default");
        let selected = manager
            .current_runtime_selection(session.id)
            .await
            .expect("projection");
        assert!(selected.account_reference.is_none());
        assert!(selected.external_auth_binding.is_none());
        manager.shutdown_catalog_updates().await;
        drop(manager);
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn config_default_model_selection_is_not_sticky() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(Some("default".to_owned()), test_working_directory())
            .await
            .expect("session should be created");
        manager
            .append_model_changed(
                session.id,
                "provider-a".to_owned(),
                "model-a".to_owned(),
                bcode_session_models::ModelSelectionSource::ConfigDefault,
            )
            .await
            .expect("default selection appends");
        let selection = manager
            .current_runtime_selection(session.id)
            .await
            .expect("runtime selection reads");
        assert!(!selection.model_selection_source.is_sticky());
        manager.shutdown_catalog_updates().await;
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn reasoning_effort_is_remembered_per_model_and_restored_on_return() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(Some("reasoning".to_owned()), test_working_directory())
            .await
            .expect("session should be created");
        let scope_a = bcode_session_models::ModelScopeKey::new("provider-a", "model-a");
        let scope_b = bcode_session_models::ModelScopeKey::new("provider-b", "model-b");

        manager
            .append_model_changed(
                session.id,
                scope_a.provider.clone(),
                scope_a.model.clone(),
                bcode_session_models::ModelSelectionSource::UserExplicit,
            )
            .await
            .expect("select model a");
        manager
            .append_reasoning_changed(
                session.id,
                Some("high".to_owned()),
                None,
                Some(scope_a.clone()),
            )
            .await
            .expect("set effort for model a");

        // Switching to a model with no remembered effort must not inherit the previous effort.
        manager
            .append_model_changed(
                session.id,
                scope_b.provider.clone(),
                scope_b.model.clone(),
                bcode_session_models::ModelSelectionSource::UserExplicit,
            )
            .await
            .expect("select model b");
        assert_eq!(
            manager
                .current_reasoning_selection(session.id)
                .await
                .expect("reasoning reads"),
            (None, None)
        );

        manager
            .append_reasoning_changed(
                session.id,
                Some("low".to_owned()),
                None,
                Some(scope_b.clone()),
            )
            .await
            .expect("set effort for model b");

        // Returning to model a restores the effort previously set for model a.
        manager
            .append_model_changed(
                session.id,
                scope_a.provider.clone(),
                scope_a.model.clone(),
                bcode_session_models::ModelSelectionSource::UserExplicit,
            )
            .await
            .expect("return to model a");
        assert_eq!(
            manager
                .current_reasoning_selection(session.id)
                .await
                .expect("reasoning reads"),
            (Some("high".to_owned()), None)
        );
        assert_eq!(
            manager
                .remembered_reasoning_for_model(session.id, scope_b)
                .await
                .expect("remembered reads")
                .expect("model b remembered")
                .effort,
            Some("low".to_owned())
        );
        manager.shutdown_catalog_updates().await;
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn per_model_reasoning_memory_stays_bounded() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(Some("bounded".to_owned()), test_working_directory())
            .await
            .expect("session should be created");
        let overflow = crate::state::REASONING_MEMORY_CAPACITY + 4;
        for index in 0..overflow {
            let scope =
                bcode_session_models::ModelScopeKey::new("provider", format!("model-{index}"));
            manager
                .append_reasoning_changed(
                    session.id,
                    Some(format!("effort-{index}")),
                    None,
                    Some(scope),
                )
                .await
                .expect("set effort");
        }
        // The oldest entries are evicted while the newest remain resolvable.
        let evicted = bcode_session_models::ModelScopeKey::new("provider", "model-0");
        assert!(
            manager
                .remembered_reasoning_for_model(session.id, evicted)
                .await
                .expect("remembered reads")
                .is_none()
        );
        let retained =
            bcode_session_models::ModelScopeKey::new("provider", format!("model-{}", overflow - 1));
        assert_eq!(
            manager
                .remembered_reasoning_for_model(session.id, retained)
                .await
                .expect("remembered reads")
                .expect("newest remembered")
                .effort,
            Some(format!("effort-{}", overflow - 1))
        );
        manager.shutdown_catalog_updates().await;
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn draft_session_composer_survives_manager_restart() {
        let root = unique_temp_dir();
        let working_directory = test_working_directory();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        manager
            .set_draft_session_composer_draft(
                working_directory.clone(),
                "preserved draft".to_owned(),
            )
            .await
            .expect("draft writes");
        manager.shutdown_catalog_updates().await;
        drop(manager);

        let restored = SessionManager::persistent(&root).expect("manager restores");
        assert_eq!(
            restored
                .draft_session_composer_draft(working_directory)
                .await
                .expect("draft reads")
                .as_deref(),
            Some("preserved draft")
        );
        restored.shutdown_catalog_updates().await;
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn stale_catalog_writer_cannot_regress_newer_summary() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(Some("newer".to_owned()), test_working_directory())
            .await
            .expect("session creates");
        manager.flush_catalog_updates().await;
        let newer = manager
            .session_summary(session.id)
            .await
            .expect("summary exists");
        let mut older = newer.clone();
        older.name = Some("stale".to_owned());
        older.explicit_name = Some("stale".to_owned());
        older.updated_at_ms = newer.updated_at_ms.saturating_sub(1);

        let catalog = db::GlobalSessionDb::open_turso_in_root(&root)
            .await
            .expect("catalog opens");
        catalog
            .upsert_sessions(&root, &[older])
            .await
            .expect("stale write is safely skipped");
        let stored = catalog
            .list_sessions()
            .await
            .expect("catalog lists")
            .into_iter()
            .find(|summary| summary.id == session.id)
            .expect("catalog row exists");
        catalog.close().await.expect("catalog closes");
        assert_eq!(stored.updated_at_ms, newer.updated_at_ms);
        assert_eq!(stored.name, newer.name);
        manager.shutdown_catalog_updates().await;
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn transient_catalog_failure_does_not_fail_append_and_retries_latest_summary() {
        let root = unique_temp_dir();
        let metrics = MetricsRegistry::in_memory();
        let manager = SessionManager::persistent_with_metrics(&root, metrics.clone())
            .expect("manager should initialize");
        let session = manager
            .create_session(Some("retry".to_owned()), test_working_directory())
            .await
            .expect("session creates");
        manager.flush_catalog_updates().await;
        manager.fail_next_catalog_flush_before_commit();
        manager
            .append_event(
                session.id,
                SessionEventKind::SystemMessage {
                    text: "canonical append survives".to_owned(),
                },
            )
            .await
            .expect("canonical append succeeds independently");
        let expected = manager
            .session_summary(session.id)
            .await
            .expect("summary exists");
        manager.flush_catalog_updates().await;

        let catalog = db::GlobalSessionDb::open_turso_in_root(&root)
            .await
            .expect("catalog opens");
        let stored = catalog
            .list_sessions()
            .await
            .expect("catalog lists")
            .into_iter()
            .find(|summary| summary.id == session.id)
            .expect("catalog row exists");
        catalog.close().await.expect("catalog closes");
        assert_eq!(stored.updated_at_ms, expected.updated_at_ms);
        assert_eq!(
            metrics
                .snapshot()
                .counters
                .get("session.catalog.retry_total"),
            Some(&1)
        );
        manager.shutdown_catalog_updates().await;
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn catalog_tombstone_rejects_delayed_equal_or_older_summary() {
        let root = unique_temp_dir();
        let metrics = MetricsRegistry::in_memory();
        let coordinator =
            super::catalog_updates::CatalogUpdateCoordinator::new(root.clone(), metrics.clone());
        coordinator.start();
        let session_id = SessionId::new();
        let summary = SessionSummary {
            origin: None,
            parent_id: None,
            id: session_id,
            name: Some("deleted".to_owned()),
            explicit_name: Some("deleted".to_owned()),
            derived_title: None,
            automatic_title: None,
            automatic_title_source_sequence: None,
            title_source: SessionTitleSource::Explicit,
            client_count: 0,
            created_at_ms: 10,
            updated_at_ms: 20,
            working_directory: test_working_directory(),
            import: None,
            execution: None,
            location: None,
        };
        coordinator.delete(session_id, 20).await;
        coordinator.schedule(summary).await;
        assert_eq!(coordinator.pending_len().await, 0);
        assert_eq!(coordinator.tombstone_len().await, 1);
        coordinator.flush().await;
        assert_eq!(
            metrics
                .snapshot()
                .counters
                .get("session.catalog.tombstone_skip_total"),
            Some(&1)
        );
        coordinator.shutdown().await;
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn committed_tombstone_rejects_late_summary_resurrection() {
        let root = unique_temp_dir();
        let coordinator = super::catalog_updates::CatalogUpdateCoordinator::new(
            root.clone(),
            MetricsRegistry::in_memory(),
        );
        coordinator.start();
        let session_id = SessionId::new();
        let summary = SessionSummary {
            origin: None,
            parent_id: None,
            id: session_id,
            name: Some("deleted".to_owned()),
            explicit_name: Some("deleted".to_owned()),
            derived_title: None,
            automatic_title: None,
            automatic_title_source_sequence: None,
            title_source: SessionTitleSource::Explicit,
            client_count: 0,
            created_at_ms: 10,
            updated_at_ms: 20,
            working_directory: test_working_directory(),
            import: None,
            execution: None,
            location: None,
        };
        let catalog = db::GlobalSessionDb::open_turso_in_root(&root)
            .await
            .expect("catalog opens");
        catalog
            .upsert_sessions(&root, std::slice::from_ref(&summary))
            .await
            .expect("summary inserts");
        catalog.close().await.expect("catalog closes");

        coordinator.delete(session_id, 20).await;
        coordinator.flush().await;
        coordinator.schedule(summary).await;
        coordinator.flush().await;

        let catalog = db::GlobalSessionDb::open_turso_in_root(&root)
            .await
            .expect("catalog reopens");
        assert!(
            catalog
                .list_sessions()
                .await
                .expect("catalog lists")
                .iter()
                .all(|stored| stored.id != session_id)
        );
        catalog.close().await.expect("catalog closes");
        coordinator.shutdown().await;
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn catalog_product_lifecycle_survives_restart_and_deletion() {
        let root = unique_temp_dir();
        let initial_working_directory = test_working_directory();
        let changed_working_directory = root.join("changed-working-directory");
        std::fs::create_dir_all(&changed_working_directory).expect("changed cwd creates");
        let manager = SessionManager::persistent(&root).expect("manager initializes");
        manager
            .set_draft_session_composer_draft(
                initial_working_directory.clone(),
                "draft before create".to_owned(),
            )
            .await
            .expect("draft persists");
        let session = manager
            .create_session(
                Some("initial".to_owned()),
                initial_working_directory.clone(),
            )
            .await
            .expect("session creates");
        manager
            .append_user_message(session.id, ClientId::new(), "user turn".to_owned())
            .await
            .expect("user turn persists");
        manager
            .append_assistant_reasoning_activity(
                session.id,
                "turn-1".to_owned(),
                bcode_session_models::ReasoningActivity {
                    activity_id: "reason-1".to_owned(),
                    order: 0,
                    status: bcode_session_models::ReasoningActivityStatus::Completed,
                    parts: Vec::new(),
                    opaque: false,
                },
            )
            .await
            .expect("reasoning persists");
        manager
            .append_tool_call_requested(
                session.id,
                AppendToolCallRequestedInput {
                    tool_call_id: "tool-1".to_owned(),
                    tool_name: "fixture.run".to_owned(),
                    arguments_json: "{}".to_owned(),
                    ..AppendToolCallRequestedInput::default()
                },
            )
            .await
            .expect("tool request persists");
        manager
            .append_tool_invocation_result(
                session.id,
                bcode_session_models::ToolInvocationResultRecord {
                    invocation_id: "tool-1".to_owned(),
                    model_output: "tool output".to_owned(),
                    is_error: false,
                    presentation: None,
                    result: None,
                    content: Vec::new(),
                },
            )
            .await
            .expect("tool result persists");
        manager
            .append_assistant_message(session.id, "assistant output".to_owned())
            .await
            .expect("assistant output persists");
        manager
            .rename_session(session.id, Some("renamed".to_owned()))
            .await
            .expect("rename persists");
        manager
            .change_session_working_directory(session.id, changed_working_directory.clone())
            .await
            .expect("working directory persists");
        manager.flush_catalog_updates().await;
        let listed = manager.list_sessions(&changed_working_directory).await;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name.as_deref(), Some("renamed"));
        assert_eq!(
            listed[0].working_directory,
            std::fs::canonicalize(&changed_working_directory).expect("changed cwd canonicalizes")
        );
        manager.shutdown_catalog_updates().await;
        drop(manager);

        let restarted = SessionManager::persistent(&root).expect("manager restarts");
        let listed = restarted.list_sessions(&changed_working_directory).await;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, session.id);
        assert_eq!(
            restarted
                .draft_session_composer_draft(initial_working_directory.clone())
                .await
                .expect("draft reads"),
            Some("draft before create".to_owned())
        );
        let history = restarted
            .session_history(session.id)
            .await
            .expect("history reads");
        assert!(history.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::AssistantMessage { text } if text == "assistant output"
        )));
        assert!(history.iter().any(|event| matches!(
            event.kind,
            SessionEventKind::ToolInvocationResultRecorded { .. }
        )));
        restarted
            .delete_session(session.id)
            .await
            .expect("session deletes");
        restarted.flush_catalog_updates().await;
        assert_eq!(
            restarted.list_sessions(&changed_working_directory).await,
            [] as [bcode_session_models::SessionSummary; 0]
        );
        restarted.shutdown_catalog_updates().await;
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn sustained_catalog_activity_coalesces_batches_and_restart_keeps_wal_bounded() {
        let root = unique_temp_dir();
        let metrics = MetricsRegistry::in_memory();
        for restart in 0..3 {
            let manager = SessionManager::persistent_with_metrics(&root, metrics.clone())
                .expect("manager initializes");
            let session = manager
                .create_session(Some(format!("restart {restart}")), test_working_directory())
                .await
                .expect("session creates");
            for event in 0..100 {
                manager
                    .append_event(
                        session.id,
                        SessionEventKind::SystemMessage {
                            text: format!("restart {restart} event {event}"),
                        },
                    )
                    .await
                    .expect("event appends");
            }
            manager.shutdown_catalog_updates().await;
            let wal_bytes = std::fs::metadata(std::path::PathBuf::from(format!(
                "{}-wal",
                db::global_catalog_db_path(&root).display()
            )))
            .map_or(0, |metadata| metadata.len());
            assert!(
                wal_bytes <= 512 * 1024,
                "restart {restart} exceeded the bounded 512 KiB catalog WAL test budget: {wal_bytes} bytes"
            );
        }
        let snapshot = metrics.snapshot();
        let scheduled = snapshot
            .counters
            .get("session.catalog.scheduled_total")
            .copied()
            .unwrap_or(0);
        let flushes = snapshot
            .counters
            .get("session.catalog.flush_total")
            .copied()
            .unwrap_or(0);
        assert!(scheduled >= 300);
        assert!(flushes > 0 && flushes < scheduled / 2);
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn catalog_updates_publish_batch_metrics_and_remain_bounded_by_session() {
        let root = unique_temp_dir();
        let metrics = MetricsRegistry::in_memory();
        let manager = SessionManager::persistent_with_metrics(&root, metrics.clone())
            .expect("manager should initialize");
        let session = manager
            .create_session(Some("metrics".to_owned()), test_working_directory())
            .await
            .expect("session creates");
        for index in 0..50 {
            manager
                .append_event(
                    session.id,
                    SessionEventKind::SystemMessage {
                        text: format!("metric event {index}"),
                    },
                )
                .await
                .expect("event appends");
        }
        // The worker may flush during the append loop; the invariant is at most
        // one pending summary per session, not that the worker has not run yet.
        assert!(manager.pending_catalog_updates().await <= 1);
        manager.flush_catalog_updates().await;
        let snapshot = metrics.snapshot();
        assert_eq!(
            snapshot.gauges.get("session.catalog.pending_sessions"),
            Some(&0)
        );
        assert!(
            snapshot
                .counters
                .get("session.catalog.flush_total")
                .is_some_and(|count| *count >= 1)
        );
        assert!(
            snapshot
                .histograms
                .get("session.catalog.flush_summaries")
                .is_some_and(|histogram| histogram.count >= 1 && histogram.max == Some(1))
        );
        assert!(
            snapshot
                .counters
                .get("session.catalog.coalesced_total")
                .is_some_and(|count| *count > 0)
        );
        manager.shutdown_catalog_updates().await;
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    async fn activity_pages(manager: &SessionManager, limit: usize) -> Vec<SessionId> {
        let mut after = None;
        let mut ids = Vec::new();
        loop {
            let page = manager
                .discovery_activity_page(after, false, limit)
                .await
                .expect("activity page");
            assert!(page.len() <= limit);
            ids.extend(page.iter().map(|candidate| {
                assert!(candidate.summary.is_some(), "a readable manifest");
                candidate.position.id
            }));
            if page.len() < limit {
                return ids;
            }
            after = page.last().map(|candidate| candidate.position);
        }
    }

    #[tokio::test]
    async fn activity_pages_hold_changes_that_the_catalog_database_does_not() {
        let directory = tempfile::tempdir().expect("directory");
        let manager = SessionManager::persistent(directory.path()).expect("manager");
        let create = |name: &str| {
            let created =
                manager.create_session(Some(name.to_owned()), directory.path().to_path_buf());
            async move {
                // Sessions created in one millisecond would be ordered by their IDs.
                tokio::time::sleep(Duration::from_millis(2)).await;
                created.await.expect("session").id
            }
        };
        let mut saved = Vec::new();
        for name in ["one", "two", "three"] {
            saved.push(create(name).await);
        }
        manager.flush_catalog_updates().await;

        // From here on nothing more reaches `catalog.db`.
        let gate = manager
            .store
            .as_ref()
            .expect("store")
            .gate_catalog_persistence()
            .await;
        let writing = create("being written").await;
        gate.entered().await;
        let rows = SessionStore::new(directory.path())
            .discovery_activity_page(None, false, 256)
            .await
            .expect("catalog rows");
        assert_eq!(rows.len(), saved.len(), "the new session has no row yet");
        let queued = create("queued").await;
        // The saved row of this one is out of date and belongs elsewhere now.
        tokio::time::sleep(Duration::from_millis(2)).await;
        manager
            .rename_session(saved[0], Some("renamed".to_owned()))
            .await
            .expect("rename");
        let deletion = {
            let manager = manager.clone();
            let deleted = saved[2];
            tokio::spawn(async move { manager.delete_session(deleted).await })
        };
        let expected = [saved[0], queued, writing, saved[1]];
        tokio::time::timeout(Duration::from_secs(10), async {
            while activity_pages(&manager, 256).await != expected {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the page holds what was not saved, without the deleted session");
        for limit in 1..=5 {
            assert_eq!(activity_pages(&manager, limit).await, expected, "{limit}");
        }

        drop(gate);
        deletion.await.expect("join").expect("deletion");
        manager.flush_catalog_updates().await;
        assert_eq!(activity_pages(&manager, 2).await, expected);
        manager.shutdown_catalog_updates().await;
    }

    #[tokio::test]
    async fn activity_pages_know_scanned_sessions_before_a_catalog_database_exists() {
        let directory = tempfile::tempdir().expect("directory");
        let manager = SessionManager::persistent(directory.path()).expect("manager");
        let session = manager
            .create_session(Some("kept".to_owned()), directory.path().to_path_buf())
            .await
            .expect("session");
        manager.shutdown_catalog_updates().await;
        drop(manager);
        std::fs::remove_file(db::global_catalog_db_path(directory.path())).expect("catalog");

        let manager = SessionManager::persistent_lazy(directory.path());
        let gate = manager
            .store
            .as_ref()
            .expect("store")
            .gate_catalog_persistence()
            .await;
        manager.scan_catalog().await.expect("scan");
        assert_eq!(activity_pages(&manager, 2).await, [session.id]);
        drop(gate);
        manager.shutdown_catalog_updates().await;
    }

    #[tokio::test]
    async fn catalog_updates_coalesce_and_flush_latest_summary() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(Some("coalesce".to_owned()), test_working_directory())
            .await
            .expect("session creates");
        for index in 0..100 {
            manager
                .append_event(
                    session.id,
                    SessionEventKind::SystemMessage {
                        text: format!("catalog event {index}"),
                    },
                )
                .await
                .expect("event appends");
            // Coalescing is the contract: however many events land, at most one catalog update is
            // pending per session. The background worker may legitimately flush during a slow
            // append loop, so `0` is acceptable; `2` or more would mean updates stopped coalescing.
            assert!(
                manager.pending_catalog_updates().await <= 1,
                "catalog updates for one session must coalesce"
            );
        }
        let expected = manager
            .session_summary(session.id)
            .await
            .expect("summary exists");
        manager.flush_catalog_updates().await;
        assert_eq!(manager.pending_catalog_updates().await, 0);

        let catalog = db::GlobalSessionDb::open_turso_in_root(&root)
            .await
            .expect("catalog opens");
        let stored = catalog
            .list_sessions()
            .await
            .expect("catalog lists")
            .into_iter()
            .find(|summary| summary.id == session.id)
            .expect("catalog row exists");
        catalog.close().await.expect("catalog closes");
        assert_eq!(stored.updated_at_ms, expected.updated_at_ms);
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn session_summary_pages_are_bounded_ordered_and_cursor_continuable() {
        let manager = SessionManager::default();
        let workspace = tempfile::tempdir().expect("workspace");
        for index in 0..6 {
            manager
                .create_session(
                    Some(format!("page session {index}")),
                    workspace.path().to_path_buf(),
                )
                .await
                .expect("create session");
        }

        let first = manager
            .session_summaries_page(&BTreeSet::new(), None, None, None, 2)
            .await;
        assert_eq!(first.len(), 3, "one lookahead summary is retained");
        assert!(first.windows(2).all(|pair| {
            (pair[0].updated_at_ms, pair[0].id) < (pair[1].updated_at_ms, pair[1].id)
        }));
        let cursor = (first[1].updated_at_ms, first[1].id);
        let second = manager
            .session_summaries_page(&BTreeSet::new(), None, None, Some(cursor), 2)
            .await;
        assert_eq!(second.len(), 3);
        assert!(second.iter().all(|summary| {
            (summary.updated_at_ms, summary.id) > cursor
                && summary.id != first[0].id
                && summary.id != first[1].id
        }));
    }

    fn session_database_files(
        root: &std::path::Path,
        session_id: SessionId,
    ) -> Vec<(String, Vec<u8>)> {
        let path = db::session_db_path(root, session_id);
        let file_name = path
            .file_name()
            .expect("database filename")
            .to_string_lossy();
        let mut files = std::fs::read_dir(path.parent().expect("database parent"))
            .expect("database directory")
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(file_name.as_ref())
            })
            .map(|entry| {
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    std::fs::read(entry.path()).expect("database bytes"),
                )
            })
            .collect::<Vec<_>>();
        files.sort_by(|left, right| left.0.cmp(&right.0));
        files
    }

    #[derive(Clone, Copy)]
    enum MigrationBenchmarkProfile {
        Small,
        Medium,
        Large,
    }

    impl MigrationBenchmarkProfile {
        const fn event_count(self) -> usize {
            match self {
                Self::Small => 100,
                Self::Medium => 5_000,
                Self::Large => 50_000,
            }
        }

        const fn name(self) -> &'static str {
            match self {
                Self::Small => "small",
                Self::Medium => "medium",
                Self::Large => "large-50k",
            }
        }
    }

    async fn generate_legacy_migration_benchmark_store(
        root: &std::path::Path,
        profile: MigrationBenchmarkProfile,
    ) -> SessionId {
        generate_migration_benchmark_store(root, profile, 3).await
    }

    async fn generate_current_migration_benchmark_store(
        root: &std::path::Path,
        profile: MigrationBenchmarkProfile,
    ) -> SessionId {
        let session_id = generate_migration_benchmark_store(root, profile, 3).await;
        let maintenance = lease::acquire_session_maintenance_guard(root, session_id)
            .expect("benchmark maintenance guard");
        let write = lease::acquire_maintenance_session_write_lock(&maintenance, root, session_id)
            .expect("benchmark write guard");
        db::SessionDb::migrate_turso_in_root(session_id, root, &maintenance, &write)
            .await
            .expect("benchmark current migration");
        drop(write);
        drop(maintenance);
        session_id
    }

    async fn generate_migration_benchmark_store(
        root: &std::path::Path,
        profile: MigrationBenchmarkProfile,
        writer_epoch: u32,
    ) -> SessionId {
        let session_id = SessionId::new();
        let db = db::SessionDb::open_turso_in_root(session_id, root)
            .await
            .expect("benchmark DB");
        let tx = db
            .database()
            .begin_transaction()
            .await
            .expect("benchmark transaction");
        for sequence in 0..profile.event_count() {
            let sequence = u64::try_from(sequence).expect("benchmark sequence fits");
            let kind = if sequence == 0 {
                SessionEventKind::SessionCreated {
                    origin: None,
                    name: Some(format!("migration benchmark {}", profile.name())),
                    working_directory: test_working_directory(),
                }
            } else if sequence % 2 == 0 {
                SessionEventKind::AssistantMessage {
                    text: format!("synthetic assistant message {sequence}"),
                }
            } else {
                SessionEventKind::UserMessage {
                    client_id: ClientId::new(),
                    text: format!("synthetic user message {sequence}"),
                    admission: bcode_session_models::TurnAdmissionMetadata::default(),
                }
            };
            let event = SessionEvent {
                schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
                sequence,
                timestamp_ms: sequence,
                session_id,
                provenance: None,
                kind,
            };
            let payload = persisted::encode_session_event(&event).expect("benchmark event encode");
            let event_type = match event.kind {
                SessionEventKind::SessionCreated { .. } => "session_created",
                SessionEventKind::UserMessage { .. } => "user_message",
                SessionEventKind::AssistantMessage { .. } => "assistant_message",
                _ => unreachable!("benchmark generator uses three event kinds"),
            };
            tx.insert("events")
                .value(
                    "event_seq",
                    switchy::database::DatabaseValue::Int64(
                        i64::try_from(sequence).expect("benchmark sequence fits i64"),
                    ),
                )
                .value("event_type", event_type)
                .value(
                    "schema_version",
                    switchy::database::DatabaseValue::Int32(i32::from(
                        CURRENT_SESSION_EVENT_SCHEMA_VERSION,
                    )),
                )
                .value(
                    "created_at_ms",
                    switchy::database::DatabaseValue::Int64(
                        i64::try_from(sequence).expect("benchmark timestamp fits i64"),
                    ),
                )
                .value("payload", payload)
                .execute(&*tx)
                .await
                .expect("benchmark canonical insert");
        }
        tx.update("session_storage_contract")
            .value(
                "writer_epoch",
                switchy::database::DatabaseValue::Int64(i64::from(writer_epoch)),
            )
            .where_eq("contract_id", switchy::database::DatabaseValue::Int32(1))
            .execute(&*tx)
            .await
            .expect("legacy writer epoch");
        tx.commit().await.expect("benchmark transaction commit");
        drop(db);
        session_id
    }

    const MIGRATION_PROGRESS_OVERHEAD_PERCENT_BUDGET: u128 = 10;
    const MIGRATION_PROGRESS_OVERHEAD_FIXED_BUDGET_MS: u128 = 25;
    const CURRENT_SESSION_PREPARE_P95_BUDGET_MS: u128 = 25;

    #[tokio::test]
    async fn normal_investigation_reads_are_byte_for_byte_non_mutating() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(
                Some("investigation immutability".to_owned()),
                test_working_directory(),
            )
            .await
            .expect("session should create");
        manager
            .append_event(
                session.id,
                SessionEventKind::PermissionResolved {
                    permission_id: "permission-1".to_owned(),
                    approved: true,
                },
            )
            .await
            .expect("append investigation event");
        tokio::time::sleep(Duration::from_millis(50)).await;
        let before = session_database_files(&root, session.id);

        let page = manager
            .session_history_page(
                session.id,
                SessionHistoryQuery {
                    cursor: None,
                    limit: 10,
                    direction: bcode_session_models::SessionHistoryDirection::Forward,
                },
            )
            .await
            .expect("history page");
        assert_eq!(page.events.len(), 2);
        manager
            .session_history_around(
                session.id,
                bcode_session_models::SessionHistoryAroundQuery {
                    sequence: 1,
                    before: 1,
                    after: 1,
                },
            )
            .await
            .expect("history around");
        manager
            .session_inspection_page(
                session.id,
                bcode_session_models::SessionInspectionQuery {
                    category: bcode_session_models::SessionInspectionCategory::Permissions,
                    cursor: None,
                    limit: 10,
                    direction: bcode_session_models::SessionHistoryDirection::Forward,
                },
            )
            .await
            .expect("inspection page");

        tokio::time::sleep(Duration::from_millis(50)).await;
        let after = session_database_files(&root, session.id);
        assert_eq!(
            after, before,
            "normal investigation reads must not mutate DB or sidecars"
        );
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn session_health_is_byte_for_byte_non_mutating() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(
                Some("health immutability".to_string()),
                test_working_directory(),
            )
            .await
            .expect("session should create");
        tokio::time::sleep(Duration::from_millis(50)).await;
        let before = session_database_files(&root, session.id);

        assert_eq!(
            manager.session_health(session.id).await,
            SessionHealth::Ready
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        let after = session_database_files(&root, session.id);
        assert_eq!(
            after, before,
            "session health must not mutate DB or sidecars"
        );
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn session_health_reports_incompatible_storage_writer_epoch() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(Some("writer health".to_string()), test_working_directory())
            .await
            .expect("session should create");
        let db = db::SessionDb::open_turso_in_root(session.id, &root)
            .await
            .expect("open session db");
        let future_epoch = u64::from(db::CURRENT_SESSION_STORAGE_WRITER_EPOCH).saturating_add(1);
        db.database()
            .update("session_storage_contract")
            .value(
                "writer_epoch",
                switchy::database::DatabaseValue::Int64(
                    i64::try_from(future_epoch).expect("epoch fits"),
                ),
            )
            .execute(db.database())
            .await
            .expect("set future writer epoch");

        assert_eq!(
            manager.session_health(session.id).await,
            SessionHealth::WriterIncompatible {
                actual: Some(future_epoch),
                expected: u64::from(db::CURRENT_SESSION_STORAGE_WRITER_EPOCH),
            }
        );
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn complete_history_does_not_require_runtime_lease_or_writer_compatibility() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(
                Some("read-only incompatible export".to_owned()),
                test_working_directory(),
            )
            .await
            .expect("session should create");
        let db = db::SessionDb::open_turso_in_root(session.id, &root)
            .await
            .expect("open session db");
        let future_epoch = u64::from(db::CURRENT_SESSION_STORAGE_WRITER_EPOCH).saturating_add(1);
        db.database()
            .update("session_storage_contract")
            .value(
                "writer_epoch",
                switchy::database::DatabaseValue::Int64(
                    i64::try_from(future_epoch).expect("epoch fits"),
                ),
            )
            .execute(db.database())
            .await
            .expect("set future writer epoch");
        let handle = manager
            .inner
            .lock()
            .await
            .sessions
            .remove(&session.id)
            .expect("remove cached actor handle");
        handle.shutdown().await.expect("shutdown cached actor");

        let history = manager
            .session_history(session.id)
            .await
            .expect("explicit history should remain inspectable");
        assert_eq!(history.len(), 1);
        assert!(matches!(
            history[0].kind,
            SessionEventKind::SessionCreated { .. }
        ));
        assert!(matches!(
            manager.ensure_session_loaded(session.id).await,
            Err(SessionError::Db(
                db::SessionDbError::WriterIncompatible { .. }
            ))
        ));
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn bounded_history_does_not_require_runtime_lease_or_writer_compatibility() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(
                Some("read-only incompatible history".to_owned()),
                test_working_directory(),
            )
            .await
            .expect("session should create");
        let db = db::SessionDb::open_turso_in_root(session.id, &root)
            .await
            .expect("open session db");
        let future_epoch = u64::from(db::CURRENT_SESSION_STORAGE_WRITER_EPOCH).saturating_add(1);
        db.database()
            .update("session_storage_contract")
            .value(
                "writer_epoch",
                switchy::database::DatabaseValue::Int64(
                    i64::try_from(future_epoch).expect("epoch fits"),
                ),
            )
            .execute(db.database())
            .await
            .expect("set future writer epoch");
        let handle = manager
            .inner
            .lock()
            .await
            .sessions
            .remove(&session.id)
            .expect("remove cached actor handle");
        handle.shutdown().await.expect("shutdown cached actor");

        let page = manager
            .session_history_page(
                session.id,
                SessionHistoryQuery {
                    cursor: None,
                    direction: bcode_session_models::SessionHistoryDirection::Forward,
                    limit: 10,
                },
            )
            .await
            .expect("bounded history should remain inspectable");
        assert_eq!(page.events.len(), 1);
        assert!(matches!(
            page.events[0].kind,
            SessionEventKind::SessionCreated { .. }
        ));
        assert!(matches!(
            manager.ensure_session_loaded(session.id).await,
            Err(SessionError::Db(
                db::SessionDbError::WriterIncompatible { .. }
            ))
        ));
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn session_health_composes_migratable_and_owner_blocked_historical_state() {
        let root = unique_temp_dir();
        let session_id =
            generate_legacy_migration_benchmark_store(&root, MigrationBenchmarkProfile::Small)
                .await;
        let manager = SessionManager::persistent(&root).expect("manager");

        assert_eq!(
            manager.session_health(session_id).await,
            SessionHealth::Migratable {
                source: 3,
                target: u64::from(db::CURRENT_SESSION_STORAGE_WRITER_EPOCH),
            }
        );
        let owner = lease::acquire_session_lease(
            &root,
            session_id,
            &lease::SessionLeaseOwnerContext {
                daemon_namespace: Some("older-daemon".to_owned()),
                build_fingerprint: Some("older-build".to_owned()),
                storage_writer_epoch: Some(3),
                daemon_instance_id: Some("older-instance".to_owned()),
                endpoint: Some("older.sock".to_owned()),
                ..lease::SessionLeaseOwnerContext::default()
            },
        )
        .expect("older owner");
        let health = manager.session_health(session_id).await;
        let SessionHealth::BlockedOwner {
            source,
            target,
            owners,
        } = health
        else {
            panic!("expected blocked-owner health");
        };
        assert_eq!(source, 3);
        assert_eq!(target, u64::from(db::CURRENT_SESSION_STORAGE_WRITER_EPOCH));
        assert_eq!(owners, vec![owner.owner().clone()]);
        drop(owner);
        std::fs::remove_dir_all(root).expect("temp dir cleanup");
    }

    #[tokio::test]
    async fn session_health_reports_missing_artifact_projection_as_stale() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should create");
        let session = manager
            .create_session(Some("health".to_owned()), test_working_directory())
            .await
            .expect("session should create");
        assert_eq!(
            manager.session_health(session.id).await,
            SessionHealth::Ready
        );

        let db = db::SessionDb::open_turso_in_root(session.id, &root)
            .await
            .expect("session DB should open");
        db.database()
            .delete("projection_checkpoints")
            .where_eq("projection_name", "artifact_references")
            .execute(db.database())
            .await
            .expect("remove checkpoint");

        assert_eq!(
            manager.session_health(session.id).await,
            SessionHealth::ProjectionStale {
                projection: "artifact_references",
                checkpoint: None,
                expected: 0,
            }
        );
    }

    async fn persistent_artifact_session_bytes(
        root: &std::path::Path,
        artifact_bytes: u64,
        transient_updates: usize,
    ) -> u64 {
        let manager = SessionManager::persistent(root).expect("manager should create");
        let session = manager
            .create_session(Some("artifact-size".to_owned()), test_working_directory())
            .await
            .expect("session should create");
        let _attachment = manager
            .attach_session(session.id, ClientId::new())
            .await
            .expect("session should attach");
        manager
            .append_tool_call_requested(
                session.id,
                AppendToolCallRequestedInput {
                    tool_call_id: "call-1".to_owned(),
                    producer_plugin_id: Some("fixture.plugin".to_owned()),
                    tool_name: "fixture.run".to_owned(),
                    arguments_json: "{}".to_owned(),
                    working_directory: None,
                },
            )
            .await
            .expect("request should append");
        for sequence in 0..transient_updates {
            manager
                .publish_live_event(
                    session.id,
                    SessionLiveEventKind::ToolContributionPlaced {
                        envelope: bcode_session_models::ToolContributionEnvelope::new(
                            bcode_session_models::ToolContributionPlacement::Hidden,
                            bcode_session_models::ToolContributionEvent {
                                invocation_id: "call-1".to_owned(),
                                contribution_id: "transient-volume".to_owned(),
                                sequence: u64::try_from(sequence).expect("sequence"),
                                producer_id: "fixture.plugin".to_owned(),
                                schema: "fixture.transient-volume".to_owned(),
                                schema_version: 1,
                                operation: bcode_session_models::ToolContributionOperation::Upsert,
                                persistence:
                                    bcode_session_models::ToolContributionPersistence::Transient,
                                artifact: None,
                                payload: serde_json::json!({"chunk": "x".repeat(4_096)}),
                            },
                        ),
                    },
                )
                .await
                .expect("transient contribution should publish");
        }
        manager
            .append_event(
                session.id,
                SessionEventKind::ToolInvocationResultRecorded {
                    record: bcode_session_models::ToolInvocationResultRecord {
                        invocation_id: "call-1".to_owned(),
                        model_output: "bounded result".to_owned(),
                        is_error: false,
                        presentation: None,
                        result: Some(ToolInvocationResult::Artifact {
                            artifact: Box::new(bcode_session_models::ToolArtifact {
                                artifact_id: "artifact-1".to_owned(),
                                producer_plugin_id: "fixture.plugin".to_owned(),
                                schema: "fixture.artifact".to_owned(),
                                schema_version: 1,
                                tool_call_id: Some("call-1".to_owned()),
                                title: None,
                                metadata: serde_json::Value::Null,
                                refs: vec![bcode_session_models::ToolArtifactRef {
                                    key: "complete_output".to_owned(),
                                    content_type: Some("application/octet-stream".to_owned()),
                                    storage_uri: Some("file:///external/artifact".to_owned()),
                                    byte_len: Some(artifact_bytes),
                                    metadata: None,
                                }],
                            }),
                        }),
                        content: Vec::new(),
                    },
                },
            )
            .await
            .expect("completion should append");
        drop(manager);
        tokio::time::sleep(Duration::from_millis(50)).await;

        let path = db::session_db_path(root, session.id);
        let file_name = path.file_name().expect("database filename");
        std::fs::read_dir(path.parent().expect("database parent"))
            .expect("database directory")
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(file_name.to_string_lossy().as_ref())
            })
            .filter_map(|entry| entry.metadata().ok())
            .map(|metadata| metadata.len())
            .sum()
    }

    #[tokio::test]
    async fn session_database_growth_is_independent_of_artifact_volume_and_transient_updates() {
        let low_root = unique_temp_dir();
        let high_root = unique_temp_dir();
        let low = persistent_artifact_session_bytes(&low_root, 100_000, 1).await;
        let high = persistent_artifact_session_bytes(&high_root, 900_000, 1_000).await;

        assert_eq!(low, high, "low={low} high={high}");
    }

    #[test]
    fn domain_metrics_count_payload_semantics_artifacts_and_compaction_boundaries() {
        let metrics = MetricsRegistry::in_memory();
        let session_id = SessionId::new();
        let artifact = bcode_session_models::ToolArtifact {
            artifact_id: "artifact".to_owned(),
            producer_plugin_id: "plugin".to_owned(),
            schema: "schema".to_owned(),
            schema_version: 1,
            tool_call_id: Some("call".to_owned()),
            title: None,
            metadata: serde_json::Value::Null,
            refs: vec![bcode_session_models::ToolArtifactRef {
                key: "recording".to_owned(),
                content_type: None,
                storage_uri: Some("artifact://recording".to_owned()),
                byte_len: Some(12),
                metadata: None,
            }],
        };
        let events = [
            SessionEvent {
                schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
                sequence: 1,
                timestamp_ms: 1,
                session_id,
                provenance: None,
                kind: SessionEventKind::ToolInvocationResultRecorded {
                    record: bcode_session_models::ToolInvocationResultRecord {
                        invocation_id: "call".to_owned(),
                        model_output: "done".to_owned(),
                        is_error: false,
                        presentation: None,
                        result: Some(ToolInvocationResult::Artifact {
                            artifact: Box::new(artifact),
                        }),
                        content: Vec::new(),
                    },
                },
            },
            SessionEvent {
                schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
                sequence: 2,
                timestamp_ms: 2,
                session_id,
                provenance: None,
                kind: SessionEventKind::ContextCompacted {
                    summary: "summary".to_owned(),
                    compacted_through_sequence: 1,
                },
            },
        ];
        for event in &events {
            super::record_session_event_domain_metrics(&metrics, event);
        }

        let snapshot = metrics.snapshot();
        assert_eq!(
            snapshot.counters.get("session.event.semantic_rows"),
            Some(&2)
        );
        assert_eq!(
            snapshot.counters.get("session.event.artifact_references"),
            Some(&1)
        );
        assert_eq!(
            snapshot.counters.get("session.event.compaction_boundaries"),
            Some(&1)
        );
        assert_eq!(
            snapshot
                .histograms
                .get("session.event.payload_bytes")
                .map(|histogram| histogram.count),
            Some(2)
        );
    }

    use bcode_session_models::{
        CURRENT_SESSION_EVENT_SCHEMA_VERSION, ClientId, ProjectionWindowAnchor,
        ProjectionWindowDirection, ProjectionWindowLimits, ProjectionWindowRequest,
        ProjectionWindowTarget, ProviderContextSnapshot, ProviderContextSnapshotOrigin,
        ProviderStreamEvent, RuntimeWorkKind, RuntimeWorkStatus, SessionEvent, SessionEventKind,
        SessionHistoryQuery, SessionId, SessionLiveEvent, SessionLiveEventKind,
        SessionProjectionKind, SessionTraceEvent, SessionTracePayload, SessionTracePhase,
        ToolInvocationResult, TraceBlobRef, WorkId,
    };
    use bcode_skill_models::{SkillActivationMode, SkillId};
    use serde::Serialize;
    use std::collections::BTreeMap;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

    fn test_session_event(
        session_id: SessionId,
        sequence: u64,
        kind: SessionEventKind,
    ) -> SessionEvent {
        SessionEvent {
            schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence,
            timestamp_ms: sequence,
            session_id,
            provenance: None,
            kind,
        }
    }

    fn provider_snapshot() -> ProviderContextSnapshot {
        ProviderContextSnapshot {
            format_version: 1,
            request_fingerprint: None,
            request_id: None,
            provider_plugin_id: "provider".to_string(),
            model_id: "model".to_string(),
            compatibility_key: "surface".to_string(),
            auth_profile: None,
            origin: ProviderContextSnapshotOrigin::Explicit,
            messages_json: "[]".to_string(),
            portable_summary: "portable".to_string(),
        }
    }

    #[test]
    fn in_memory_projection_selects_newest_marker_by_sequence_not_storage_order() {
        let id = SessionId::new();
        let history = vec![
            test_session_event(
                id,
                8,
                SessionEventKind::ContextCompacted {
                    summary: "newest".to_string(),
                    compacted_through_sequence: 2,
                },
            ),
            test_session_event(
                id,
                4,
                SessionEventKind::ProviderContextCompacted {
                    snapshot: provider_snapshot(),
                    compacted_through_sequence: 1,
                },
            ),
            test_session_event(
                id,
                5,
                SessionEventKind::AssistantMessage {
                    text: "retained".to_string(),
                },
            ),
        ];
        let projected = super::model_context_events_from_history(&history);
        assert_eq!(
            projected
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>(),
            vec![8, 5]
        );
    }

    #[test]
    fn copied_local_boundary_is_rewritten_to_destination_sequence() {
        let rewritten = super::derivation::rewrite_derived_event_kind(
            SessionEventKind::ContextCompacted {
                summary: "summary".to_string(),
                compacted_through_sequence: 10,
            },
            &BTreeMap::from([(10, 4)]),
        );
        assert!(matches!(
            rewritten,
            SessionEventKind::ContextCompacted {
                compacted_through_sequence: 4,
                ..
            }
        ));
    }

    #[test]
    fn copied_provider_boundary_is_rewritten_to_destination_sequence() {
        let rewritten = super::derivation::rewrite_derived_event_kind(
            SessionEventKind::ProviderContextCompacted {
                snapshot: provider_snapshot(),
                compacted_through_sequence: 10,
            },
            &BTreeMap::from([(10, 4)]),
        );
        assert!(matches!(
            rewritten,
            SessionEventKind::ProviderContextCompacted {
                compacted_through_sequence: 4,
                ..
            }
        ));
    }

    #[test]
    fn fork_cut_before_boundary_contains_no_future_marker() {
        let id = SessionId::new();
        let history = vec![
            test_session_event(
                id,
                1,
                SessionEventKind::AssistantMessage {
                    text: "old".to_string(),
                },
            ),
            test_session_event(
                id,
                3,
                SessionEventKind::ContextCompacted {
                    summary: "summary".to_string(),
                    compacted_through_sequence: 1,
                },
            ),
        ];
        let forked = history
            .into_iter()
            .filter(|event| event.sequence < 2)
            .collect::<Vec<_>>();
        assert!(
            !super::model_context_events_from_history(&forked)
                .iter()
                .any(|event| matches!(
                    event.kind,
                    SessionEventKind::ContextCompacted { .. }
                        | SessionEventKind::ProviderContextCompacted { .. }
                ))
        );
    }

    #[test]
    fn fork_cut_after_boundary_preserves_marker_and_retained_tail() {
        let id = SessionId::new();
        let history = vec![
            test_session_event(
                id,
                1,
                SessionEventKind::AssistantMessage {
                    text: "old".to_string(),
                },
            ),
            test_session_event(
                id,
                3,
                SessionEventKind::ContextCompacted {
                    summary: "summary".to_string(),
                    compacted_through_sequence: 1,
                },
            ),
            test_session_event(
                id,
                4,
                SessionEventKind::AssistantMessage {
                    text: "tail".to_string(),
                },
            ),
        ];
        let forked = history
            .into_iter()
            .filter(|event| event.sequence < 5)
            .collect::<Vec<_>>();
        assert_eq!(
            super::model_context_events_from_history(&forked)
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>(),
            vec![3, 4]
        );
    }

    #[allow(clippy::too_many_lines)]
    #[tokio::test]
    async fn ordered_live_text_operations_never_enter_history_and_restart_drops_state() {
        let root = unique_temp_dir();
        let session_id = {
            let manager = SessionManager::persistent(&root).expect("manager should create");
            let session = manager
                .create_session(Some("live streams".to_owned()), test_working_directory())
                .await
                .expect("session should create");
            let durable_before = manager
                .session_history(session.id)
                .await
                .expect("history before live updates");
            let assistant =
                |revision, operation| SessionLiveEventKind::AssistantTextStreamUpdated {
                    output_position: None,
                    turn_id: "turn-1".to_owned(),
                    segment_id: "segment-0".to_owned(),
                    segment_order: 0,
                    update: bcode_session_models::TextStreamUpdate {
                        generation: 0,
                        first_revision: revision,
                        revision,
                        operation,
                    },
                };
            for event in [
                assistant(
                    1,
                    bcode_session_models::TextStreamOperation::Append {
                        expected_offset: 0,
                        text: "partial".to_owned(),
                    },
                ),
                assistant(
                    2,
                    bcode_session_models::TextStreamOperation::Checkpoint {
                        start_offset: 0,
                        text: "partial".to_owned(),
                        total_bytes: 7,
                        truncated: false,
                    },
                ),
                SessionLiveEventKind::AssistantReasoningTextStreamUpdated {
                    output_position: None,
                    turn_id: "turn-1".to_owned(),
                    activity_id: "activity-0".to_owned(),
                    activity_order: 0,
                    part_id: "part-0".to_owned(),
                    kind: bcode_session_models::ReasoningContentKind::Summary,
                    role: bcode_session_models::ReasoningContentRole::Milestone,
                    part_order: 0,
                    update: bcode_session_models::TextStreamUpdate {
                        generation: 0,
                        first_revision: 1,
                        revision: 1,
                        operation: bcode_session_models::TextStreamOperation::Append {
                            expected_offset: 0,
                            text: "thought".to_owned(),
                        },
                    },
                },
                assistant(
                    3,
                    bcode_session_models::TextStreamOperation::Terminal {
                        status: bcode_session_models::TextStreamTerminalStatus::Cancelled,
                    },
                ),
            ] {
                let _ = manager.publish_live_event(session.id, event).await;
            }

            assert_eq!(
                manager
                    .session_history(session.id)
                    .await
                    .expect("history after live updates"),
                durable_before
            );
            let attachment = manager
                .attach_session(session.id, ClientId::new())
                .await
                .expect("active session should attach");
            assert_eq!(attachment.live_checkpoints.len(), 1);
            assert!(matches!(
                attachment.live_checkpoints[0].kind,
                SessionLiveEventKind::AssistantReasoningTextStreamUpdated { .. }
            ));
            session.id
        };

        let restarted = SessionManager::persistent(&root).expect("manager should restart");
        let attachment = restarted
            .attach_session(session_id, ClientId::new())
            .await
            .expect("restarted session should attach");
        assert_eq!(
            attachment.live_checkpoints,
            [] as [bcode_session_models::SessionLiveEvent; 0]
        );
        assert!(!attachment.history.iter().any(|event| matches!(
            event.kind,
            SessionEventKind::AssistantDelta { .. }
                | SessionEventKind::AssistantReasoningDelta { .. }
        )));
        std::fs::remove_dir_all(root).expect("temp session dir should be removed");
    }

    #[tokio::test]
    async fn live_assistant_text_delta_is_not_persisted() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should create");
        let session = manager
            .create_session(Some("test".to_string()), test_working_directory())
            .await
            .expect("session should create");
        let mut attachment = manager
            .attach_session(session.id, ClientId::new())
            .await
            .expect("session should attach");

        manager
            .publish_live_event(
                session.id,
                SessionLiveEventKind::AssistantTextDelta {
                    turn_id: "turn-1".to_string(),
                    segment_id: "segment-0".to_owned(),
                    segment_order: 0,
                    text: "live text".to_string(),
                },
            )
            .await
            .expect("live event should publish");

        let received = attachment
            .live_events
            .recv()
            .await
            .expect("subscriber should receive live event");
        assert_eq!(
            received.kind,
            SessionLiveEventKind::AssistantTextDelta {
                turn_id: "turn-1".to_string(),
                segment_id: "segment-0".to_owned(),
                segment_order: 0,
                text: "live text".to_string(),
            }
        );
        let persisted = manager
            .session_history(session.id)
            .await
            .expect("history should read");
        assert!(
            !persisted
                .iter()
                .any(|event| matches!(event.kind, SessionEventKind::AssistantDelta { .. }))
        );
        std::fs::remove_dir_all(root).expect("temp session dir should be removed");
    }

    #[tokio::test]
    async fn live_assistant_reasoning_delta_is_not_persisted() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should create");
        let session = manager
            .create_session(Some("test".to_string()), test_working_directory())
            .await
            .expect("session should create");
        let mut attachment = manager
            .attach_session(session.id, ClientId::new())
            .await
            .expect("session should attach");

        manager
            .publish_live_event(
                session.id,
                SessionLiveEventKind::AssistantReasoningDelta {
                    turn_id: "turn-1".to_string(),
                    text: "live reasoning".to_string(),
                },
            )
            .await
            .expect("live event should publish");

        let received = attachment
            .live_events
            .recv()
            .await
            .expect("subscriber should receive live event");
        assert_eq!(
            received.kind,
            SessionLiveEventKind::AssistantReasoningDelta {
                turn_id: "turn-1".to_string(),
                text: "live reasoning".to_string(),
            }
        );
        let persisted = manager
            .session_history(session.id)
            .await
            .expect("history should read");
        assert!(
            !persisted.iter().any(|event| matches!(
                event.kind,
                SessionEventKind::AssistantReasoningDelta { .. }
            ))
        );
        std::fs::remove_dir_all(root).expect("temp session dir should be removed");
    }

    #[tokio::test]
    async fn persisted_semantic_result_session_reopens_and_attaches() {
        let root = unique_temp_dir();
        let session_id = {
            let manager = SessionManager::persistent(&root).expect("manager should create");
            let session = manager
                .create_session(
                    Some("semantic reopen".to_string()),
                    test_working_directory(),
                )
                .await
                .expect("session should create");
            manager
                .append_tool_call_requested(
                    session.id,
                    crate::AppendToolCallRequestedInput {
                        tool_call_id: "call-1".to_string(),
                        tool_name: "shell.run".to_string(),
                        arguments_json: "{}".to_string(),
                        ..crate::AppendToolCallRequestedInput::default()
                    },
                )
                .await
                .expect("request should append");
            manager
                .append_event(
                    session.id,
                    SessionEventKind::ToolInvocationResultRecorded {
                        record: bcode_session_models::ToolInvocationResultRecord {
                            invocation_id: "call-1".to_string(),
                            model_output: "model fallback".to_string(),
                            is_error: false,
                            presentation: None,
                            result: Some(ToolInvocationResult::Artifact {
                                artifact: Box::new(bcode_session_models::ToolArtifact {
                                    artifact_id: "call-1-shell-run".to_string(),
                                    producer_plugin_id: "test.shell".to_string(),
                                    schema: "test.shell-artifact".to_string(),
                                    schema_version: 1,
                                    tool_call_id: Some("call-1".to_string()),
                                    title: Some("Shell run".to_string()),
                                    metadata: serde_json::json!({
                                        "mode": "terminal",
                                        "exit_code": 0,
                                        "timed_out": false,
                                        "cancelled": false,
                                        "duration_ms": null,
                                        "output_tail": "hello\n",
                                        "output_truncated": false,
                                        "output_bytes": 6,
                                        "retained_output_bytes": 6,
                                        "columns": 120,
                                        "rows": 30,
                                    }),
                                    refs: Vec::new(),
                                }),
                            }),
                            content: Vec::new(),
                        },
                    },
                )
                .await
                .expect("finish should append");
            session.id
        };

        let reopened = SessionManager::persistent(&root).expect("manager should reopen");
        let attachment = reopened
            .attach_session(session_id, ClientId::new())
            .await
            .expect("session should attach after reopen");

        assert!(attachment.history.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::ToolInvocationResultRecorded {
                record: bcode_session_models::ToolInvocationResultRecord {
                    presentation: None,
                    result: Some(ToolInvocationResult::Artifact { artifact }),
                    ..
                },
            } if artifact.schema == "test.shell-artifact"
                && artifact.metadata["mode"] == "terminal"
                && artifact.metadata["output_tail"] == "hello\n"
        )));
        std::fs::remove_dir_all(root).expect("temp session dir should be removed");
    }

    #[allow(clippy::too_many_lines)] // Exercises append, durable retirement, late rejection, and turn cleanup as one lifecycle.
    #[tokio::test]
    async fn active_assistant_checkpoint_hydrates_attach_and_retires_at_boundaries() {
        let manager = SessionManager::default();
        let session = manager
            .create_session(Some("test".to_owned()), test_working_directory())
            .await
            .expect("session should create");
        let publish = |revision, expected_offset, text: &str| {
            SessionLiveEventKind::AssistantTextStreamUpdated {
                output_position: None,
                turn_id: "turn-1".to_owned(),
                segment_id: "segment-0".to_owned(),
                segment_order: 0,
                update: bcode_session_models::TextStreamUpdate {
                    generation: 0,
                    first_revision: revision,
                    revision,
                    operation: bcode_session_models::TextStreamOperation::Append {
                        expected_offset,
                        text: text.to_owned(),
                    },
                },
            }
        };
        let _ = manager
            .publish_live_event(session.id, publish(1, 0, "hello "))
            .await;
        let _ = manager
            .publish_live_event(session.id, publish(2, 6, "world"))
            .await;

        let attachment = manager
            .attach_session(session.id, ClientId::new())
            .await
            .expect("session should attach");
        assert_eq!(attachment.live_checkpoints.len(), 1);
        assert!(matches!(
            &attachment.live_checkpoints[0].kind,
            SessionLiveEventKind::AssistantTextStreamUpdated {
                    output_position: None,
                update: bcode_session_models::TextStreamUpdate {
                    first_revision: 2,
                    revision: 2,
                    operation: bcode_session_models::TextStreamOperation::Checkpoint {
                        start_offset: 0,
                        text,
                        total_bytes: 11,
                        truncated: false,
                    },
                    ..
                },
                ..
            } if text == "hello world"
        ));

        manager
            .append_assistant_response_segment(
                session.id,
                "turn-1".to_owned(),
                "segment-0".to_owned(),
                0,
                "hello world".to_owned(),
            )
            .await
            .expect("durable segment should append");
        let attachment = manager
            .attach_session(session.id, ClientId::new())
            .await
            .expect("session should reattach");
        assert_eq!(
            attachment.live_checkpoints,
            [] as [bcode_session_models::SessionLiveEvent; 0]
        );

        let _ = manager
            .publish_live_event(session.id, publish(3, 11, "late"))
            .await;
        let attachment = manager
            .attach_session(session.id, ClientId::new())
            .await
            .expect("late update should not revive checkpoint");
        assert_eq!(
            attachment.live_checkpoints,
            [] as [bcode_session_models::SessionLiveEvent; 0]
        );

        manager
            .append_model_turn_finished(
                session.id,
                "turn-1".to_owned(),
                bcode_session_models::ModelTurnOutcome::Completed,
                None,
            )
            .await
            .expect("turn finish should clear tombstone");
        let _ = manager
            .publish_live_event(
                session.id,
                SessionLiveEventKind::AssistantTextStreamUpdated {
                    output_position: None,
                    turn_id: "turn-1".to_owned(),
                    segment_id: "segment-0".to_owned(),
                    segment_order: 0,
                    update: bcode_session_models::TextStreamUpdate {
                        generation: 1,
                        first_revision: 1,
                        revision: 1,
                        operation: bcode_session_models::TextStreamOperation::Append {
                            expected_offset: 0,
                            text: "new generation".to_owned(),
                        },
                    },
                },
            )
            .await;
        let attachment = manager
            .attach_session(session.id, ClientId::new())
            .await
            .expect("new generation should hydrate after turn boundary");
        assert_eq!(attachment.live_checkpoints.len(), 1);
    }

    #[tokio::test]
    async fn active_assistant_checkpoint_is_utf8_safe_and_per_key_bounded() {
        let manager = SessionManager::default();
        let session = manager
            .create_session(Some("test".to_owned()), test_working_directory())
            .await
            .expect("session should create");
        let text = "é".repeat((256 * 1024 / 2) + 10);
        let _ = manager
            .publish_live_event(
                session.id,
                SessionLiveEventKind::AssistantTextStreamUpdated {
                    output_position: None,
                    turn_id: "turn-1".to_owned(),
                    segment_id: "segment-0".to_owned(),
                    segment_order: 0,
                    update: bcode_session_models::TextStreamUpdate {
                        generation: 0,
                        first_revision: 1,
                        revision: 1,
                        operation: bcode_session_models::TextStreamOperation::Append {
                            expected_offset: 0,
                            text: text.clone(),
                        },
                    },
                },
            )
            .await;
        let attachment = manager
            .attach_session(session.id, ClientId::new())
            .await
            .expect("session should attach");
        assert!(matches!(
            &attachment.live_checkpoints[0].kind,
            SessionLiveEventKind::AssistantTextStreamUpdated {
                    output_position: None,
                update: bcode_session_models::TextStreamUpdate {
                    operation: bcode_session_models::TextStreamOperation::Checkpoint {
                        start_offset,
                        text: retained,
                        total_bytes,
                        truncated: true,
                    },
                    ..
                },
                ..
            } if *start_offset > 0
                && retained.len() <= 256 * 1024
                && *total_bytes == text.len()
        ));
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)] // Covers independent keys, attach hydration, durable retirement, terminal absorption, and turn cleanup.
    async fn active_reasoning_checkpoints_hydrate_attach_and_retire_at_boundaries() {
        let manager = SessionManager::default();
        let session = manager
            .create_session(Some("test".to_owned()), test_working_directory())
            .await
            .expect("session should create");
        let publish = |part_id: &str, generation, revision, expected_offset, text: &str| {
            SessionLiveEventKind::AssistantReasoningTextStreamUpdated {
                output_position: None,
                turn_id: "turn-1".to_owned(),
                activity_id: "activity-1".to_owned(),
                activity_order: 0,
                part_id: part_id.to_owned(),
                kind: bcode_session_models::ReasoningContentKind::Summary,
                role: bcode_session_models::ReasoningContentRole::Milestone,
                part_order: u32::from(part_id == "part-1"),
                update: bcode_session_models::TextStreamUpdate {
                    generation,
                    first_revision: revision,
                    revision,
                    operation: bcode_session_models::TextStreamOperation::Append {
                        expected_offset,
                        text: text.to_owned(),
                    },
                },
            }
        };
        let _ = manager
            .publish_live_event(session.id, publish("part-0", 0, 1, 0, "first"))
            .await;
        let _ = manager
            .publish_live_event(session.id, publish("part-1", 0, 1, 0, "second"))
            .await;
        let _ = manager
            .publish_live_event(
                session.id,
                SessionLiveEventKind::AssistantTextStreamUpdated {
                    output_position: None,
                    turn_id: "turn-1".to_owned(),
                    segment_id: "part-0".to_owned(),
                    segment_order: 0,
                    update: bcode_session_models::TextStreamUpdate {
                        generation: 0,
                        first_revision: 1,
                        revision: 1,
                        operation: bcode_session_models::TextStreamOperation::Append {
                            expected_offset: 0,
                            text: "assistant".to_owned(),
                        },
                    },
                },
            )
            .await;

        let attachment = manager
            .attach_session(session.id, ClientId::new())
            .await
            .expect("session should attach");
        assert_eq!(attachment.live_checkpoints.len(), 3);
        assert!(attachment.live_checkpoints.iter().any(|event| matches!(
            &event.kind,
            SessionLiveEventKind::AssistantReasoningTextStreamUpdated {
                    output_position: None,
                part_id,
                update: bcode_session_models::TextStreamUpdate {
                    operation: bcode_session_models::TextStreamOperation::Checkpoint {
                        text,
                        total_bytes: 5,
                        truncated: false,
                        ..
                    },
                    ..
                },
                ..
            } if part_id == "part-0" && text == "first"
        )));

        manager
            .append_assistant_reasoning_activity(
                session.id,
                "turn-1".to_owned(),
                bcode_session_models::ReasoningActivity {
                    activity_id: "activity-1".to_owned(),
                    order: 0,
                    status: bcode_session_models::ReasoningActivityStatus::Completed,
                    parts: vec![bcode_session_models::ReasoningPart {
                        part_id: "part-0".to_owned(),
                        kind: bcode_session_models::ReasoningContentKind::Summary,
                        role: bcode_session_models::ReasoningContentRole::Milestone,
                        order: 0,
                        text: "first".to_owned(),
                    }],
                    opaque: false,
                },
            )
            .await
            .expect("durable reasoning should append");
        let _ = manager
            .publish_live_event(session.id, publish("part-0", 0, 2, 5, " late"))
            .await;
        let attachment = manager
            .attach_session(session.id, ClientId::new())
            .await
            .expect("session should reattach");
        assert!(!attachment.live_checkpoints.iter().any(|event| matches!(
            &event.kind,
            SessionLiveEventKind::AssistantReasoningTextStreamUpdated { part_id, .. }
                if part_id == "part-0"
        )));
        assert!(attachment.live_checkpoints.iter().any(|event| matches!(
            &event.kind,
            SessionLiveEventKind::AssistantReasoningTextStreamUpdated { part_id, .. }
                if part_id == "part-1"
        )));

        let _ = manager
            .publish_live_event(
                session.id,
                SessionLiveEventKind::AssistantReasoningTextStreamUpdated {
                    output_position: None,
                    turn_id: "turn-1".to_owned(),
                    activity_id: "activity-1".to_owned(),
                    activity_order: 0,
                    part_id: "part-1".to_owned(),
                    kind: bcode_session_models::ReasoningContentKind::Summary,
                    role: bcode_session_models::ReasoningContentRole::Milestone,
                    part_order: 1,
                    update: bcode_session_models::TextStreamUpdate {
                        generation: 0,
                        first_revision: 2,
                        revision: 2,
                        operation: bcode_session_models::TextStreamOperation::Terminal {
                            status: bcode_session_models::TextStreamTerminalStatus::Cancelled,
                        },
                    },
                },
            )
            .await;
        let _ = manager
            .publish_live_event(session.id, publish("part-1", 0, 3, 6, " late"))
            .await;
        let attachment = manager
            .attach_session(session.id, ClientId::new())
            .await
            .expect("terminal reasoning should remain retired");
        assert_eq!(attachment.live_checkpoints.len(), 1);
        assert!(matches!(
            attachment.live_checkpoints[0].kind,
            SessionLiveEventKind::AssistantTextStreamUpdated { .. }
        ));

        manager
            .append_model_turn_finished(
                session.id,
                "turn-1".to_owned(),
                bcode_session_models::ModelTurnOutcome::Cancelled,
                None,
            )
            .await
            .expect("turn finish should clear checkpoints and tombstones");
        let _ = manager
            .publish_live_event(session.id, publish("part-0", 1, 1, 0, "new"))
            .await;
        let attachment = manager
            .attach_session(session.id, ClientId::new())
            .await
            .expect("new generation should hydrate after turn cleanup");
        assert_eq!(attachment.live_checkpoints.len(), 1);
        assert!(matches!(
            &attachment.live_checkpoints[0].kind,
            SessionLiveEventKind::AssistantReasoningTextStreamUpdated {
                    output_position: None,
                part_id,
                update: bcode_session_models::TextStreamUpdate { generation: 1, .. },
                ..
            } if part_id == "part-0"
        ));
    }

    #[tokio::test]
    async fn active_reasoning_checkpoint_is_utf8_safe_and_per_key_bounded() {
        let manager = SessionManager::default();
        let session = manager
            .create_session(Some("test".to_owned()), test_working_directory())
            .await
            .expect("session should create");
        let text = "é".repeat((256 * 1024 / 2) + 10);
        let _ = manager
            .publish_live_event(
                session.id,
                SessionLiveEventKind::AssistantReasoningTextStreamUpdated {
                    output_position: None,
                    turn_id: "turn-1".to_owned(),
                    activity_id: "activity-1".to_owned(),
                    activity_order: 0,
                    part_id: "part-0".to_owned(),
                    kind: bcode_session_models::ReasoningContentKind::Raw,
                    role: bcode_session_models::ReasoningContentRole::Detail,
                    part_order: 0,
                    update: bcode_session_models::TextStreamUpdate {
                        generation: 0,
                        first_revision: 1,
                        revision: 1,
                        operation: bcode_session_models::TextStreamOperation::Append {
                            expected_offset: 0,
                            text: text.clone(),
                        },
                    },
                },
            )
            .await;
        let attachment = manager
            .attach_session(session.id, ClientId::new())
            .await
            .expect("session should attach");
        assert!(matches!(
            &attachment.live_checkpoints[0].kind,
            SessionLiveEventKind::AssistantReasoningTextStreamUpdated {
                    output_position: None,
                update: bcode_session_models::TextStreamUpdate {
                    operation: bcode_session_models::TextStreamOperation::Checkpoint {
                        start_offset,
                        text: retained,
                        total_bytes,
                        truncated: true,
                    },
                    ..
                },
                ..
            } if *start_offset > 0
                && retained.len() <= 256 * 1024
                && retained.is_char_boundary(0)
                && *total_bytes == text.len()
        ));
    }

    #[test]
    fn live_event_broker_drops_without_receivers_and_tracks_publish_counts() {
        let broker = super::SessionLiveEventBroker::new(4);
        let session_id = SessionId::new();
        let event = SessionLiveEvent {
            session_id,
            kind: SessionLiveEventKind::AssistantTextDelta {
                turn_id: "turn-1".to_string(),
                segment_id: "segment-0".to_owned(),
                segment_order: 0,
                text: "hello".to_string(),
            },
        };

        assert_eq!(broker.publish(event.clone()), None);
        assert_eq!(broker.published.load(Ordering::Relaxed), 0);
        assert_eq!(broker.dropped_no_receivers.load(Ordering::Relaxed), 1);

        let mut receiver = broker.subscribe();
        assert_eq!(broker.publish(event.clone()), Some(event.clone()));
        assert_eq!(broker.published.load(Ordering::Relaxed), 1);
        assert_eq!(broker.dropped_no_receivers.load(Ordering::Relaxed), 1);
        assert_eq!(
            receiver.try_recv().expect("event should be available"),
            event
        );
    }

    #[test]
    fn structured_tool_result_round_trips_through_bmux_codec() {
        let event = SessionEvent {
            schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: 1,
            timestamp_ms: 1,
            session_id: bcode_session_models::SessionId::new(),
            provenance: None,
            kind: SessionEventKind::ToolInvocationResultRecorded {
                record: bcode_session_models::ToolInvocationResultRecord {
                    invocation_id: "call-image".to_owned(),
                    model_output: "image".to_owned(),
                    is_error: false,
                    content: vec![bcode_session_models::ToolResultContent::ImageRef {
                        image: bcode_session_models::ToolImageRefContent {
                            path: "/workspace/image.png".to_owned(),
                            mime_type: "image/png".to_owned(),
                            artifact_id: Some("artifact".to_owned()),
                            reference_key: Some("image".to_owned()),
                            metadata: bcode_session_models::ToolImageMetadata {
                                width: Some(640),
                                height: Some(480),
                                byte_len: Some(42),
                                source_path: Some("/workspace/image.png".to_owned()),
                            },
                        },
                    }],
                    presentation: None,
                    result: None,
                },
            },
        };

        let bytes = bmux_codec::to_vec(&event).expect("tool result should encode");
        let decoded: SessionEvent =
            bmux_codec::from_bytes(&bytes).expect("tool result should decode");
        assert_eq!(decoded, event);
    }

    #[test]
    fn trace_event_round_trips_through_bmux_codec() {
        let mut metadata = BTreeMap::new();
        metadata.insert("conversation_hash".to_string(), "abc123".to_string());
        let event = SessionEvent {
            schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: 0,
            timestamp_ms: 1,
            session_id: bcode_session_models::SessionId::new(),
            provenance: None,
            kind: SessionEventKind::TraceEvent {
                trace: Box::new(SessionTraceEvent {
                    timestamp_ms: 1,
                    turn_id: Some("turn-1".to_string()),
                    phase: SessionTracePhase::ModelRequestBuilt,
                    payload: SessionTracePayload::ModelRequestBuilt {
                        provider: "provider".to_string(),
                        model: "model".to_string(),
                        agent_id: "build".to_string(),
                        message_count: 1,
                        tool_count: 2,
                        system_prompt_chars: 3,
                        prompt_cache_mode: "auto".to_string(),
                        conversation_reuse_mode: "auto".to_string(),
                        uses_previous_provider_response: false,
                        metadata,
                        request: None,
                    },
                }),
            },
        };

        let bytes = bmux_codec::to_vec(&event).expect("trace event should encode");
        let decoded: SessionEvent =
            bmux_codec::from_bytes(&bytes).expect("trace event should decode");

        assert_eq!(decoded, event);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn session_event_kind_binary_tags_are_append_only() {
        let cases = session_event_kind_tag_cases();
        for (expected_tag, name, kind) in cases {
            assert_eq!(
                encoded_variant_tag(&kind),
                expected_tag,
                "persisted SessionEventKind tag changed for {name}; append new variants only or add compatibility decoding plus binary fixtures"
            );
        }
    }

    #[test]
    fn session_event_kind_binary_model_fingerprint_compatibility() {
        use bcode_session_models::ModelSelectionSource;

        #[derive(Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum BeforeFingerprint {
            ModelChanged {
                provider: String,
                model: String,
                selection_source: ModelSelectionSource,
                #[serde(default, skip_serializing_if = "Option::is_none")]
                external_auth_binding: Option<String>,
                #[serde(default, skip_serializing_if = "Option::is_none")]
                account_reference: Option<String>,
            },
        }

        for account in [None, Some("account".to_owned())] {
            let old = BeforeFingerprint::ModelChanged {
                provider: "provider".to_owned(),
                model: "model".to_owned(),
                selection_source: ModelSelectionSource::UserExplicit,
                external_auth_binding: None,
                account_reference: account.clone(),
            };
            let event = |execution_fingerprint| SessionEventKind::ModelChanged {
                provider: "provider".to_owned(),
                model: "model".to_owned(),
                selection_source: ModelSelectionSource::UserExplicit,
                external_auth_binding: None,
                account_reference: account.clone(),
                execution_fingerprint,
            };
            let bytes = bmux_codec::to_vec(&old).unwrap();
            assert_eq!(bmux_codec::to_vec(&event(None)).unwrap(), bytes);
            assert_eq!(
                bmux_codec::from_bytes::<SessionEventKind>(&bytes).unwrap(),
                event(None)
            );

            // Positional BMUX has no field names or lengths, so every declared field keeps
            // its position (the original model_changed tag included): a skipped `None` is
            // the positional `None` byte, and the frame round-trips.
            let positional = bmux_codec::to_positional_vec(&(
                9_u32,
                "provider",
                "model",
                ModelSelectionSource::UserExplicit,
                None::<String>,
                account.clone(),
                None::<String>,
            ))
            .unwrap();
            assert_eq!(
                bmux_codec::to_positional_vec(&event(None)).unwrap(),
                positional
            );
            assert_eq!(
                bmux_codec::from_positional_bytes::<SessionEventKind>(&positional).unwrap(),
                event(None)
            );

            // A present fingerprint must not shift into an absent binding or account.
            let checked = (event(Some("digest".to_owned())), 91_u64);
            let bytes = bmux_codec::to_vec(&checked).unwrap();
            assert_eq!(
                bmux_codec::from_bytes::<(SessionEventKind, u64)>(&bytes).unwrap(),
                checked
            );
            // BMUX stable cannot skip unknown field values. A pre-fingerprint reader
            // must reject this frame rather than report a different following value.
            assert!(bmux_codec::from_bytes::<(BeforeFingerprint, u64)>(&bytes).is_err());
        }
    }

    #[test]
    fn session_trace_phase_binary_tags_are_append_only() {
        let cases = session_trace_phase_tag_cases();
        for (expected_tag, name, phase) in cases {
            assert_eq!(
                encoded_variant_tag(&phase),
                expected_tag,
                "persisted SessionTracePhase tag changed for {name}; append new variants only or add compatibility decoding plus binary fixtures"
            );
        }
    }

    #[test]
    fn session_trace_payload_binary_tags_are_append_only() {
        let cases = session_trace_payload_tag_cases();
        for (expected_tag, name, payload) in cases {
            assert_eq!(
                encoded_variant_tag(&payload),
                expected_tag,
                "persisted SessionTracePayload tag changed for {name}; append new variants only or add compatibility decoding plus binary fixtures"
            );
        }
    }

    #[test]
    fn old_order_trace_payload_tool_events_decode_as_same_variant() {
        #[allow(dead_code)]
        #[derive(Serialize)]
        enum OldOrderSessionTracePayload {
            ModelRequestBuilt,
            ProviderRound,
            ProviderEvent,
            ToolInvocationStarted {
                tool_call_id: String,
                plugin_id: String,
                tool_name: String,
                side_effect: String,
                requires_permission: bool,
                arguments: Option<TraceBlobRef>,
            },
        }

        let old_payload = OldOrderSessionTracePayload::ToolInvocationStarted {
            tool_call_id: "call".to_string(),
            plugin_id: "plugin".to_string(),
            tool_name: "tool".to_string(),
            side_effect: "read_only".to_string(),
            requires_permission: false,
            arguments: None,
        };

        let bytes = bmux_codec::to_positional_vec(&old_payload).expect("old payload should encode");
        let decoded: SessionTracePayload =
            bmux_codec::from_positional_bytes(&bytes).expect("old payload should decode");

        assert!(matches!(
            decoded,
            SessionTracePayload::ToolInvocationStarted { tool_call_id, .. }
                if tool_call_id == "call"
        ));
    }

    // Historical serialization input, not an assertion about implementation source text.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum PreObservationTracePayload {
        ModelRequestBuilt {
            provider: String,
            model: String,
            agent_id: String,
            message_count: usize,
            tool_count: usize,
            system_prompt_chars: usize,
            prompt_cache_mode: String,
            conversation_reuse_mode: String,
            uses_previous_provider_response: bool,
            metadata: BTreeMap<String, String>,
            request: Option<TraceBlobRef>,
        },
        ProviderRound {
            provider_turn_id: Option<String>,
            provider: String,
            round: Option<u32>,
            stop_reason: Option<String>,
            duration_ms: Option<u64>,
            error: Option<String>,
        },
        ProviderEvent {
            event_type: String,
            detail: Option<String>,
        },
    }

    #[test]
    fn legacy_provider_event_json_and_bmux_bytes_preserve_baseline() {
        let old = PreObservationTracePayload::ProviderEvent {
            event_type: "request_projection".into(),
            detail: Some("legacy detail".into()),
        };
        let expected = SessionTracePayload::ProviderEvent {
            event_type: "request_projection".into(),
            detail: Some("legacy detail".into()),
        };
        let json = serde_json::to_vec(&old).unwrap();
        assert_eq!(
            serde_json::from_slice::<SessionTracePayload>(&json).unwrap(),
            expected
        );
        let named_bytes = bmux_codec::to_vec(&(old.clone(), 91_u64)).unwrap();
        let (decoded, tail): (SessionTracePayload, u64) =
            bmux_codec::from_bytes(&named_bytes).unwrap();
        assert_eq!(decoded, expected);
        assert_eq!(tail, 91);
        let positional_bytes = bmux_codec::to_positional_vec(&(old.clone(), 91_u64)).unwrap();
        let (decoded, tail): (SessionTracePayload, u64) =
            bmux_codec::from_positional_bytes(&positional_bytes)
                .expect("historical positional ProviderEvent must decode unchanged");
        assert_eq!(decoded, expected);
        assert_eq!(tail, 91);
        // Unchanged payloads remain readable by historical readers.
        assert_eq!(serde_json::to_vec(&expected).unwrap(), json);
        let (decoded, tail): (PreObservationTracePayload, u64) =
            bmux_codec::from_bytes(&bmux_codec::to_vec(&(expected.clone(), 91_u64)).unwrap())
                .unwrap();
        assert_eq!(decoded, old);
        assert_eq!(tail, 91);
        let (decoded, tail): (PreObservationTracePayload, u64) = bmux_codec::from_positional_bytes(
            &bmux_codec::to_positional_vec(&(expected, 91_u64)).unwrap(),
        )
        .unwrap();
        assert_eq!(decoded, old);
        assert_eq!(tail, 91);
    }

    #[test]
    fn reserved_observation_detail_is_bounded_typed_and_codec_neutral() {
        use bcode_session_models::{
            MAX_REQUEST_CONTEXT_OBSERVATION_DETAIL_BYTES,
            REQUEST_CONTEXT_OBSERVATION_EVENT_TYPE as EVENT,
            RequestContextObservationReference as Reference,
        };
        let reference = Reference::new(
            "round".into(),
            7,
            9,
            TraceBlobRef {
                sha256: "a".repeat(64),
                path: "opaque/blob".into(),
                content_type: "application/json".into(),
                byte_len: 123,
                redaction: bcode_session_models::TraceRedaction::None,
                completeness: bcode_session_models::TraceBlobCompleteness::Complete,
            },
        )
        .unwrap();
        let detail = reference.encode().unwrap();
        assert_eq!(Reference::parse(EVENT, &detail).unwrap(), reference);
        assert!(Reference::parse("request_projection", &detail).is_err());
        assert!(
            Reference::parse(
                EVENT,
                &" ".repeat(MAX_REQUEST_CONTEXT_OBSERVATION_DETAIL_BYTES + 1)
            )
            .is_err()
        );
        assert!(Reference::parse(EVENT, &detail[..detail.len() - 1]).is_err());
        let mut value = serde_json::to_value(&reference).unwrap();
        value["version"] = serde_json::json!(2);
        assert!(Reference::parse(EVENT, &value.to_string()).is_err());
        value["version"] = serde_json::json!(1);
        value["unexpected"] = serde_json::json!(true);
        assert!(Reference::parse(EVENT, &value.to_string()).is_err());
        let mut invalid = reference.clone();
        invalid.blob.completeness = bcode_session_models::TraceBlobCompleteness::Truncated;
        assert!(invalid.encode().is_err());
        invalid = reference;
        invalid.blob.sha256 = "x".repeat(64);
        assert!(invalid.encode().is_err());
        let old = PreObservationTracePayload::ProviderEvent {
            event_type: EVENT.into(),
            detail: Some(detail),
        };
        let bytes = bmux_codec::to_positional_vec(&(old.clone(), 91_u64)).unwrap();
        let (current, tail): (SessionTracePayload, u64) =
            bmux_codec::from_positional_bytes(&bytes).unwrap();
        assert_eq!(tail, 91);
        let (historical, tail): (PreObservationTracePayload, u64) =
            bmux_codec::from_positional_bytes(
                &bmux_codec::to_positional_vec(&(current, 91_u64)).unwrap(),
            )
            .unwrap();
        assert_eq!(historical, old);
        assert_eq!(tail, 91);
    }

    #[test]
    fn all_trace_payload_variants_round_trip_through_bmux_codec() {
        let payloads = vec![
            SessionTracePayload::ProviderRound {
                provider_turn_id: Some("provider-turn".to_string()),
                provider: "provider".to_string(),
                round: Some(1),
                stop_reason: Some("EndTurn".to_string()),
                duration_ms: Some(42),
                error: None,
            },
            SessionTracePayload::ProviderEvent {
                event_type: "text_delta".to_string(),
                detail: Some("detail".to_string()),
            },
            SessionTracePayload::ProviderStreamEvent(ProviderStreamEvent::ToolCallProgress {
                tool_call_id: "call".to_string(),
                tool_name: "tool".to_string(),
                argument_bytes: 12,
            }),
            SessionTracePayload::ToolInvocationStarted {
                tool_call_id: "call".to_string(),
                plugin_id: "plugin".to_string(),
                tool_name: "tool".to_string(),
                side_effect: "read_only".to_string(),
                requires_permission: false,
                arguments: None,
            },
            SessionTracePayload::ToolPolicyEvaluated {
                tool_call_id: "call".to_string(),
                agent_id: "build".to_string(),
                decision: "allow".to_string(),
                reason: None,
            },
            SessionTracePayload::ToolPermissionWait {
                permission_id: "perm".to_string(),
                tool_call_id: "call".to_string(),
                approved: Some(true),
                duration_ms: Some(7),
            },
            SessionTracePayload::ToolInvocationFinished {
                tool_call_id: "call".to_string(),
                duration_ms: 9,
                is_error: false,
                output_bytes: 12,
                output: None,
            },
        ];

        for payload in payloads {
            let bytes = bmux_codec::to_vec(&payload).expect("payload should encode");
            let decoded: SessionTracePayload =
                bmux_codec::from_bytes(&bytes).expect("payload should decode");
            assert_eq!(decoded, payload);
        }
    }

    #[tokio::test]
    async fn terminal_tool_result_retry_returns_original_event_without_duplicate_history() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(Some("terminal retry".to_owned()), test_working_directory())
            .await
            .expect("session should be created");
        manager
            .append_tool_call_requested(
                session.id,
                AppendToolCallRequestedInput {
                    tool_call_id: "tool-retry".to_owned(),
                    tool_name: "fixture.run".to_owned(),
                    arguments_json: "{}".to_owned(),
                    ..AppendToolCallRequestedInput::default()
                },
            )
            .await
            .expect("tool request should append");
        let record = bcode_session_models::ToolInvocationResultRecord {
            invocation_id: "tool-retry".to_owned(),
            model_output: "first durable result".to_owned(),
            is_error: false,
            presentation: None,
            result: None,
            content: Vec::new(),
        };
        let first = manager
            .append_tool_invocation_result(session.id, record)
            .await
            .expect("first result should append");
        let retry = manager
            .append_tool_invocation_result(
                session.id,
                bcode_session_models::ToolInvocationResultRecord {
                    invocation_id: "tool-retry".to_owned(),
                    model_output: "retry must not replace durable result".to_owned(),
                    is_error: true,
                    presentation: None,
                    result: None,
                    content: Vec::new(),
                },
            )
            .await
            .expect("retry should be idempotent");

        assert_eq!(retry, first);
        let history = manager
            .session_history(session.id)
            .await
            .expect("history should load");
        assert_eq!(
            history
                .iter()
                .filter(|event| matches!(
                    event.kind,
                    SessionEventKind::ToolInvocationResultRecorded { .. }
                ))
                .count(),
            1
        );
        assert!(history.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::ToolInvocationResultRecorded { record }
                if record.model_output == "first durable result" && !record.is_error
        )));

        let memory_manager = SessionManager::default();
        let memory_session = memory_manager
            .create_session(Some("memory retry".to_owned()), test_working_directory())
            .await
            .expect("memory session");
        let memory_record = bcode_session_models::ToolInvocationResultRecord {
            invocation_id: "memory-tool".to_owned(),
            model_output: "memory result".to_owned(),
            is_error: false,
            presentation: None,
            result: None,
            content: Vec::new(),
        };
        let memory_first = memory_manager
            .append_tool_invocation_result(memory_session.id, memory_record.clone())
            .await
            .expect("memory result");
        let memory_retry = memory_manager
            .append_tool_invocation_result(memory_session.id, memory_record)
            .await
            .expect("memory retry");
        assert_eq!(memory_retry, memory_first);
        assert_eq!(
            memory_manager
                .session_history(memory_session.id)
                .await
                .expect("memory history")
                .iter()
                .filter(|event| matches!(
                    event.kind,
                    SessionEventKind::ToolInvocationResultRecorded { .. }
                ))
                .count(),
            1
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn persistent_manager_restores_session_history() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(Some("test".to_string()), test_working_directory())
            .await
            .expect("session should be created");
        manager
            .append_user_message(session.id, ClientId::new(), "hello".to_string())
            .await
            .expect("message should append");
        manager
            .append_assistant_delta(session.id, "partial".to_string())
            .await
            .expect("assistant delta should append");
        manager
            .append_assistant_message(session.id, "complete".to_string())
            .await
            .expect("assistant message should append");
        manager
            .append_tool_call_requested(
                session.id,
                crate::AppendToolCallRequestedInput {
                    tool_call_id: "tool-1".to_string(),
                    tool_name: "read".to_string(),
                    arguments_json: r#"{"path":"README.md"}"#.to_string(),
                    ..crate::AppendToolCallRequestedInput::default()
                },
            )
            .await
            .expect("tool request should append");
        manager
            .append_event(
                session.id,
                SessionEventKind::ToolInvocationResultRecorded {
                    record: bcode_session_models::ToolInvocationResultRecord {
                        invocation_id: "tool-1".to_string(),
                        model_output: "ok".to_string(),
                        is_error: false,
                        presentation: None,
                        result: None,
                        content: Vec::new(),
                    },
                },
            )
            .await
            .expect("tool result should append");
        manager
            .append_model_changed(
                session.id,
                "provider".to_string(),
                "model".to_string(),
                bcode_session_models::ModelSelectionSource::UserExplicit,
            )
            .await
            .expect("model change should append");
        manager
            .append_agent_changed(session.id, "plan".to_string())
            .await
            .expect("agent change should append");
        manager
            .append_model_turn_started(session.id, "turn-1".to_string())
            .await
            .expect("turn start should append");
        manager
            .append_model_turn_finished(
                session.id,
                "turn-1".to_string(),
                bcode_session_models::ModelTurnOutcome::Completed,
                None,
            )
            .await
            .expect("turn finish should append");
        manager
            .append_model_usage(
                session.id,
                "turn-1".to_string(),
                bcode_session_models::SessionTokenUsage {
                    input_tokens: Some(10),
                    output_tokens: Some(5),
                    total_tokens: Some(15),
                    cached_input_tokens: Some(3),
                    cache_write_input_tokens: Some(4),
                    reasoning_tokens: Some(2),
                    ..bcode_session_models::SessionTokenUsage::default()
                },
            )
            .await
            .expect("model usage should append");
        manager
            .append_system_message(session.id, "system".to_string())
            .await
            .expect("system message should append");

        let restored = SessionManager::persistent(&root).expect("manager should restore");
        let sessions = restored.list_sessions(&test_working_directory()).await;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, session.id);
        assert_eq!(sessions[0].name.as_deref(), Some("test"));

        let history = restored
            .session_history(session.id)
            .await
            .expect("history should load");
        assert!(history.iter().all(|event| event.schema_version
            == bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION));
        assert!(history.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::UserMessage { text, .. } if text == "hello"
        )));
        assert!(history.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::AssistantDelta { text } if text == "partial"
        )));
        assert!(history.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::AssistantMessage { text } if text == "complete"
        )));
        assert!(history.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::ToolCallRequested { tool_call_id, tool_name, .. }
                if tool_call_id == "tool-1" && tool_name == "read"
        )));
        assert!(history.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::ToolInvocationResultRecorded { record }
                if record.invocation_id == "tool-1"
                    && record.model_output == "ok"
                    && !record.is_error
        )));
        assert!(history.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::ModelChanged { provider, model, .. }
                if provider == "provider" && model == "model"
        )));
        assert!(history.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::AgentChanged { agent_id } if agent_id == "plan"
        )));
        assert!(history.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::ModelTurnStarted { turn_id } if turn_id == "turn-1"
        )));
        assert!(history.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::ModelTurnFinished { turn_id, outcome, .. }
                if turn_id == "turn-1" && *outcome == bcode_session_models::ModelTurnOutcome::Completed
        )));
        assert!(history.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::ModelUsage { turn_id, usage }
                if turn_id == "turn-1" && usage.metered_total_tokens() == Some(15)
        )));
        assert!(history.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::SystemMessage { text } if text == "system"
        )));
        let runtime_selection = restored
            .current_runtime_selection(session.id)
            .await
            .expect("runtime selection should restore");
        assert_eq!(runtime_selection.agent_id.as_deref(), Some("plan"));
        assert_eq!(
            runtime_selection.provider_plugin_id.as_deref(),
            Some("provider")
        );
        assert_eq!(runtime_selection.model_id.as_deref(), Some("model"));

        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn future_writer_preparation_is_incompatible_without_migration() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager");
        let session = manager
            .create_session(Some("future".to_owned()), test_working_directory())
            .await
            .expect("current session");
        let db = db::SessionDb::open_existing_turso_in_root(session.id, &root)
            .await
            .expect("session DB");
        db.database()
            .update("session_storage_contract")
            .value("writer_epoch", switchy::database::DatabaseValue::Int64(99))
            .where_eq("contract_id", switchy::database::DatabaseValue::Int32(1))
            .execute(db.database())
            .await
            .expect("future writer epoch");
        drop(db);

        let snapshot = manager
            .prepare_session_open(session.id)
            .await
            .expect("classify future writer");

        assert_eq!(
            snapshot.outcome,
            Some(SessionOpenTerminalOutcome::WriterIncompatible {
                actual: Some(99),
                expected: u64::from(db::CURRENT_SESSION_STORAGE_WRITER_EPOCH),
            })
        );
        let durable_epoch = db::SessionDb::open_existing_turso_in_root(session.id, &root)
            .await
            .expect("unchanged future session DB")
            .storage_writer_epoch()
            .await
            .expect("future writer epoch after classification");
        assert_eq!(durable_epoch, 99);
        std::fs::remove_dir_all(root).expect("temp dir cleanup");
    }

    #[tokio::test]
    async fn current_session_preparation_is_immediately_ready_without_operation() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager");
        let session = manager
            .create_session(Some("current".to_owned()), test_working_directory())
            .await
            .expect("current session");

        let snapshot = manager
            .prepare_session_open(session.id)
            .await
            .expect("prepare current session");

        assert_eq!(snapshot.outcome, Some(SessionOpenTerminalOutcome::Ready));
        assert_eq!(snapshot.progress.stage, SessionMigrationStage::Complete);
        let second = manager
            .prepare_session_open(session.id)
            .await
            .expect("prepare current session again");
        assert_eq!(second.outcome, Some(SessionOpenTerminalOutcome::Ready));
        assert_eq!(second.progress.stage, SessionMigrationStage::Complete);
        std::fs::remove_dir_all(root).expect("temp dir cleanup");
    }

    #[tokio::test]
    async fn generated_migration_benchmark_store_is_contiguous_and_legacy() {
        let root = unique_temp_dir();
        let session_id =
            generate_legacy_migration_benchmark_store(&root, MigrationBenchmarkProfile::Small)
                .await;
        let db = db::SessionDb::open_existing_turso_in_root(session_id, &root)
            .await
            .expect("generated DB");
        assert_eq!(db.last_event_sequence().await.expect("tail"), Some(99));
        assert_eq!(db.storage_writer_epoch().await.expect("epoch"), 3);
        assert_eq!(db.all_events_strict().await.expect("history").len(), 100);
        drop(db);
        let maintenance =
            lease::acquire_session_maintenance_guard(&root, session_id).expect("maintenance guard");
        let write = lease::acquire_maintenance_session_write_lock(&maintenance, &root, session_id)
            .expect("write guard");
        let migrated =
            db::SessionDb::migrate_turso_in_root(session_id, &root, &maintenance, &write)
                .await
                .expect("multi-page migration");
        assert_eq!(
            migrated
                .storage_writer_epoch()
                .await
                .expect("current epoch"),
            u64::from(db::CURRENT_SESSION_STORAGE_WRITER_EPOCH)
        );
        migrated
            .validate_write_readiness()
            .await
            .expect("multi-page migration readiness");
        assert_eq!(
            migrated.all_events_strict().await.expect("history").len(),
            100
        );
        std::fs::remove_dir_all(root).expect("temp dir cleanup");
    }

    #[tokio::test]
    async fn migration_pages_more_than_one_thousand_events_without_gaps_or_duplicates() {
        let root = unique_temp_dir();
        let session_id =
            generate_legacy_migration_benchmark_store(&root, MigrationBenchmarkProfile::Medium)
                .await;
        let maintenance =
            lease::acquire_session_maintenance_guard(&root, session_id).expect("maintenance guard");
        let write = lease::acquire_maintenance_session_write_lock(&maintenance, &root, session_id)
            .expect("write guard");
        let migrated =
            db::SessionDb::migrate_turso_in_root(session_id, &root, &maintenance, &write)
                .await
                .expect("multi-page migration");
        assert_eq!(
            migrated.last_event_sequence().await.expect("tail"),
            Some(4_999)
        );
        assert_eq!(
            migrated.all_events_strict().await.expect("history").len(),
            5_000
        );
        migrated
            .validate_write_readiness()
            .await
            .expect("multi-page migration readiness");
        std::fs::remove_dir_all(root).expect("temp dir cleanup");
    }

    #[tokio::test]
    #[ignore = "manual release acceptance for migration progress overhead"]
    async fn benchmark_migration_progress_reporting_overhead() {
        const RUNS: usize = 5;

        async fn measure() -> (Vec<u128>, Vec<u128>) {
            let mut without_progress = Vec::with_capacity(RUNS);
            let mut with_progress = Vec::with_capacity(RUNS);
            for index in 0..RUNS * 2 {
                let report_progress = if index % 2 == 0 {
                    index % 4 == 2
                } else {
                    index % 4 == 1
                };
                let root = unique_temp_dir();
                let session_id = generate_legacy_migration_benchmark_store(
                    &root,
                    MigrationBenchmarkProfile::Small,
                )
                .await;
                let maintenance = lease::acquire_session_maintenance_guard(&root, session_id)
                    .expect("maintenance guard");
                let write =
                    lease::acquire_maintenance_session_write_lock(&maintenance, &root, session_id)
                        .expect("write guard");
                let updates = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
                let progress = report_progress.then(|| {
                    let updates = updates.clone();
                    std::sync::Arc::new(move |_| {
                        updates.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }) as db::SessionMigrationProgressCallback
                });
                let started = std::time::Instant::now();
                db::SessionDb::migrate_turso_in_root_observed(
                    session_id,
                    &root,
                    &maintenance,
                    &write,
                    MetricsRegistry::disabled(),
                    progress,
                )
                .await
                .expect("benchmark migration");
                let elapsed = started.elapsed().as_millis();
                if report_progress {
                    with_progress.push(elapsed);
                } else {
                    without_progress.push(elapsed);
                }
                if report_progress {
                    assert!(
                        updates.load(std::sync::atomic::Ordering::Relaxed) > 0,
                        "observed run must publish progress"
                    );
                }
                drop(write);
                drop(maintenance);
                std::fs::remove_dir_all(root).expect("benchmark cleanup");
            }
            without_progress.sort_unstable();
            with_progress.sort_unstable();
            (without_progress, with_progress)
        }

        let (without_progress, with_progress) = measure().await;
        let baseline_median = without_progress[RUNS / 2];
        let observed_median = with_progress[RUNS / 2];
        let budget_ms = baseline_median.saturating_mul(MIGRATION_PROGRESS_OVERHEAD_PERCENT_BUDGET)
            / 100
            + MIGRATION_PROGRESS_OVERHEAD_FIXED_BUDGET_MS;
        let overhead_ms = observed_median.saturating_sub(baseline_median);
        eprintln!(
            "migration_progress_overhead without_ms={without_progress:?} with_ms={with_progress:?} baseline_median_ms={baseline_median} observed_median_ms={observed_median} overhead_ms={overhead_ms} budget_ms={budget_ms}"
        );
        assert!(
            overhead_ms <= budget_ms,
            "progress overhead {overhead_ms} ms exceeds budget {budget_ms} ms"
        );
    }

    #[tokio::test]
    #[ignore = "manual release acceptance for current-session preparation latency"]
    async fn benchmark_current_session_preparation_latency() {
        const RUNS: usize = 100;

        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager");
        let session = manager
            .create_session(Some("current latency".to_owned()), test_working_directory())
            .await
            .expect("current session");
        let mut durations = Vec::with_capacity(RUNS);
        for _ in 0..RUNS {
            let started = std::time::Instant::now();
            let snapshot = manager
                .prepare_session_open(session.id)
                .await
                .expect("prepare current session");
            durations.push(started.elapsed().as_micros());
            assert_eq!(snapshot.outcome, Some(SessionOpenTerminalOutcome::Ready));
        }
        durations.sort_unstable();
        let median_us = durations[RUNS / 2];
        let p95_us = durations[RUNS * 95 / 100];
        let max_us = durations[RUNS - 1];
        eprintln!(
            "current_session_prepare_latency runs={RUNS} median_us={median_us} p95_us={p95_us} max_us={max_us} budget_p95_ms={CURRENT_SESSION_PREPARE_P95_BUDGET_MS}"
        );
        assert!(
            p95_us <= CURRENT_SESSION_PREPARE_P95_BUDGET_MS * 1_000,
            "current-session preparation p95 {p95_us} us exceeds budget"
        );
        std::fs::remove_dir_all(root).expect("benchmark cleanup");
    }

    #[tokio::test]
    #[ignore = "manual release acceptance for session investigation read baselines"]
    async fn benchmark_session_investigation_reads_across_store_sizes() {
        use std::time::Instant;

        for profile in [
            MigrationBenchmarkProfile::Small,
            MigrationBenchmarkProfile::Medium,
            MigrationBenchmarkProfile::Large,
        ] {
            let root = unique_temp_dir();
            let session_id = generate_current_migration_benchmark_store(&root, profile).await;
            let manager = SessionManager::persistent(&root).expect("benchmark manager");

            let list_started = Instant::now();
            let _ = manager.list_sessions(&test_working_directory()).await;
            let list_us = list_started.elapsed().as_micros();

            let page_started = Instant::now();
            let page = manager
                .session_history_page(
                    session_id,
                    SessionHistoryQuery {
                        cursor: None,
                        limit: 100,
                        direction: bcode_session_models::SessionHistoryDirection::Backward,
                    },
                )
                .await
                .expect("bounded benchmark page");
            let page_us = page_started.elapsed().as_micros();

            let export_started = Instant::now();
            let history = manager
                .session_history(session_id)
                .await
                .expect("complete benchmark history");
            let export_us = export_started.elapsed().as_micros();
            let export_bytes = history.iter().fold(0usize, |bytes, event| {
                bytes.saturating_add(
                    serde_json::to_vec(event)
                        .expect("encode benchmark event")
                        .len(),
                )
            });

            let search_started = Instant::now();
            let export_path = root.join("selected-session-export.jsonl");
            let mut export_file = std::fs::File::create(&export_path).expect("create export file");
            for event in &history {
                serde_json::to_writer(&mut export_file, event).expect("write export event");
                export_file.write_all(b"\n").expect("write export newline");
            }
            export_file.flush().expect("flush export file");
            let search_output = std::process::Command::new("rg")
                .args(["-F", "-c", "synthetic assistant message"])
                .arg(&export_path)
                .output()
                .expect("run selected-export search");
            assert!(search_output.status.success(), "selected-export search");
            let search_hits = String::from_utf8(search_output.stdout)
                .expect("rg count is UTF-8")
                .trim()
                .parse::<usize>()
                .expect("rg count is numeric");
            let search_us = search_started.elapsed().as_micros();

            eprintln!(
                "session_investigation_baseline profile={} events={} list_us={} page_us={} page_events={} export_us={} export_bytes={} selected_export_rg_us={} search_hits={}",
                profile.name(),
                profile.event_count(),
                list_us,
                page_us,
                page.events.len(),
                export_us,
                export_bytes,
                search_us,
                search_hits,
            );
            assert_eq!(history.len(), profile.event_count());
            assert!(page.events.len() <= 100);
            std::fs::remove_dir_all(root).expect("benchmark cleanup");
        }
    }

    #[tokio::test]
    #[ignore = "manual release acceptance for current-session preparation event-count independence"]
    async fn benchmark_current_session_preparation_is_event_count_independent() {
        const RUNS: usize = 30;

        for profile in [
            MigrationBenchmarkProfile::Small,
            MigrationBenchmarkProfile::Medium,
            MigrationBenchmarkProfile::Large,
        ] {
            let root = unique_temp_dir();
            let session_id = generate_current_migration_benchmark_store(&root, profile).await;
            let manager = SessionManager::persistent(&root).expect("manager");
            let store = manager.store.as_ref().expect("persistent store");
            let lease = manager
                .acquire_session_lease_for_load(session_id, store)
                .await
                .expect("current runtime lease");
            drop(lease);
            manager
                .load_current_session(session_id)
                .await
                .expect("install current runtime lease");
            let _current_db = db::SessionDb::open_existing_turso_in_root(session_id, &root)
                .await
                .expect("current benchmark DB");
            let mut durations = Vec::with_capacity(RUNS);
            for _ in 0..RUNS {
                let started = std::time::Instant::now();
                let snapshot = manager
                    .prepare_session_open(session_id)
                    .await
                    .expect("prepare current session");
                durations.push(started.elapsed().as_micros());
                assert_eq!(snapshot.outcome, Some(SessionOpenTerminalOutcome::Ready));
            }
            durations.sort_unstable();
            let p95_us = durations[RUNS * 95 / 100];
            assert!(
                p95_us <= CURRENT_SESSION_PREPARE_P95_BUDGET_MS * 1_000,
                "{} current-open p95 {p95_us} us exceeds {} ms gate",
                profile.name(),
                CURRENT_SESSION_PREPARE_P95_BUDGET_MS
            );
            eprintln!(
                "current_session_prepare_by_events profile={} events={} p95_us={p95_us}",
                profile.name(),
                profile.event_count()
            );
            drop(manager);
            std::fs::remove_dir_all(root).expect("benchmark cleanup");
        }
    }

    #[tokio::test]
    async fn write_readiness_uses_actor_connection_before_followup_append() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(Some("followup".to_string()), test_working_directory())
            .await
            .expect("session should be created");
        manager
            .append_user_message(session.id, ClientId::new(), "first".to_string())
            .await
            .expect("first message should append");

        manager
            .set_session_composer_draft(session.id, "draft".to_string())
            .await
            .expect("draft should persist on actor connection");
        assert_eq!(
            manager
                .session_composer_draft(session.id)
                .await
                .expect("draft should load"),
            Some("draft".to_string())
        );
        manager
            .require_write_readiness(session.id)
            .await
            .expect("followup should be ready");
        manager
            .append_user_message(session.id, ClientId::new(), "second".to_string())
            .await
            .expect("followup should append");

        let history = manager
            .session_history(session.id)
            .await
            .expect("history should load");
        assert!(history.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::UserMessage { text, .. } if text == "second"
        )));
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn cloned_handle_actor_shutdown_releases_lease_and_closes_commands() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager");
        let session = manager
            .create_session(Some("actor shutdown".to_owned()), test_working_directory())
            .await
            .expect("session");
        manager
            .set_session_composer_draft(session.id, "owned".to_owned())
            .await
            .expect("acquire actor ownership");
        let handle = manager.session_handle(session.id).await.expect("handle");
        let clone = handle.clone();
        handle.shutdown().await.expect("shutdown actor");

        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !crate::lease::active_session_owners(&root, session.id)
                .expect("owner scan")
                .is_empty()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("actor shutdown should release lease");
        assert!(
            matches!(clone.summary().await, Err(SessionError::NotFound(id)) if id == session.id)
        );
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn ownership_metrics_cover_blocked_release_reacquisition_and_release() {
        let root = unique_temp_dir();
        let metrics = MetricsRegistry::in_memory();
        let manager =
            SessionManager::persistent_with_metrics(&root, metrics.clone()).expect("manager");
        let session = manager
            .create_session(
                Some("ownership metrics".to_owned()),
                test_working_directory(),
            )
            .await
            .expect("session");
        let guard = manager
            .acquire_session_ownership(session.id, crate::SessionOwnershipKind::RuntimeWork)
            .await
            .expect("guard");
        assert!(matches!(
            manager
                .release_session_ownership(session.id)
                .await
                .expect("blocked release"),
            crate::SessionOwnershipRelease::Blocked(_)
        ));
        drop(guard);
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while manager.session_is_owned(session.id).await {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("automatic release");
        let reacquired = manager
            .acquire_session_ownership(session.id, crate::SessionOwnershipKind::QueuedCommand)
            .await
            .expect("reacquire");
        drop(reacquired);
        tokio::task::yield_now().await;

        let snapshot = metrics.snapshot();
        assert!(
            snapshot
                .counters
                .get("session.ownership.release_total")
                .is_some_and(|count| *count >= 2)
        );
        assert!(
            snapshot
                .counters
                .get("session.ownership.release_blocked_total")
                .is_some_and(|count| *count >= 1)
        );
        assert_eq!(
            snapshot.counters.get("session.ownership.reacquired_total"),
            Some(&2)
        );
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn migration_lease_adoption_releases_when_actor_is_quiescent() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(
                Some("migration adoption".to_owned()),
                test_working_directory(),
            )
            .await
            .expect("session should create");
        let lease = crate::lease::acquire_session_lease(
            &root,
            session.id,
            &SessionLeaseOwnerContext::default(),
        )
        .expect("migration-held runtime lease");

        manager
            .adopt_session_lease(session.id, lease)
            .await
            .expect("adopt migration lease");

        assert!(!manager.session_is_owned(session.id).await);
        assert_eq!(
            crate::lease::active_session_owners(&root, session.id).expect("owner scan"),
            [] as [crate::lease::SessionLeaseOwner; 0]
        );
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn migration_lease_adoption_remains_owned_for_attached_actor() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(
                Some("migration attached adoption".to_owned()),
                test_working_directory(),
            )
            .await
            .expect("session should create");
        let client_id = ClientId::new();
        manager
            .attach_session_recent(session.id, client_id, 8)
            .await
            .expect("attach");
        manager
            .release_session_database_resources(session.id)
            .await
            .expect("database release");
        let existing =
            crate::lease::active_session_owners(&root, session.id).expect("existing owners");
        assert_eq!(existing.len(), 1);
        let lease = crate::lease::acquire_session_lease(
            &root,
            session.id,
            &SessionLeaseOwnerContext::default(),
        )
        .expect("reentrant migration lease");

        manager
            .adopt_session_lease(session.id, lease)
            .await
            .expect("adopt migration lease");
        assert!(manager.session_is_owned(session.id).await);
        manager
            .detach_session(session.id, client_id)
            .await
            .expect("detach");
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while manager.session_is_owned(session.id).await {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("final detach should release adopted lease");
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn cancelled_attach_reply_rolls_back_client_and_ownership() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(
                Some("cancelled attach".to_owned()),
                test_working_directory(),
            )
            .await
            .expect("session should create");
        manager
            .cancel_attach_before_reply(session.id, ClientId::new())
            .await
            .expect("cancel attach reply");

        assert_eq!(
            manager
                .session_summary(session.id)
                .await
                .expect("summary")
                .client_count,
            0
        );
        assert!(!manager.session_is_owned(session.id).await);
        assert_eq!(
            crate::lease::active_session_owners(&root, session.id).expect("owner scan"),
            [] as [crate::lease::SessionLeaseOwner; 0]
        );
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn failed_attach_releases_newly_acquired_ownership() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(
                Some("failed attach ownership".to_owned()),
                test_working_directory(),
            )
            .await
            .expect("session should create");
        assert!(!manager.session_is_owned(session.id).await);
        std::fs::remove_file(db::session_db_path(&root, session.id))
            .expect("remove persistent database to force attach failure");

        assert!(matches!(
            manager
                .attach_session_recent(session.id, ClientId::new(), 8)
                .await
                .expect_err("attach should fail after database removal"),
            SessionError::NotFound(id) if id == session.id
        ));
        assert!(!manager.session_is_owned(session.id).await);
        assert_eq!(
            crate::lease::active_session_owners(&root, session.id).expect("owner scan"),
            [] as [crate::lease::SessionLeaseOwner; 0]
        );
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn concurrent_quiescent_release_and_guard_acquire_are_serialized() {
        let root = unique_temp_dir();
        let manager = std::sync::Arc::new(SessionManager::persistent(&root).expect("manager"));
        let session = manager
            .create_session(Some("release race".to_owned()), test_working_directory())
            .await
            .expect("session");
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(3));
        let release_manager = std::sync::Arc::clone(&manager);
        let release_barrier = std::sync::Arc::clone(&barrier);
        let release = tokio::spawn(async move {
            release_barrier.wait().await;
            release_manager.release_session_ownership(session.id).await
        });
        let acquire_manager = std::sync::Arc::clone(&manager);
        let acquire_barrier = std::sync::Arc::clone(&barrier);
        let acquire = tokio::spawn(async move {
            acquire_barrier.wait().await;
            acquire_manager
                .acquire_session_ownership(session.id, crate::SessionOwnershipKind::RuntimeWork)
                .await
        });
        barrier.wait().await;
        let release_result = release
            .await
            .expect("release task")
            .expect("release result");
        let guard = acquire.await.expect("acquire task").expect("guard");
        assert!(matches!(
            release_result,
            crate::SessionOwnershipRelease::Released | crate::SessionOwnershipRelease::Blocked(_)
        ));
        assert!(manager.session_is_owned(session.id).await);
        assert_eq!(
            manager
                .session_ownership_snapshot(session.id)
                .await
                .expect("snapshot")
                .guards
                .get(&crate::SessionOwnershipKind::RuntimeWork),
            Some(&1)
        );
        drop(guard);
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while manager.session_is_owned(session.id).await {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("guard drop should release");
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn final_detach_releases_runtime_ownership_and_next_daemon_can_acquire() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent_with_metrics_and_lease_owner(
            &root,
            MetricsRegistry::default(),
            SessionLeaseOwnerContext {
                daemon_instance_id: Some("current-test-daemon".to_string()),
                build_fingerprint: Some("current-test-build".to_string()),
                ..SessionLeaseOwnerContext::default()
            },
        )
        .expect("manager should initialize");
        let session = manager
            .create_session(Some("idle".to_string()), test_working_directory())
            .await
            .expect("session should be created");
        let client_id = ClientId::new();
        manager
            .attach_session_recent(session.id, client_id, 8)
            .await
            .expect("session should attach");

        assert!(manager.session_is_owned(session.id).await);
        assert!(
            !manager
                .release_idle_session_resources(session.id)
                .await
                .expect("attached release should be checked")
        );
        assert!(
            manager
                .detach_session(session.id, client_id)
                .await
                .expect("session should detach")
        );
        assert!(!manager.session_is_owned(session.id).await);
        assert_eq!(
            crate::lease::active_session_owners(&root, session.id).expect("owner scan"),
            [] as [crate::lease::SessionLeaseOwner; 0]
        );

        let next = SessionManager::persistent_with_metrics_and_lease_owner(
            &root,
            MetricsRegistry::default(),
            SessionLeaseOwnerContext {
                daemon_instance_id: Some("next-test-daemon".to_string()),
                build_fingerprint: Some("next-test-build".to_string()),
                ..SessionLeaseOwnerContext::default()
            },
        )
        .expect("next manager should initialize lazily");
        next.load_current_session(session.id)
            .await
            .expect("next daemon should acquire after final detach");

        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn released_session_database_is_closed_so_a_later_owner_can_open_it() {
        // Regression: ownership release used to drop its cached `SessionDb` without closing it.
        // Because `SessionDb` wraps a shared connection, an escaped clone could keep the backend
        // connection — and its process-level file locks — alive after the lease record was gone,
        // producing a lock with no owner that no recovery command could resolve.
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(
                Some("release closes db".to_string()),
                test_working_directory(),
            )
            .await
            .expect("session should create");
        let client_id = ClientId::new();
        manager
            .attach_session_recent(session.id, client_id, 8)
            .await
            .expect("attach");
        manager
            .append_event(
                session.id,
                bcode_session_models::SessionEventKind::SystemMessage {
                    text: "durable".to_string(),
                },
            )
            .await
            .expect("append durable event");
        assert!(manager.session_is_owned(session.id).await);

        assert!(
            manager
                .detach_session(session.id, client_id)
                .await
                .expect("session should detach")
        );
        assert!(!manager.session_is_owned(session.id).await);

        // The canonical database must be openable and readable immediately after release.
        let reopened = db::SessionDb::open_existing_turso_in_root(session.id, &root)
            .await
            .expect("released session database must be openable");
        assert!(
            reopened
                .last_event_sequence()
                .await
                .expect("released database must be readable")
                .is_some(),
            "canonical history must remain readable after release"
        );

        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn loading_and_probing_a_session_opens_its_database_once() {
        // Turso opens take an exclusive file lock, so every redundant open is a window in which a
        // concurrent daemon collides with this one. Loading a persistent session must reuse one
        // handle for compatibility, lease re-check, readiness, state load, the first append, and
        // health probes; only an unloaded session may open its own probe connection.
        let root = unique_temp_dir();
        let metrics = MetricsRegistry::in_memory();
        let manager = SessionManager::persistent_with_metrics_and_lease_owner(
            &root,
            metrics.clone(),
            SessionLeaseOwnerContext::default(),
        )
        .expect("manager should initialize");
        let session = manager
            .create_session(Some("single open".to_string()), test_working_directory())
            .await
            .expect("session should create");
        manager
            .release_idle_session_resources(session.id)
            .await
            .expect("release");
        // Evict the handle so the next access is a cold persistent load.
        manager.inner.lock().await.sessions.remove(&session.id);
        let opens = || count_session_db_opens(&metrics);
        let baseline_opens = opens();
        let guard = manager
            .acquire_session_ownership(session.id, crate::SessionOwnershipKind::RuntimeWork)
            .await
            .expect("ownership guard");
        manager
            .append_context_compacted(session.id, "first append after cold load".to_owned(), 0)
            .await
            .expect("append");
        assert_eq!(
            opens() - baseline_opens,
            1,
            "cold load plus first append must open the session database exactly once"
        );
        let before_health = opens();
        assert_eq!(
            manager.session_health(session.id).await,
            SessionHealth::Ready
        );
        assert_eq!(
            opens(),
            before_health,
            "health on a loaded session must reuse the actor's handle"
        );
        drop(guard);
        manager.shutdown_catalog_updates().await;
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn an_unchanged_nonresident_summary_is_read_without_reopening_its_database() {
        // Watching a parent's children reads every child's summary on each change. An idle
        // child must not cost a database open each time, and a changed one must never be stale.
        let root = unique_temp_dir();
        let metrics = MetricsRegistry::in_memory();
        let manager = SessionManager::persistent_with_metrics_and_lease_owner(
            &root,
            metrics.clone(),
            SessionLeaseOwnerContext::default(),
        )
        .expect("manager should initialize");
        let session = manager
            .create_session(Some("first".to_string()), test_working_directory())
            .await
            .expect("session should create");
        let evict = || async {
            manager
                .release_idle_session_resources(session.id)
                .await
                .expect("release");
            manager.inner.lock().await.sessions.remove(&session.id);
        };
        evict().await;
        let opens = || count_session_db_opens(&metrics);
        let first = manager
            .session_summary_non_owning(session.id)
            .await
            .expect("summary");
        assert_eq!(first.name.as_deref(), Some("first"));
        let after_first = opens();
        for _ in 0..5 {
            let again = manager
                .session_summary_non_owning(session.id)
                .await
                .expect("summary");
            assert_eq!(again, first);
        }
        assert_eq!(opens(), after_first, "unchanged files are not reopened");

        // A write changes the files: the next read sees it.
        manager
            .rename_session(session.id, Some("second".to_string()))
            .await
            .expect("rename");
        evict().await;
        let renamed = manager
            .session_summary_non_owning(session.id)
            .await
            .expect("summary");
        assert_eq!(renamed.name.as_deref(), Some("second"));
        manager.shutdown_catalog_updates().await;
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    fn count_session_db_opens(metrics: &MetricsRegistry) -> u64 {
        metrics
            .snapshot()
            .counters
            .get("session.db.open_total")
            .copied()
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn busy_session_does_not_pin_an_unrelated_idle_session_database() {
        // Bcode intentionally runs long-lived daemons that serve many sessions at once, so an
        // active session must never keep an unrelated idle session's database held. Otherwise one
        // long-running tool call would hold locks for every session the daemon ever touched.
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");

        let busy = manager
            .create_session(Some("busy".to_string()), test_working_directory())
            .await
            .expect("busy session should create");
        let idle = manager
            .create_session(Some("idle".to_string()), test_working_directory())
            .await
            .expect("idle session should create");

        let busy_client = ClientId::new();
        let idle_client = ClientId::new();
        manager
            .attach_session_recent(busy.id, busy_client, 8)
            .await
            .expect("busy attach");
        manager
            .attach_session_recent(idle.id, idle_client, 8)
            .await
            .expect("idle attach");

        // Keep the busy session genuinely owned by long-lived runtime work.
        let busy_guard = manager
            .acquire_session_ownership(busy.id, crate::SessionOwnershipKind::RuntimeWork)
            .await
            .expect("busy runtime ownership");

        // The unrelated session becomes quiescent while the busy session keeps working.
        assert!(
            manager
                .detach_session(idle.id, idle_client)
                .await
                .expect("idle session should detach")
        );

        assert!(
            !manager.session_is_owned(idle.id).await,
            "an idle session must release ownership even while another session is busy"
        );
        assert!(
            manager.session_is_owned(busy.id).await,
            "the busy session must retain its own ownership"
        );

        // The idle session's database must be immediately openable by a later owner.
        db::SessionDb::open_existing_turso_in_root(idle.id, &root)
            .await
            .expect("idle session database must be released while another session is busy");

        drop(busy_guard);
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn ownership_guard_survives_detach_until_final_clone_drops() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(Some("guarded".to_string()), test_working_directory())
            .await
            .expect("session should create");
        let client_id = ClientId::new();
        manager
            .attach_session_recent(session.id, client_id, 8)
            .await
            .expect("attach");
        let guard = manager
            .acquire_session_ownership(session.id, crate::SessionOwnershipKind::RuntimeWork)
            .await
            .expect("runtime ownership");
        let guard_clone = guard.clone();
        manager
            .detach_session(session.id, client_id)
            .await
            .expect("detach");
        assert!(manager.session_is_owned(session.id).await);
        drop(guard);
        tokio::task::yield_now().await;
        assert!(manager.session_is_owned(session.id).await);
        drop(guard_clone);
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while manager.session_is_owned(session.id).await {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("final guard drop should release ownership");
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn large_derivation_uses_bounded_pages_and_batch_scaled_transactions() {
        let root = unique_temp_dir();
        let metrics = MetricsRegistry::default();
        let manager =
            SessionManager::persistent_with_metrics(&root, metrics.clone()).expect("manager");
        let source = manager
            .create_session(Some("large source".to_owned()), test_working_directory())
            .await
            .expect("source");
        for index in 0..600 {
            manager
                .append_assistant_message(source.id, format!("event-{index}"))
                .await
                .expect("event");
        }
        let snapshot = manager
            .session_derivation_snapshot(source.id)
            .await
            .expect("snapshot");
        let request = bcode_session_models::SessionDerivationRequest {
            version: bcode_session_models::SESSION_DERIVATION_CONTRACT_VERSION,
            operation_id: bcode_session_models::SessionDerivationOperationId::new(),
            idempotency_key: "large-bounded".to_owned(),
            source: snapshot.clone(),
            source_policy: bcode_session_models::SessionDerivationSourcePolicy::ExactGeneration,
            cutoff_sequence: snapshot.latest_sequence,
            destination_working_directory: None,
            destination_name: Some("large derived".to_owned()),
            initial_draft: None,
            lineage: bcode_session_models::SessionDerivationLineage {
                producer: "bcode.test".to_owned(),
                operation_kind: "bcode.test/performance".to_owned(),
                selected_source_sequence: None,
            },
        };
        let started = std::time::Instant::now();
        assert!(matches!(
            manager.derive_session(request).await.expect("derive"),
            bcode_session_models::SessionDerivationTerminalOutcome::Succeeded { .. }
        ));
        let elapsed = started.elapsed();
        let snapshot = metrics.snapshot();
        let pages = snapshot
            .counters
            .get("session.derivation.page_total")
            .copied()
            .unwrap_or_default();
        let batches = snapshot
            .counters
            .get("session.derivation.batch_total")
            .copied()
            .unwrap_or_default();
        let copied = snapshot
            .counters
            .get("session.derivation.copied_events_total")
            .copied()
            .unwrap_or_default();
        assert_eq!(copied, 600);
        assert_eq!(pages, 3);
        assert_eq!(batches, pages);
        assert!(batches < copied);
        assert!(elapsed < std::time::Duration::from_secs(30));
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn derivation_cancellation_points_never_publish_partial_sessions() {
        use crate::derivation::{
            DerivationTestCancellationPoint, set_derivation_test_cancellation_point,
        };

        for point in [
            DerivationTestCancellationPoint::BeforeRead,
            DerivationTestCancellationPoint::AfterBatchWrite,
            DerivationTestCancellationPoint::BeforeFinalization,
            DerivationTestCancellationPoint::BeforePublication,
        ] {
            let root = unique_temp_dir();
            let manager = SessionManager::persistent(&root).expect("manager");
            let source = manager
                .create_session(Some("source".to_owned()), test_working_directory())
                .await
                .expect("source");
            manager
                .append_user_message(source.id, ClientId::new(), "prompt".to_owned())
                .await
                .expect("prompt");
            let snapshot = manager
                .session_derivation_snapshot(source.id)
                .await
                .expect("snapshot");
            let operation_id = bcode_session_models::SessionDerivationOperationId::new();
            let request = bcode_session_models::SessionDerivationRequest {
                version: bcode_session_models::SESSION_DERIVATION_CONTRACT_VERSION,
                operation_id,
                idempotency_key: format!("cancel-{operation_id}"),
                source: snapshot.clone(),
                source_policy: bcode_session_models::SessionDerivationSourcePolicy::ExactGeneration,
                cutoff_sequence: snapshot.latest_sequence,
                destination_working_directory: None,
                destination_name: Some("cancelled".to_owned()),
                initial_draft: None,
                lineage: bcode_session_models::SessionDerivationLineage {
                    producer: "bcode.test".to_owned(),
                    operation_kind: "bcode.test/cancel".to_owned(),
                    selected_source_sequence: None,
                },
            };
            set_derivation_test_cancellation_point(Some((point, operation_id)));
            assert_eq!(
                manager
                    .derive_session(request)
                    .await
                    .expect("terminal cancellation"),
                bcode_session_models::SessionDerivationTerminalOutcome::Cancelled
            );
            set_derivation_test_cancellation_point(None);
            let status = manager
                .session_derivation_status(operation_id)
                .await
                .expect("status");
            assert_eq!(
                status.outcome,
                Some(bcode_session_models::SessionDerivationTerminalOutcome::Cancelled)
            );
            assert!(
                !root
                    .join(".derivation-staging")
                    .join(operation_id.to_string())
                    .exists()
            );
            assert_eq!(
                manager.list_sessions(&test_working_directory()).await.len(),
                1
            );
            std::fs::remove_dir_all(root).expect("cleanup");
        }
    }

    #[tokio::test]
    async fn dropping_persistent_manager_releases_loaded_session_lease() {
        let root = unique_temp_dir();
        let session_id = {
            let manager = SessionManager::persistent_with_metrics_and_lease_owner(
                &root,
                MetricsRegistry::default(),
                SessionLeaseOwnerContext {
                    storage_writer_epoch: Some(7),
                    build_fingerprint: Some("first-build".to_string()),
                    ..SessionLeaseOwnerContext::default()
                },
            )
            .expect("first manager");
            let session = manager
                .create_session(Some("lease release".to_string()), test_working_directory())
                .await
                .expect("session should create");
            let _guard = manager
                .acquire_session_ownership(session.id, crate::SessionOwnershipKind::RuntimeWork)
                .await
                .expect("loaded ownership");
            assert!(manager.session_is_owned(session.id).await);
            session.id
        };

        let next = SessionManager::persistent_with_metrics_and_lease_owner(
            &root,
            MetricsRegistry::default(),
            SessionLeaseOwnerContext {
                storage_writer_epoch: Some(8),
                build_fingerprint: Some("next-build".to_string()),
                ..SessionLeaseOwnerContext::default()
            },
        )
        .expect("next manager");
        next.ensure_session_loaded(session_id)
            .await
            .expect("manager drop must release lease");
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn restored_model_context_uses_relevant_canonical_db_events_without_checkpoint() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(Some("model context".to_string()), test_working_directory())
            .await
            .expect("session should be created");
        manager
            .append_user_message(session.id, ClientId::new(), "first".to_owned())
            .await
            .expect("first message should append");

        let restored = SessionManager::persistent(&root).expect("manager should restore");
        let appended = restored
            .append_user_message(session.id, ClientId::new(), "carry on".to_owned())
            .await
            .expect("carry-on message should append");
        let user_sequence = appended
            .last()
            .expect("user event should be returned")
            .sequence;
        restored
            .append_model_turn_started(session.id, "turn-1".to_owned())
            .await
            .expect("turn start should append");

        let context = restored
            .model_context_events(session.id)
            .await
            .expect("model context should load from canonical DB events");

        assert!(context.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::UserMessage { text, .. }
                if event.sequence == user_sequence && text == "carry on"
        )));
        assert!(context.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::ModelTurnStarted { turn_id } if turn_id == "turn-1"
        )));

        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn restored_session_events_range_reads_inclusive_sequences_from_db() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(Some("range".to_string()), test_working_directory())
            .await
            .expect("session should be created");
        for index in 0..5 {
            manager
                .append_user_message(session.id, ClientId::new(), format!("message {index}"))
                .await
                .expect("message should append");
        }

        let restored = SessionManager::persistent(&root).expect("manager should restore");
        let events = restored
            .session_events_range(session.id, 2, 4, 8)
            .await
            .expect("events range should load");

        assert_eq!(events.len(), 3);
        assert_eq!(
            events
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>(),
            vec![2, 3, 4]
        );
        assert!(matches!(
            &events[0].kind,
            SessionEventKind::UserMessage { text, .. } if text == "message 1"
        ));
        assert!(matches!(
            &events[2].kind,
            SessionEventKind::UserMessage { text, .. } if text == "message 3"
        ));

        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn restored_projection_windows_page_bidirectionally_without_overlap() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(
                Some("projection pages".to_string()),
                test_working_directory(),
            )
            .await
            .expect("session should be created");
        for index in 0..6 {
            manager
                .append_user_message(session.id, ClientId::new(), format!("message {index}"))
                .await
                .expect("message should append");
        }
        let request = |anchor, direction| ProjectionWindowRequest {
            projection: SessionProjectionKind::Transcript,
            anchor,
            direction,
            target: ProjectionWindowTarget {
                min_items: Some(2),
                min_estimated_rows: None,
                min_bytes: None,
                width_columns: Some(80),
            },
            limits: ProjectionWindowLimits {
                max_items: 2,
                max_events_scanned: 8,
                max_bytes: 4096,
            },
        };

        let latest = manager
            .session_projection_window(
                session.id,
                request(
                    ProjectionWindowAnchor::Latest,
                    ProjectionWindowDirection::Backward,
                ),
            )
            .await
            .expect("latest window");
        assert_eq!(
            latest.source_range,
            Some(bcode_session_models::ProjectionSourceRange {
                start_sequence: 5,
                end_sequence: 6,
            })
        );
        assert!(latest.has_older);
        assert!(!latest.has_newer);

        let older = manager
            .session_projection_window(
                session.id,
                request(
                    ProjectionWindowAnchor::BeforeSequence(5),
                    ProjectionWindowDirection::Backward,
                ),
            )
            .await
            .expect("older window");
        assert_eq!(
            older.source_range,
            Some(bcode_session_models::ProjectionSourceRange {
                start_sequence: 3,
                end_sequence: 4,
            })
        );
        assert!(older.has_older);
        assert!(older.has_newer);

        let newer = manager
            .session_projection_window(
                session.id,
                request(
                    ProjectionWindowAnchor::AfterSequence(4),
                    ProjectionWindowDirection::Forward,
                ),
            )
            .await
            .expect("newer window");
        assert_eq!(newer.source_range, latest.source_range);
        assert!(newer.has_older);
        assert!(!newer.has_newer);

        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn restored_projection_history_pages_preserve_unselected_events() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(Some("source events".to_string()), test_working_directory())
            .await
            .expect("session should create");
        for index in 0..5 {
            manager
                .append_user_message(session.id, ClientId::new(), format!("message {index}"))
                .await
                .expect("message should append");
        }
        let restored = SessionManager::persistent(&root).expect("manager should restore");
        let request = |anchor, direction| ProjectionWindowRequest {
            projection: SessionProjectionKind::Transcript,
            anchor,
            direction,
            target: ProjectionWindowTarget {
                min_items: Some(1),
                min_estimated_rows: None,
                min_bytes: None,
                width_columns: Some(80),
            },
            limits: ProjectionWindowLimits {
                max_items: 1,
                max_events_scanned: 5,
                max_bytes: 4096,
            },
        };
        let latest = restored
            .session_projection_history_page(
                session.id,
                request(
                    ProjectionWindowAnchor::Latest,
                    ProjectionWindowDirection::Backward,
                ),
            )
            .await
            .expect("latest page");
        assert_eq!(latest.window.transcript_items.len(), 1);
        assert_eq!(latest.events.len(), 1);
        assert_eq!(
            latest
                .window
                .source_range
                .expect("latest range")
                .start_sequence,
            latest.events[0].sequence
        );
        let older = restored
            .session_projection_history_page(
                session.id,
                request(
                    ProjectionWindowAnchor::BeforeSequence(latest.events[0].sequence),
                    ProjectionWindowDirection::Backward,
                ),
            )
            .await
            .expect("older page");
        assert_eq!(older.events.len(), 1);
        assert_eq!(older.events[0].sequence + 1, latest.events[0].sequence);
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn restored_projection_pages_use_bounded_adjacent_scans() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(Some("projection gap".to_string()), test_working_directory())
            .await
            .expect("session should create");
        for index in 0..12 {
            manager
                .append_user_message(session.id, ClientId::new(), format!("message {index}"))
                .await
                .expect("message should append");
        }
        // Adjacent windows should advance their source cursor without scanning
        // more than the requested event budget in either direction.
        let restored = SessionManager::persistent(&root).expect("manager should restore");
        let request = |anchor, direction| ProjectionWindowRequest {
            projection: SessionProjectionKind::Transcript,
            anchor,
            direction,
            target: ProjectionWindowTarget {
                min_items: Some(1),
                min_estimated_rows: None,
                min_bytes: None,
                width_columns: Some(80),
            },
            limits: ProjectionWindowLimits {
                max_items: 1,
                max_events_scanned: 3,
                max_bytes: 4096,
            },
        };
        let latest = restored
            .session_projection_window(
                session.id,
                request(
                    ProjectionWindowAnchor::Latest,
                    ProjectionWindowDirection::Backward,
                ),
            )
            .await
            .expect("latest window");
        let latest_range = latest.source_range.expect("source range");
        let older = restored
            .session_projection_window(
                session.id,
                request(
                    ProjectionWindowAnchor::BeforeSequence(latest_range.start_sequence),
                    ProjectionWindowDirection::Backward,
                ),
            )
            .await
            .expect("older window");
        let older_range = older.source_range.expect("older source range");
        assert!(older.scanned_events <= 3);
        assert!(older_range.end_sequence < latest_range.start_sequence);
        let newer = restored
            .session_projection_window(
                session.id,
                request(
                    ProjectionWindowAnchor::AfterSequence(older_range.end_sequence),
                    ProjectionWindowDirection::Forward,
                ),
            )
            .await
            .expect("newer window");
        assert!(newer.scanned_events <= 3);
        assert!(
            newer
                .source_range
                .expect("newer source range")
                .start_sequence
                > older_range.end_sequence
        );
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn restored_session_events_range_respects_max_events_and_empty_ranges() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(Some("range-limit".to_string()), test_working_directory())
            .await
            .expect("session should be created");
        for index in 0..5 {
            manager
                .append_user_message(session.id, ClientId::new(), format!("message {index}"))
                .await
                .expect("message should append");
        }

        let restored = SessionManager::persistent(&root).expect("manager should restore");
        let limited = restored
            .session_events_range(session.id, 1, 5, 2)
            .await
            .expect("events range should load");
        let empty = restored
            .session_events_range(session.id, 5, 1, 8)
            .await
            .expect("empty reversed range should load");

        assert_eq!(limited.len(), 2);
        assert_eq!(
            limited
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(empty, [] as [bcode_session_models::SessionEvent; 0]);

        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn attach_session_recent_avoids_full_replay() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(Some("recent".to_string()), test_working_directory())
            .await
            .expect("session should be created");
        for index in 0..205 {
            manager
                .append_user_message(session.id, ClientId::new(), format!("message {index}"))
                .await
                .expect("message should append");
        }

        let restored = SessionManager::persistent(&root).expect("manager should restore");
        let attachment = restored
            .attach_session_recent(session.id, ClientId::new(), 1)
            .await
            .expect("recent attach should succeed");

        assert_eq!(attachment.history.len(), 1);
        assert_eq!(attachment.session.name.as_deref(), Some("recent"));
        assert!(matches!(
            &attachment.history[0].kind,
            SessionEventKind::UserMessage { text, .. } if text == "message 204"
        ));
        assert_eq!(attachment.input_history.len(), 100);
        assert!(attachment.input_history_older_before.is_some());
        assert_eq!(
            attachment
                .input_history
                .first()
                .map(|entry| entry.text.as_str()),
            Some("message 105")
        );
        assert_eq!(
            attachment
                .input_history
                .last()
                .map(|entry| entry.text.as_str()),
            Some("message 204")
        );

        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn catalog_discovers_every_migration_fixture_without_mutation() {
        let root = unique_temp_dir();
        let fixtures = [
            (
                "future-schema-v40.json",
                include_str!("../fixtures/migrations/future-schema-v40.json"),
            ),
            (
                "future-schema-v41.json",
                include_str!("../fixtures/migrations/future-schema-v41.json"),
            ),
            (
                "current-schema-v42.json",
                include_str!("../fixtures/migrations/current-schema-v42.json"),
            ),
            (
                "current-schema-v43.json",
                include_str!("../fixtures/migrations/current-schema-v43.json"),
            ),
            (
                "current-schema-v44.json",
                include_str!("../fixtures/migrations/current-schema-v44.json"),
            ),
            (
                "current-schema-v45.json",
                include_str!("../fixtures/migrations/current-schema-v45.json"),
            ),
            (
                "current-schema-v46.json",
                include_str!("../fixtures/migrations/current-schema-v46.json"),
            ),
            (
                "future-schema-v44.json",
                include_str!("../fixtures/migrations/future-schema-v44.json"),
            ),
            (
                "future-schema-v47.json",
                include_str!("../fixtures/migrations/future-schema-v47.json"),
            ),
            (
                "malformed-json-v39.json",
                include_str!("../fixtures/migrations/malformed-json-v39.json"),
            ),
            (
                "mismatched-session-id-v39.json",
                include_str!("../fixtures/migrations/mismatched-session-id-v39.json"),
            ),
            (
                "plugin-status-note-v39.json",
                include_str!("../fixtures/migrations/plugin-status-note-v39.json"),
            ),
            (
                "unknown-future-event-kind-v39.json",
                include_str!("../fixtures/migrations/unknown-future-event-kind-v39.json"),
            ),
            (
                "sequence-gap-v39.jsonl",
                include_str!("../fixtures/migrations/sequence-gap-v39.jsonl"),
            ),
        ];
        let mut expected = BTreeMap::new();

        for (fixture_name, fixture) in fixtures {
            let session_id = SessionId::new();
            let db = db::SessionDb::open_turso_in_root(session_id, &root)
                .await
                .expect("fixture session DB should initialize");
            for (line_index, payload) in fixture.lines().enumerate() {
                let parsed = serde_json::from_str::<serde_json::Value>(payload).ok();
                let sequence = parsed
                    .as_ref()
                    .and_then(|value| value["sequence"].as_u64())
                    .unwrap_or_else(|| u64::try_from(line_index).expect("line index should fit"));
                let event_type = parsed
                    .as_ref()
                    .and_then(|value| value["kind"].as_object())
                    .and_then(|kind| kind.keys().next())
                    .map_or_else(|| "malformed_fixture".to_owned(), Clone::clone);
                let schema_version = parsed
                    .as_ref()
                    .and_then(|value| value["schema_version"].as_i64())
                    .and_then(|version| i32::try_from(version).ok())
                    .unwrap_or_else(|| i32::from(CURRENT_SESSION_EVENT_SCHEMA_VERSION));
                let created_at_ms = parsed
                    .as_ref()
                    .and_then(|value| value["timestamp_ms"].as_i64())
                    .unwrap_or(0);
                db.database()
                    .insert("events")
                    .value(
                        "event_seq",
                        switchy::database::DatabaseValue::Int64(
                            i64::try_from(sequence).expect("sequence should fit"),
                        ),
                    )
                    .value("event_type", event_type)
                    .value(
                        "schema_version",
                        switchy::database::DatabaseValue::Int32(schema_version),
                    )
                    .value(
                        "created_at_ms",
                        switchy::database::DatabaseValue::Int64(created_at_ms),
                    )
                    .value("payload", payload)
                    .execute(db.database())
                    .await
                    .unwrap_or_else(|error| {
                        panic!("fixture {fixture_name} row should insert: {error}")
                    });
            }
            drop(db);
            std::thread::sleep(Duration::from_millis(20));
            expected.insert(
                session_id,
                (fixture_name, session_database_files(&root, session_id)),
            );
        }

        let catalog = SessionStore::new(&root)
            .load_catalog()
            .expect("fixture catalog should load");
        assert_eq!(catalog.len(), expected.len());
        for (session_id, (fixture_name, before)) in expected {
            let state = catalog
                .get(&session_id)
                .unwrap_or_else(|| panic!("fixture {fixture_name} should be discoverable"));
            assert_eq!(state.load_status, SessionLoadStatusKind::SummaryOnly);
            assert_eq!(
                session_database_files(&root, session_id),
                before,
                "catalog discovery must not mutate fixture {fixture_name}"
            );
        }

        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn normal_open_does_not_decode_canonical_events() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(
                Some("decode free open".to_owned()),
                test_working_directory(),
            )
            .await
            .expect("session should be created");
        manager
            .append_user_message(session.id, ClientId::new(), "canonical payload".to_owned())
            .await
            .expect("message should append");

        let db = db::SessionDb::open_existing_turso_in_root(session.id, &root)
            .await
            .expect("session DB should open");
        db.database()
            .update("events")
            .value("payload", "not valid JSON")
            .where_eq("event_seq", switchy::database::DatabaseValue::Int64(1))
            .execute(db.database())
            .await
            .expect("canonical payload should corrupt");
        drop(db);
        let handle = manager
            .inner
            .lock()
            .await
            .sessions
            .remove(&session.id)
            .expect("cached actor should exist");
        handle.shutdown().await.expect("shutdown cached actor");

        let summary = manager
            .session_summary(session.id)
            .await
            .expect("normal open must use derived state without decoding canonical events");
        assert_eq!(summary.name.as_deref(), Some("decode free open"));

        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn concurrent_same_session_appends_have_contiguous_sequences() {
        let root = unique_temp_dir();
        let manager = std::sync::Arc::new(
            SessionManager::persistent(&root).expect("manager should initialize"),
        );
        let session = manager
            .create_session(Some("concurrent".to_string()), test_working_directory())
            .await
            .expect("session should create");

        let mut tasks = Vec::new();
        for index in 0..16 {
            let manager = std::sync::Arc::clone(&manager);
            tasks.push(tokio::spawn(async move {
                manager
                    .append_event(
                        session.id,
                        SessionEventKind::SystemMessage {
                            text: format!("message {index}"),
                        },
                    )
                    .await
                    .expect("event should append")
            }));
        }

        let mut sequences = Vec::new();
        for task in tasks {
            sequences.push(task.await.expect("task should join").sequence);
        }
        sequences.sort_unstable();
        assert_eq!(sequences, (1..=16).collect::<Vec<_>>());

        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn concurrent_same_session_appends_across_managers_have_contiguous_sequences() {
        let root = unique_temp_dir();
        let creator = SessionManager::persistent(&root).expect("manager should initialize");
        let session = creator
            .create_session(Some("cross-manager".to_string()), test_working_directory())
            .await
            .expect("session should create");
        drop(creator);

        let first = std::sync::Arc::new(
            SessionManager::persistent(&root).expect("first manager should restore"),
        );
        let second = std::sync::Arc::new(
            SessionManager::persistent(&root).expect("second manager should restore"),
        );

        let mut tasks = Vec::new();
        for index in 0..16 {
            let manager = if index % 2 == 0 {
                std::sync::Arc::clone(&first)
            } else {
                std::sync::Arc::clone(&second)
            };
            tasks.push(tokio::spawn(async move {
                manager
                    .append_event(
                        session.id,
                        SessionEventKind::SystemMessage {
                            text: format!("message {index}"),
                        },
                    )
                    .await
                    .expect("event should append")
            }));
        }

        let mut sequences = Vec::new();
        for task in tasks {
            sequences.push(task.await.expect("task should join").sequence);
        }
        sequences.sort_unstable();
        assert_eq!(sequences, (1..=16).collect::<Vec<_>>());

        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn provider_snapshot_opaque_context_survives_manager_restart() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(Some("opaque restart".to_string()), test_working_directory())
            .await
            .expect("session should create");
        let snapshot = bcode_session_models::ProviderContextSnapshot {
            format_version: 7,
            request_fingerprint: Some("fingerprint".to_string()),
            request_id: Some("request".to_string()),
            provider_plugin_id: "provider".to_string(),
            model_id: "model".to_string(),
            compatibility_key: "surface".to_string(),
            auth_profile: Some("profile".to_string()),
            origin: bcode_session_models::ProviderContextSnapshotOrigin::Explicit,
            messages_json: r#"[{"opaque":"ciphertext"}]"#.to_string(),
            portable_summary: "portable fallback".to_string(),
        };
        manager
            .append_provider_context_compacted(session.id, snapshot.clone(), 0)
            .await
            .expect("snapshot should persist");
        drop(manager);

        let restored = SessionManager::persistent_lazy(&root);
        let context = restored
            .model_context_events(session.id)
            .await
            .expect("context should reload");

        assert!(context.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::ProviderContextCompacted { snapshot: actual, .. }
                if actual == &snapshot
        )));
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn catalog_status_subscription_reports_loaded() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        manager
            .create_session(Some("catalog".to_string()), test_working_directory())
            .await
            .expect("session should create");

        let restored = SessionManager::persistent_lazy(&root);
        let mut status = restored.subscribe_catalog_status();
        assert_eq!(*status.borrow(), super::CatalogLoadStatus::NotStarted);
        restored.start_catalog_load();
        loop {
            if matches!(*status.borrow(), super::CatalogLoadStatus::Loaded) {
                break;
            }
            status.changed().await.expect("status should change");
        }
        assert_eq!(
            restored
                .cached_sessions(&test_working_directory())
                .await
                .len(),
            1
        );

        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn concurrent_duplicate_turn_admission_is_atomic() {
        let manager = SessionManager::default();
        let session = manager
            .create_session(Some("idempotency".to_string()), test_working_directory())
            .await
            .expect("session should be created");
        let metadata = bcode_session_models::TurnAdmissionMetadata {
            origin: Some(bcode_session_models::TurnOrigin {
                producer: "test.producer".to_string(),
                correlation_id: None,
                display_label: None,
            }),
            idempotency_key: Some("operation-1".to_string()),
            ..bcode_session_models::TurnAdmissionMetadata::default()
        };

        let first = manager.admit_turn(
            session.id,
            ClientId::new(),
            "first".to_string(),
            metadata.clone(),
        );
        let second =
            manager.admit_turn(session.id, ClientId::new(), "second".to_string(), metadata);
        let (first, second) = tokio::join!(first, second);
        let first = first.expect("first concurrent admission");
        let second = second.expect("second concurrent admission");

        let accepted = [&first, &second]
            .into_iter()
            .filter(|admission| {
                matches!(admission, bcode_session_models::TurnAdmission::Accepted(_))
            })
            .count();
        let existing = [&first, &second]
            .into_iter()
            .filter(|admission| {
                matches!(admission, bcode_session_models::TurnAdmission::Existing(_))
            })
            .count();
        assert_eq!((accepted, existing), (1, 1));
        let first_receipt = match first {
            bcode_session_models::TurnAdmission::Accepted(receipt)
            | bcode_session_models::TurnAdmission::Existing(receipt) => receipt,
            other => panic!("unexpected admission: {other:?}"),
        };
        let second_receipt = match second {
            bcode_session_models::TurnAdmission::Accepted(receipt)
            | bcode_session_models::TurnAdmission::Existing(receipt) => receipt,
            other => panic!("unexpected admission: {other:?}"),
        };
        assert_eq!(first_receipt, second_receipt);
    }

    #[tokio::test]
    async fn idempotent_turn_admission_returns_existing_receipt_without_duplicate_event() {
        let manager = SessionManager::default();
        let session = manager
            .create_session(Some("idempotency".to_string()), test_working_directory())
            .await
            .expect("session should be created");
        let metadata = bcode_session_models::TurnAdmissionMetadata {
            activity: None,
            origin: Some(bcode_session_models::TurnOrigin {
                producer: "test.producer".to_string(),
                correlation_id: Some("run-1".to_string()),
                display_label: Some("Background pass 1".to_string()),
            }),
            priority: bcode_session_models::TurnPriority::Background,
            idempotency_key: Some("operation-1".to_string()),
            execution: bcode_session_models::TurnExecutionOptions {
                tools: bcode_session_models::TurnToolPolicy::Disabled,
                ..bcode_session_models::TurnExecutionOptions::default()
            },
            context: bcode_session_models::TurnContext::default(),
            execution_recipe: None,
        };

        let first = manager
            .admit_turn(
                session.id,
                ClientId::new(),
                "prompt".to_string(),
                metadata.clone(),
            )
            .await
            .expect("first admission should succeed");
        let duplicate = manager
            .admit_turn(
                session.id,
                ClientId::new(),
                "different text must not append".to_string(),
                metadata,
            )
            .await
            .expect("duplicate admission should succeed");

        let bcode_session_models::TurnAdmission::Accepted(receipt) = first else {
            panic!("first admission should be accepted");
        };
        assert_eq!(
            duplicate,
            bcode_session_models::TurnAdmission::Existing(receipt)
        );
        let history = manager.session_history(session.id).await.expect("history");
        assert_eq!(
            history
                .iter()
                .filter(|event| matches!(event.kind, SessionEventKind::UserMessage { .. }))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn a_chosen_agent_survives_unloading_and_a_restart_before_anything_is_sent() {
        let root = unique_temp_dir();
        let agent = async |manager: &SessionManager, session_id| {
            manager
                .current_runtime_selection(session_id)
                .await
                .expect("selection")
                .agent_id
        };
        let changes = async |manager: &SessionManager, session_id| {
            manager
                .session_history(session_id)
                .await
                .expect("history")
                .iter()
                .filter(|event| matches!(event.kind, SessionEventKind::AgentChanged { .. }))
                .count()
        };
        let manager = SessionManager::persistent(&root).expect("manager");
        let session_id = manager
            .create_session(None, test_working_directory())
            .await
            .expect("session")
            .id;
        // Nobody is attached, so every call below unloads the session again.
        manager
            .set_current_agent(session_id, "plan".to_owned())
            .await
            .expect("choose");
        assert_eq!(agent(&manager, session_id).await.as_deref(), Some("plan"));
        assert_eq!(agent(&manager, session_id).await.as_deref(), Some("plan"));
        assert_eq!(changes(&manager, session_id).await, 1);

        // While somebody is attached, choosing back and forth stores nothing.
        let client = ClientId::new();
        let attached = manager
            .attach_session(session_id, client)
            .await
            .expect("attach");
        for choice in ["build", "plan", "build", "plan"] {
            manager
                .set_current_agent(session_id, choice.to_owned())
                .await
                .expect("choose");
            assert_eq!(agent(&manager, session_id).await.as_deref(), Some(choice));
        }
        assert_eq!(changes(&manager, session_id).await, 1);
        manager
            .set_current_agent(session_id, "build".to_owned())
            .await
            .expect("choose");
        manager
            .save_current_agent(session_id)
            .await
            .expect("store for a message that does not name it");
        assert_eq!(changes(&manager, session_id).await, 2);
        drop(attached);
        drop(manager);

        let restored = SessionManager::persistent(&root).expect("restored manager");
        assert_eq!(agent(&restored, session_id).await.as_deref(), Some("build"));
    }

    #[tokio::test]
    async fn submitted_agent_survives_release_and_restart_without_change_events() {
        let root = unique_temp_dir();
        let session_id;
        {
            let manager = SessionManager::persistent(&root).expect("manager");
            session_id = manager
                .create_session(None, test_working_directory())
                .await
                .expect("session")
                .id;
            for agent in ["plan", "build", "build"] {
                let (_, events) = manager
                    .admit_turn_with_events(
                        session_id,
                        ClientId::new(),
                        "prompt".to_owned(),
                        bcode_session_models::TurnAdmissionMetadata {
                            execution: bcode_session_models::TurnExecutionOptions {
                                agent_profile: Some(agent.to_owned()),
                                ..Default::default()
                            },
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("admission");
                assert!(
                    !events
                        .iter()
                        .any(|event| matches!(event.kind, SessionEventKind::AgentChanged { .. }))
                );
                assert_eq!(
                    manager
                        .current_agent_selection(session_id)
                        .await
                        .expect("agent")
                        .as_deref(),
                    Some(agent)
                );
                manager
                    .release_idle_session_resources(session_id)
                    .await
                    .expect("release");
                assert_eq!(
                    manager
                        .current_agent_selection(session_id)
                        .await
                        .expect("restored agent")
                        .as_deref(),
                    Some(agent)
                );
            }
        }
        let restored = SessionManager::persistent(&root).expect("restored manager");
        restored
            .ensure_session_loaded(session_id)
            .await
            .expect("open restored session");
        assert_eq!(
            restored
                .current_agent_selection(session_id)
                .await
                .expect("agent after restart")
                .as_deref(),
            Some("build")
        );
    }

    #[tokio::test]
    async fn persisted_idempotent_turn_receipt_survives_manager_restart() {
        let root = unique_temp_dir();
        let session_id;
        let expected;
        let metadata = bcode_session_models::TurnAdmissionMetadata {
            origin: Some(bcode_session_models::TurnOrigin {
                producer: "test.producer".to_string(),
                correlation_id: None,
                display_label: None,
            }),
            idempotency_key: Some("operation-1".to_string()),
            ..bcode_session_models::TurnAdmissionMetadata::default()
        };
        {
            let manager = SessionManager::persistent(&root).expect("manager");
            let session = manager
                .create_session(Some("idempotency".to_string()), test_working_directory())
                .await
                .expect("session");
            session_id = session.id;
            expected = manager
                .admit_turn(
                    session_id,
                    ClientId::new(),
                    "prompt".to_string(),
                    metadata.clone(),
                )
                .await
                .expect("admission");
        }

        let restored = SessionManager::persistent(&root).expect("restored manager");
        let bcode_session_models::TurnAdmission::Accepted(expected_receipt) = &expected else {
            panic!("accepted admission");
        };
        assert_eq!(
            restored
                .turn_receipt(session_id, "test.producer", "operation-1")
                .await
                .expect("lookup"),
            Some(expected_receipt.clone())
        );
        assert_eq!(
            restored
                .turn_receipt(session_id, "test.producer", "missing")
                .await
                .expect("missing lookup"),
            None
        );
        let duplicate = restored
            .admit_turn(
                session_id,
                ClientId::new(),
                "different".to_string(),
                metadata,
            )
            .await
            .expect("duplicate");
        let bcode_session_models::TurnAdmission::Accepted(receipt) = expected else {
            panic!("first admission should be accepted");
        };
        assert_eq!(
            duplicate,
            bcode_session_models::TurnAdmission::Existing(receipt)
        );
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn generic_turn_origin_is_persisted_on_the_ordinary_user_message_path() {
        let manager = SessionManager::default();
        let session = manager
            .create_session(Some("origin".to_string()), test_working_directory())
            .await
            .expect("session should be created");
        let origin = bcode_session_models::TurnOrigin {
            producer: "test.producer".to_string(),
            correlation_id: Some("operation-1".to_string()),
            display_label: Some("Background pass 1".to_string()),
        };

        let events = manager
            .append_user_message_with_origin(
                session.id,
                ClientId::new(),
                "ordinary prompt".to_string(),
                Some(origin.clone()),
            )
            .await
            .expect("message should append");

        assert!(matches!(
            events.last().map(|event| &event.kind),
            Some(SessionEventKind::UserMessage {
                text,
                admission:
                    bcode_session_models::TurnAdmissionMetadata {
                        origin: Some(actual),
                        ..
                    },
                ..
            }) if text == "ordinary prompt" && actual == &origin
        ));
    }

    #[tokio::test]
    async fn unnamed_session_uses_first_prompt_as_title() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(None, test_working_directory())
            .await
            .expect("session should be created");

        let events = manager
            .append_user_message(
                session.id,
                ClientId::new(),
                "# Fix session selection UX\n\nPlease make this nicer".to_string(),
            )
            .await
            .expect("message should append");

        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0].kind,
            SessionEventKind::UserMessage { .. }
        ));
        let handle = manager
            .session_handle(session.id)
            .await
            .expect("session handle");
        let summary = handle.snapshot().summary;
        assert!(summary.explicit_name.is_none());
        assert_eq!(
            summary.derived_title.as_deref(),
            Some("Fix session selection UX")
        );
        let sessions = manager.list_sessions(&test_working_directory()).await;
        assert_eq!(
            sessions[0].name.as_deref(),
            Some("Fix session selection UX")
        );

        let restored = SessionManager::persistent(&root).expect("manager should restore");
        let restored_sessions = restored.list_sessions(&test_working_directory()).await;
        assert_eq!(
            restored_sessions[0].name.as_deref(),
            Some("Fix session selection UX")
        );

        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn explicit_session_name_is_not_replaced_by_first_prompt() {
        let manager = SessionManager::default();
        let session = manager
            .create_session(Some("Manual title".to_string()), test_working_directory())
            .await
            .expect("session should be created");

        let events = manager
            .append_user_message(session.id, ClientId::new(), "Different title".to_string())
            .await
            .expect("message should append");

        assert_eq!(events.len(), 1);
        let sessions = manager.list_sessions(&test_working_directory()).await;
        assert_eq!(sessions[0].name.as_deref(), Some("Manual title"));
    }

    #[tokio::test]
    async fn rename_session_restores_latest_name() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(Some("Old title".to_string()), test_working_directory())
            .await
            .expect("session should be created");

        manager
            .rename_session(session.id, Some("  New   title  ".to_string()))
            .await
            .expect("session should rename");

        let restored = SessionManager::persistent(&root).expect("manager should restore");
        let sessions = restored.list_sessions(&test_working_directory()).await;
        assert_eq!(sessions[0].name.as_deref(), Some("New title"));

        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn catalog_listing_remains_lease_free_with_an_incompatible_live_owner() {
        let root = unique_temp_dir();
        let writer = SessionManager::persistent_with_metrics_and_lease_owner(
            &root,
            MetricsRegistry::default(),
            SessionLeaseOwnerContext {
                storage_writer_epoch: Some(lease::CURRENT_SESSION_STORAGE_WRITER_EPOCH),
                build_fingerprint: Some("current-writer".to_owned()),
                ..SessionLeaseOwnerContext::default()
            },
        )
        .expect("writer manager should initialize");
        let session = writer
            .create_session(Some("catalog-only".to_owned()), test_working_directory())
            .await
            .expect("session should create");
        let _writer_guard = writer
            .acquire_session_ownership(session.id, crate::SessionOwnershipKind::RuntimeWork)
            .await
            .expect("writer ownership");
        assert_eq!(
            lease::active_session_owners(&root, session.id)
                .expect("owners should be readable")
                .len(),
            1,
            "the loaded writer should hold exactly one session lease"
        );

        let passive_reader = SessionManager::persistent_with_metrics_and_lease_owner(
            &root,
            MetricsRegistry::default(),
            SessionLeaseOwnerContext {
                storage_writer_epoch: Some(lease::CURRENT_SESSION_STORAGE_WRITER_EPOCH - 1),
                build_fingerprint: Some("incompatible-passive-reader".to_owned()),
                ..SessionLeaseOwnerContext::default()
            },
        )
        .expect("catalog loading must not acquire a session lease");
        assert!(
            passive_reader
                .all_session_summaries()
                .await
                .iter()
                .any(|summary| summary.id == session.id),
            "passive catalog listing should discover the owned session"
        );
        assert_eq!(
            lease::active_session_owners(&root, session.id)
                .expect("owners should remain readable")
                .len(),
            1,
            "passive discovery must not create an owner record"
        );

        drop(passive_reader);
        drop(writer);
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn canonical_database_remains_visible_without_manifest_or_catalog() {
        let root = unique_temp_dir();
        let session_id = {
            let manager = SessionManager::persistent_with_metrics_and_lease_owner(
                &root,
                MetricsRegistry::default(),
                SessionLeaseOwnerContext {
                    build_fingerprint: Some("discovery-build".to_owned()),
                    ..SessionLeaseOwnerContext::default()
                },
            )
            .expect("manager should initialize");
            let session = manager
                .create_session(Some("canonical".to_owned()), test_working_directory())
                .await
                .expect("session");
            manager.flush_catalog_updates().await;
            manager.shutdown_catalog_updates().await;
            session.id
        };
        std::fs::remove_file(db::session_dir_path(&root, session_id).join("manifest.json"))
            .expect("remove manifest");
        std::fs::remove_file(db::global_catalog_db_path(&root)).expect("remove catalog");

        let restored = SessionManager::persistent(&root).expect("manager should restore");
        assert!(
            restored
                .all_session_summaries()
                .await
                .iter()
                .any(|session| session.id == session_id),
            "canonical session directory must not be hidden by missing caches"
        );
        restored
            .require_write_readiness(session_id)
            .await
            .expect("canonical database should load");
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn session_origin_survives_restart_and_cache_loss_without_backfill() {
        let root = unique_temp_dir();
        let origin = bcode_session_models::SessionOrigin::new("bdata")
            .with_display_name("bdata")
            .with_context("connection", "prod-replica");
        let session_id = {
            let manager = SessionManager::persistent(&root).expect("manager should initialize");
            let session = manager
                .create_session_with_origin(
                    Some("app session".to_owned()),
                    test_working_directory(),
                    Some(origin.clone()),
                )
                .await
                .expect("session");
            assert_eq!(session.origin.as_ref(), Some(&origin));
            manager.flush_catalog_updates().await;
            manager.shutdown_catalog_updates().await;
            session.id
        };

        let restarted = SessionManager::persistent(&root).expect("manager should restore");
        let listed = restarted
            .all_session_summaries()
            .await
            .into_iter()
            .find(|session| session.id == session_id)
            .expect("listed after restart");
        assert_eq!(listed.origin.as_ref(), Some(&origin));
        restarted.flush_catalog_updates().await;
        restarted.shutdown_catalog_updates().await;
        drop(restarted);

        std::fs::remove_file(db::session_dir_path(&root, session_id).join("manifest.json"))
            .expect("remove manifest");
        std::fs::remove_file(db::global_catalog_db_path(&root)).expect("remove catalog");
        let restored = SessionManager::persistent(&root).expect("manager should restore");
        let listed = restored
            .all_session_summaries()
            .await
            .into_iter()
            .find(|session| session.id == session_id)
            .expect("missing caches must not hide the session");
        assert_eq!(
            listed.origin, None,
            "listing never replays to recover origin"
        );
        restored
            .append_user_message(session_id, ClientId::new(), "continue".to_owned())
            .await
            .expect("canonical database should load for writing");
        let loaded = restored
            .session_summary(session_id)
            .await
            .expect("loaded summary");
        assert_eq!(
            loaded.origin.as_ref(),
            Some(&origin),
            "opening reads origin from the creation event"
        );
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn app_session_is_fenced_while_owned_and_resumed_by_the_next_runtime() {
        let root = unique_temp_dir();
        let runtime = |id: &str| {
            SessionManager::persistent_with_metrics_and_lease_owner(
                &root,
                MetricsRegistry::default(),
                SessionLeaseOwnerContext {
                    daemon_instance_id: Some(id.to_owned()),
                    build_fingerprint: Some(format!("{id}-build")),
                    ..SessionLeaseOwnerContext::default()
                },
            )
            .expect("runtime initializes")
        };
        let origin = bcode_session_models::SessionOrigin::new("bdata");
        let creator = runtime("embedding-app");
        let session = creator
            .create_session_with_origin(None, test_working_directory(), Some(origin.clone()))
            .await
            .expect("session");
        let client_id = ClientId::new();
        creator
            .attach_session_recent(session.id, client_id, 8)
            .await
            .expect("attach");

        let other = runtime("installed-daemon");
        assert!(
            other.load_current_session(session.id).await.is_err(),
            "a second writer is fenced while the first owns the session"
        );
        creator
            .detach_session(session.id, client_id)
            .await
            .expect("detach");
        creator.flush_catalog_updates().await;
        creator.shutdown_catalog_updates().await;

        let next = runtime("installed-daemon-restarted");
        next.load_current_session(session.id)
            .await
            .expect("the next runtime takes over");
        next.append_user_message(session.id, ClientId::new(), "continue".to_owned())
            .await
            .expect("resume writing");
        let resumed = next.session_summary(session.id).await.expect("summary");
        assert_eq!(resumed.origin.as_ref(), Some(&origin));
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn invalid_session_origin_is_rejected_before_anything_is_persisted() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let error = manager
            .create_session_with_origin(
                None,
                test_working_directory(),
                Some(bcode_session_models::SessionOrigin::new("Not Valid")),
            )
            .await
            .expect_err("invalid origin");
        assert!(matches!(error, SessionError::InvalidOrigin(_)), "{error}");
        assert_eq!(manager.all_session_summaries().await.len(), 0);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn background_origin_sessions_are_hidden_from_pickers_but_open_directly() {
        let manager = SessionManager::default();
        let session = manager
            .create_session_with_origin(
                None,
                test_working_directory(),
                Some(
                    bcode_session_models::SessionOrigin::new("bdata")
                        .with_visibility(SessionVisibility::Background),
                ),
            )
            .await
            .expect("session");
        assert!(!session.is_picker_visible());
        let opened = manager
            .session_summary(session.id)
            .await
            .expect("background origin session opens directly");
        assert_eq!(opened.id, session.id);
        assert!(!opened.is_picker_visible());
    }

    #[tokio::test]
    async fn unreadable_manifest_and_catalog_cache_do_not_hide_canonical_database() {
        let root = unique_temp_dir();
        let session_id = {
            let manager = SessionManager::persistent_with_metrics_and_lease_owner(
                &root,
                MetricsRegistry::default(),
                SessionLeaseOwnerContext {
                    build_fingerprint: Some("corrupt-cache".to_owned()),
                    ..SessionLeaseOwnerContext::default()
                },
            )
            .expect("manager should initialize");
            manager
                .create_session(Some("canonical".to_owned()), test_working_directory())
                .await
                .expect("session")
                .id
        };
        std::fs::write(
            db::session_dir_path(&root, session_id).join("manifest.json"),
            b"not valid JSON",
        )
        .expect("corrupt manifest");
        let catalog = db::global_catalog_db_path(&root);
        std::fs::write(&catalog, b"not a database").expect("corrupt catalog");

        let restored = SessionManager::persistent_with_metrics_and_lease_owner(
            &root,
            MetricsRegistry::default(),
            SessionLeaseOwnerContext {
                build_fingerprint: Some("corrupt-cache".to_owned()),
                ..SessionLeaseOwnerContext::default()
            },
        )
        .expect("derived catalog damage must not fail discovery");
        let entry = restored
            .all_session_catalog_entries()
            .await
            .into_iter()
            .find(|entry| entry.summary.id == session_id)
            .expect("canonical session should remain visible");
        assert_eq!(entry.load_status, SessionCatalogLoadStatus::SummaryOnly);
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn bounded_manifest_lists_known_legacy_format_without_opening_session_database() {
        let root = unique_temp_dir();
        let session_id = SessionId::new();
        let session_dir = db::session_dir_path(&root, session_id);
        std::fs::create_dir_all(&session_dir).expect("session dir");
        std::fs::write(
            session_dir.join("manifest.json"),
            serde_json::json!({
                "schema_version": 1,
                "summary": {
                    "id": session_id,
                    "name": "legacy session",
                    "explicit_name": "legacy session",
                    "derived_title": null,
                    "title_source": "explicit",
                    "client_count": 0,
                    "created_at_ms": 1,
                    "updated_at_ms": 2,
                    "working_directory": root,
                    "import": null,
                    "fork": null
                }
            })
            .to_string(),
        )
        .expect("old manifest");
        let legacy_db_path = db::session_db_path(&root, session_id);
        std::fs::write(&legacy_db_path, b"not a database").expect("database sentinel");
        let current_session_id = SessionId::new();
        let current_session_dir = db::session_dir_path(&root, current_session_id);
        std::fs::create_dir_all(&current_session_dir).expect("current session dir");
        std::fs::write(
            current_session_dir.join("manifest.json"),
            serde_json::json!({
                "schema_version": SESSION_MANIFEST_SCHEMA_VERSION,
                "session_format": {
                    "family": SESSION_FORMAT_FAMILY,
                    "epoch": CURRENT_SESSION_FORMAT_EPOCH
                },
                "summary": {
                    "id": current_session_id,
                    "name": "current session",
                    "explicit_name": "current session",
                    "derived_title": null,
                    "title_source": "explicit",
                    "client_count": 0,
                    "created_at_ms": 3,
                    "updated_at_ms": 4,
                    "working_directory": root,
                    "import": null,
                    "fork": null
                }
            })
            .to_string(),
        )
        .expect("current manifest");
        let current_db_path = db::session_db_path(&root, current_session_id);
        std::fs::write(&current_db_path, b"also not a database").expect("database sentinel");
        let store = SessionStore::new(&root);
        let summary = store
            .load_session_manifest(session_id)
            .expect("known legacy manifest should load")
            .expect("manifest summary");
        assert_eq!(summary.id, session_id);
        assert_eq!(summary.display_title(), "legacy session");
        let catalog = store.load_catalog().expect("bounded catalog load");
        assert_eq!(catalog.len(), 2);
        assert!(catalog.contains_key(&session_id));
        assert!(catalog.contains_key(&current_session_id));

        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        manager
            .wait_catalog_loaded()
            .await
            .expect("catalog should load");
        let sessions = manager.list_sessions(&root).await;
        assert_eq!(sessions.len(), 2);
        assert!(sessions.iter().any(|summary| summary.id == session_id));
        assert!(
            sessions
                .iter()
                .any(|summary| summary.id == current_session_id)
        );
        let entries = manager.all_session_catalog_entries().await;
        assert!(
            entries
                .iter()
                .all(|entry| matches!(entry.load_status, SessionCatalogLoadStatus::SummaryOnly))
        );
        assert_eq!(
            std::fs::read(&legacy_db_path).expect("legacy database sentinel"),
            b"not a database",
            "passive listing must not open or mutate the legacy database"
        );
        assert_eq!(
            std::fs::read(&current_db_path).expect("current database sentinel"),
            b"also not a database",
            "passive listing must not open or mutate the current database"
        );
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[test]
    fn bounded_manifest_rejects_unknown_and_inconsistent_metadata() {
        let root = unique_temp_dir();
        let future_session_id = SessionId::new();
        let future_session_dir = db::session_dir_path(&root, future_session_id);
        std::fs::create_dir_all(&future_session_dir).expect("future session dir");
        std::fs::write(
            future_session_dir.join("manifest.json"),
            serde_json::json!({
                "schema_version": SESSION_MANIFEST_SCHEMA_VERSION + 1,
                "summary": { "id": future_session_id }
            })
            .to_string(),
        )
        .expect("future manifest");
        let future_db_path = db::session_db_path(&root, future_session_id);
        std::fs::write(&future_db_path, b"future database sentinel").expect("database sentinel");

        let mismatched_session_id = SessionId::new();
        let mismatched_session_dir = db::session_dir_path(&root, mismatched_session_id);
        std::fs::create_dir_all(&mismatched_session_dir).expect("mismatched session dir");
        std::fs::write(
            mismatched_session_dir.join("manifest.json"),
            serde_json::json!({
                "schema_version": 1,
                "summary": {
                    "id": SessionId::new(),
                    "name": null,
                    "client_count": 0,
                    "created_at_ms": 0,
                    "updated_at_ms": 0,
                    "working_directory": root
                }
            })
            .to_string(),
        )
        .expect("mismatched manifest");
        let mismatched_db_path = db::session_db_path(&root, mismatched_session_id);
        std::fs::write(&mismatched_db_path, b"mismatched database sentinel")
            .expect("database sentinel");

        let store = SessionStore::new(&root);
        assert!(
            store
                .load_session_manifest(future_session_id)
                .expect_err("future manifest should fail closed")
                .to_string()
                .contains("unsupported session manifest schema version")
        );
        assert!(
            store
                .load_session_manifest(mismatched_session_id)
                .expect_err("mismatched manifest should fail closed")
                .to_string()
                .contains("session manifest id mismatch")
        );
        let catalog = store.load_catalog().expect("bounded catalog load");
        assert_eq!(catalog.len(), 2);
        for session_id in [future_session_id, mismatched_session_id] {
            let state = catalog
                .get(&session_id)
                .expect("canonical fallback should remain visible");
            assert_eq!(state.load_status, SessionLoadStatusKind::SummaryOnly);
            assert_eq!(state.summary.id, session_id);
            assert_eq!(state.summary.name, None);
        }
        assert_eq!(
            std::fs::read(&future_db_path).expect("future database sentinel"),
            b"future database sentinel"
        );
        assert_eq!(
            std::fs::read(&mismatched_db_path).expect("mismatched database sentinel"),
            b"mismatched database sentinel"
        );
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn persistent_sessions_write_manifest_and_canonical_catalog() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent_with_metrics_and_lease_owner(
            &root,
            MetricsRegistry::default(),
            SessionLeaseOwnerContext {
                build_fingerprint: Some("test-build".to_string()),
                ..SessionLeaseOwnerContext::default()
            },
        )
        .expect("manager should initialize");
        let session = manager
            .create_session(Some("manifested".to_string()), test_working_directory())
            .await
            .expect("session should create");
        manager.flush_catalog_updates().await;

        let manifest_path = root.join(session.id.to_string()).join("manifest.json");
        assert!(manifest_path.exists());
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&manifest_path).expect("manifest should read"))
                .expect("manifest should decode");
        assert_eq!(manifest["schema_version"], SESSION_MANIFEST_SCHEMA_VERSION);
        assert_eq!(manifest["session_format"]["family"], SESSION_FORMAT_FAMILY);
        assert_eq!(
            manifest["session_format"]["epoch"],
            CURRENT_SESSION_FORMAT_EPOCH
        );
        assert!(
            db::global_catalog_db_path(&root).exists(),
            "all current writers should use the canonical global catalog"
        );
        manager.shutdown_catalog_updates().await;

        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn manifest_rewrites_coalesce_activity_only_appends_and_converge_on_release() {
        let root = unique_temp_dir();
        let metrics = MetricsRegistry::in_memory();
        let manager = SessionManager::persistent_with_metrics_and_lease_owner(
            &root,
            metrics.clone(),
            SessionLeaseOwnerContext::default(),
        )
        .expect("manager should initialize");
        let session = manager
            .create_session(Some("coalesced".to_string()), test_working_directory())
            .await
            .expect("session should create");
        let manifest_path = root.join(session.id.to_string()).join("manifest.json");
        let read_manifest = || -> SessionSummary {
            let value: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&manifest_path).expect("manifest reads"))
                    .expect("manifest decodes");
            serde_json::from_value(value["summary"].clone()).expect("summary decodes")
        };
        let writes = || {
            metrics
                .snapshot()
                .counters
                .get("session.manifest.write_total")
                .copied()
                .unwrap_or_default()
        };
        let skipped = || {
            metrics
                .snapshot()
                .counters
                .get("session.manifest.write_skipped_total")
                .copied()
                .unwrap_or_default()
        };

        // A display-field change (title) rewrites the manifest immediately.
        let writes_before_rename = writes();
        manager
            .rename_session(session.id, Some("renamed".to_string()))
            .await
            .expect("rename");
        assert_eq!(writes(), writes_before_rename + 1);
        assert_eq!(read_manifest().name.as_deref(), Some("renamed"));

        // Activity-only appends within the refresh interval are coalesced while the session is
        // owned (as during a turn); the manifest keeps the last written activity time rather than
        // costing a file rewrite per event.
        let guard = manager
            .acquire_session_ownership(session.id, crate::SessionOwnershipKind::RuntimeWork)
            .await
            .expect("ownership guard");
        let writes_before_activity = writes();
        let skipped_before_activity = skipped();
        let manifest_activity_before = read_manifest().updated_at_ms;
        for index in 0..8_u64 {
            manager
                .append_context_compacted(session.id, format!("summary {index}"), 0)
                .await
                .expect("append");
        }
        assert_eq!(
            writes(),
            writes_before_activity,
            "activity ticks must not rewrite"
        );
        assert_eq!(skipped(), skipped_before_activity + 8);
        assert_eq!(read_manifest().updated_at_ms, manifest_activity_before);

        // Releasing the idle database converges the display cache on the final summary.
        let latest = manager
            .session_summary(session.id)
            .await
            .expect("summary")
            .updated_at_ms;
        assert!(latest > manifest_activity_before);
        drop(guard);
        // Guard drop notifies the actor asynchronously; wait for ownership to clear before
        // asking for release so the release is not reported as blocked by the stale guard.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while manager.session_is_owned(session.id).await {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("guard drop should release ownership");
        manager
            .release_idle_session_resources(session.id)
            .await
            .expect("release");
        assert_eq!(read_manifest().updated_at_ms, latest);
        assert_eq!(writes(), writes_before_activity + 1);

        manager.shutdown_catalog_updates().await;
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn normal_catalog_read_does_not_initialize_missing_schema() {
        let root = unique_temp_dir();
        std::fs::create_dir_all(&root).expect("root creates");
        let raw = switchy::database_connection::builder()
            .turso()
            .with_path(db::global_catalog_db_path(&root))
            .build()
            .await
            .expect("empty catalog creates");
        raw.close().await.expect("empty catalog closes");

        let before = std::fs::read(db::global_catalog_db_path(&root)).expect("catalog reads");
        assert!(
            db::GlobalSessionDb::open_existing_turso_in_root(&root)
                .await
                .is_err()
        );
        let after = std::fs::read(db::global_catalog_db_path(&root)).expect("catalog reads");
        assert_eq!(after, before, "normal read must not create catalog schema");
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn stale_catalog_row_without_canonical_directory_is_not_restored() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(
                Some("deleted catalog row".to_owned()),
                test_working_directory(),
            )
            .await
            .expect("session creates");
        manager.flush_catalog_updates().await;
        manager.shutdown_catalog_updates().await;
        std::fs::remove_dir_all(db::session_dir_path(&root, session.id))
            .expect("canonical directory removes");

        let restored = SessionManager::persistent(&root).expect("manager restores");
        assert!(
            restored
                .cached_sessions(&test_working_directory())
                .await
                .iter()
                .all(|summary| summary.id != session.id)
        );
        restored.shutdown_catalog_updates().await;
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn catalog_load_uses_global_catalog_without_opening_session_db() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(Some("global catalog".to_string()), test_working_directory())
            .await
            .expect("session should create");
        // Catalog writes are asynchronous. Persist the derived row before hiding
        // canonical storage so the test exercises catalog reads, not queue teardown.
        manager.flush_catalog_updates().await;
        manager.shutdown_catalog_updates().await;
        drop(manager);
        let session_db = db::session_db_path(&root, session.id);
        let hidden_db = session_db.with_extension("db.hidden");
        std::fs::rename(&session_db, &hidden_db).expect("hide session db");

        let restored = SessionManager::persistent_lazy(&root);
        restored.start_catalog_load();
        let mut status = restored.subscribe_catalog_status();
        loop {
            if matches!(*status.borrow(), super::CatalogLoadStatus::Loaded) {
                break;
            }
            status.changed().await.expect("status should change");
        }
        let sessions = restored.cached_sessions(&test_working_directory()).await;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, session.id);
        assert_eq!(sessions[0].name.as_deref(), Some("global catalog"));

        std::fs::rename(hidden_db, session_db).expect("restore session db");
        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn list_sessions_orders_by_latest_activity() {
        let manager = SessionManager::default();
        let older = manager
            .create_session(Some("older".to_string()), test_working_directory())
            .await
            .expect("older session should create");
        let newer = manager
            .create_session(Some("newer".to_string()), test_working_directory())
            .await
            .expect("newer session should create");

        let sessions = manager.list_sessions(&test_working_directory()).await;
        assert_eq!(sessions[0].id, newer.id);
        assert_eq!(sessions[1].id, older.id);

        manager
            .append_user_message(older.id, ClientId::new(), "wake older".to_string())
            .await
            .expect("message should append");

        let sessions = manager.list_sessions(&test_working_directory()).await;
        assert_eq!(sessions[0].id, older.id);
        assert_eq!(sessions[1].id, newer.id);
    }

    #[tokio::test]
    async fn restored_sessions_order_by_index_activity() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let older = manager
            .create_session(Some("older".to_string()), test_working_directory())
            .await
            .expect("older session should create");
        let newer = manager
            .create_session(Some("newer".to_string()), test_working_directory())
            .await
            .expect("newer session should create");

        manager
            .append_user_message(older.id, ClientId::new(), "wake older".to_string())
            .await
            .expect("message should append");

        let restored = SessionManager::persistent(&root).expect("manager should restore");
        let sessions = restored.list_sessions(&test_working_directory()).await;
        assert_eq!(sessions[0].id, older.id);
        assert_eq!(sessions[1].id, newer.id);
        assert!(sessions[0].updated_at_ms >= sessions[0].created_at_ms);

        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn delete_session_removes_persisted_history() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(Some("Delete me".to_string()), test_working_directory())
            .await
            .expect("session should be created");

        manager
            .delete_session(session.id)
            .await
            .expect("session should delete");

        assert_eq!(
            manager.list_sessions(&test_working_directory()).await,
            [] as [bcode_session_models::SessionSummary; 0]
        );
        let restored = SessionManager::persistent(&root).expect("manager should restore");
        assert_eq!(
            restored.list_sessions(&test_working_directory()).await,
            [] as [bcode_session_models::SessionSummary; 0]
        );

        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_load_during_deletion_does_not_bring_the_session_back() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        for _ in 0..20 {
            let session = manager
                .create_session(Some("Delete me".to_string()), test_working_directory())
                .await
                .expect("session should be created");
            let deleted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let loads = tokio::spawn({
                let manager = manager.clone();
                let deleted = std::sync::Arc::clone(&deleted);
                async move {
                    while !deleted.load(std::sync::atomic::Ordering::Acquire) {
                        let _ = manager.session_summary(session.id).await;
                        tokio::task::yield_now().await;
                    }
                }
            });

            manager
                .delete_session(session.id)
                .await
                .expect("session should delete");
            deleted.store(true, std::sync::atomic::Ordering::Release);
            loads.await.expect("loads should finish");

            assert!(matches!(
                manager.session_summary(session.id).await,
                Err(SessionError::NotFound(id)) if id == session.id
            ));
        }
        drop(manager);

        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn active_only_presentation_is_rejected_before_durable_append() {
        let manager = SessionManager::default();
        let session = manager
            .create_session(
                Some("active-only presentation".to_owned()),
                test_working_directory(),
            )
            .await
            .expect("session");
        let result = manager
            .append_tool_invocation_result(
                session.id,
                bcode_session_models::ToolInvocationResultRecord {
                    invocation_id: "call".to_owned(),
                    model_output: "done".to_owned(),
                    is_error: false,
                    presentation: Some(bcode_session_models::ToolPresentationUpdate {
                        invocation_id: "call".to_owned(),
                        producer_id: "producer".to_owned(),
                        generation: 0,
                        revision: 1,
                        identity: bcode_session_models::ToolPresentationIdentity::Primary,
                        retention: bcode_session_models::ToolPresentationRetention::ActiveOnly,
                        schema: "example.active-only".to_owned(),
                        schema_version: 1,
                        artifact: None,
                        payload: serde_json::json!({"must_not_persist": true}),
                    }),
                    result: None,
                    content: Vec::new(),
                },
            )
            .await;
        assert!(
            matches!(result, Err(SessionError::EventSerialization(message)) if message.contains("active-only"))
        );
        assert!(
            !manager
                .session_history(session.id)
                .await
                .expect("history")
                .iter()
                .any(|event| matches!(
                    event.kind,
                    SessionEventKind::ToolInvocationResultRecorded { .. }
                ))
        );
    }

    #[tokio::test]
    async fn transient_contribution_is_rejected_before_durable_append() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("persistent manager");
        let session = manager
            .create_session(
                Some("transient contribution".to_owned()),
                test_working_directory(),
            )
            .await
            .expect("session");
        let result = manager
            .append_event(
                session.id,
                SessionEventKind::ToolContribution {
                    event: bcode_session_models::ToolContributionEvent {
                        invocation_id: "call".to_owned(),
                        contribution_id: "transient".to_owned(),
                        sequence: 1,
                        producer_id: "producer".to_owned(),
                        schema: "example.transient".to_owned(),
                        schema_version: 1,
                        operation: bcode_session_models::ToolContributionOperation::Upsert,
                        persistence: bcode_session_models::ToolContributionPersistence::Transient,
                        artifact: None,
                        payload: serde_json::json!({"must_not_persist": true}),
                    },
                },
            )
            .await;
        assert!(matches!(
            result,
            Err(SessionError::LiveEventPersistenceRejected {
                event_kind: "tool_contribution"
            })
        ));
        assert!(
            !manager
                .session_history(session.id)
                .await
                .expect("history")
                .iter()
                .any(|event| matches!(event.kind, SessionEventKind::ToolContribution { .. }))
        );
        std::fs::remove_dir_all(root).expect("temp dir cleanup");
    }

    #[tokio::test]
    async fn transient_placed_contribution_is_rejected_before_durable_append() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("persistent manager");
        let session = manager
            .create_session(
                Some("transient placed contribution".to_owned()),
                test_working_directory(),
            )
            .await
            .expect("session");
        let result = manager
            .append_event(
                session.id,
                SessionEventKind::ToolContributionPlaced {
                    envelope: bcode_session_models::ToolContributionEnvelope::new(
                        bcode_session_models::ToolContributionPlacement::Progress,
                        bcode_session_models::ToolContributionEvent {
                            invocation_id: "call".to_owned(),
                            contribution_id: "transient".to_owned(),
                            sequence: 1,
                            producer_id: "producer".to_owned(),
                            schema: "example.transient".to_owned(),
                            schema_version: 1,
                            operation: bcode_session_models::ToolContributionOperation::Upsert,
                            persistence:
                                bcode_session_models::ToolContributionPersistence::Transient,
                            artifact: None,
                            payload: serde_json::json!({"must_not_persist": true}),
                        },
                    ),
                },
            )
            .await;
        assert!(matches!(
            result,
            Err(SessionError::LiveEventPersistenceRejected {
                event_kind: "tool_contribution_placed"
            })
        ));
        assert!(
            !manager
                .session_history(session.id)
                .await
                .expect("history")
                .iter()
                .any(|event| matches!(event.kind, SessionEventKind::ToolContributionPlaced { .. }))
        );
        std::fs::remove_dir_all(root).expect("temp dir cleanup");
    }

    #[tokio::test]
    async fn durable_progress_contribution_is_rejected_before_durable_append() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("persistent manager");
        let session = manager
            .create_session(
                Some("durable progress contribution".to_owned()),
                test_working_directory(),
            )
            .await
            .expect("session");
        let result = manager
            .append_event(
                session.id,
                SessionEventKind::ToolContributionPlaced {
                    envelope: bcode_session_models::ToolContributionEnvelope::new(
                        bcode_session_models::ToolContributionPlacement::Progress,
                        bcode_session_models::ToolContributionEvent {
                            invocation_id: "call".to_owned(),
                            contribution_id: "progress".to_owned(),
                            sequence: 1,
                            producer_id: "producer".to_owned(),
                            schema: "example.progress".to_owned(),
                            schema_version: 1,
                            operation: bcode_session_models::ToolContributionOperation::Upsert,
                            persistence: bcode_session_models::ToolContributionPersistence::Durable,
                            artifact: None,
                            payload: serde_json::json!({"must_not_persist": true}),
                        },
                    ),
                },
            )
            .await;
        assert!(matches!(
            result,
            Err(SessionError::LiveEventPersistenceRejected {
                event_kind: "tool_contribution_progress"
            })
        ));
        std::fs::remove_dir_all(root).expect("temp dir cleanup");
    }

    #[tokio::test]
    async fn unknown_durable_contribution_replays_opaquely() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("persistent manager");
        let session = manager
            .create_session(
                Some("opaque contribution".to_owned()),
                test_working_directory(),
            )
            .await
            .expect("session");
        let contribution = bcode_session_models::ToolContributionEvent {
            invocation_id: "call".to_owned(),
            contribution_id: "opaque".to_owned(),
            sequence: 9,
            producer_id: "future.producer".to_owned(),
            schema: "future.unknown/schema".to_owned(),
            schema_version: 4_294_967_000,
            operation: bcode_session_models::ToolContributionOperation::Append,
            persistence: bcode_session_models::ToolContributionPersistence::Durable,
            artifact: None,
            payload: serde_json::json!({"nested": [1, {"future": true}], "number": 1.25}),
        };
        manager
            .append_event(
                session.id,
                SessionEventKind::ToolContribution {
                    event: contribution.clone(),
                },
            )
            .await
            .expect("durable contribution append");
        drop(manager);

        let restored = SessionManager::persistent(&root).expect("restore manager");
        let replayed = restored
            .session_history(session.id)
            .await
            .expect("replayed history")
            .into_iter()
            .find_map(|event| match event.kind {
                SessionEventKind::ToolContribution { event } => Some(event),
                _ => None,
            })
            .expect("durable contribution");
        assert_eq!(replayed, contribution);
        std::fs::remove_dir_all(root).expect("temp dir cleanup");
    }

    #[tokio::test]
    async fn lazy_persistent_manager_defers_catalog_until_requested() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let session = manager
            .create_session(Some("lazy catalog".to_string()), test_working_directory())
            .await
            .expect("session should create");

        let restored = SessionManager::persistent_lazy(&root);
        assert!(!restored.catalog_loaded());
        assert_eq!(
            restored.cached_sessions(&test_working_directory()).await,
            [] as [bcode_session_models::SessionSummary; 0]
        );

        let summary = restored
            .session_summary(session.id)
            .await
            .expect("targeted session load should work");
        assert_eq!(summary.name.as_deref(), Some("lazy catalog"));
        assert!(!restored.catalog_loaded());

        let sessions = restored.list_sessions(&test_working_directory()).await;
        assert!(sessions.len() <= 1);
        restored
            .wait_catalog_loaded()
            .await
            .expect("catalog load should complete");
        let sessions = restored.cached_sessions(&test_working_directory()).await;
        assert_eq!(sessions.len(), 1);
        assert!(restored.catalog_loaded());

        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[tokio::test]
    async fn lazy_catalog_ignores_uncataloged_db_session() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager should initialize");
        let good = manager
            .create_session(Some("good".to_string()), test_working_directory())
            .await
            .expect("session should create");
        let bad_id = SessionId::new();
        let bad_dir = root.join(bad_id.to_string());
        std::fs::create_dir_all(&bad_dir).expect("bad session dir should create");
        let bad_path = bad_dir.join("session.db");
        std::fs::File::create(&bad_path)
            .expect("bad session DB should create")
            .write_all(&[1_u8])
            .expect("bad session DB should write");

        let restored = SessionManager::persistent_lazy(&root);
        restored
            .wait_catalog_loaded()
            .await
            .expect("catalog load should not inspect uncataloged session DBs");
        let sessions = restored.cached_sessions(&test_working_directory()).await;
        assert!(sessions.iter().any(|session| session.id == good.id));
        assert!(!sessions.iter().any(|session| session.id == bad_id));

        std::fs::remove_dir_all(root).expect("temp dir should clean up");
    }

    #[allow(clippy::too_many_lines)]
    fn session_event_kind_tag_cases() -> Vec<(u32, &'static str, SessionEventKind)> {
        let client_id = ClientId::new();
        let skill_id = SkillId::new("compatibility-test");
        vec![
            (
                0,
                "SessionCreated",
                SessionEventKind::SessionCreated {
                    origin: None,
                    name: Some("created".to_string()),
                    working_directory: test_working_directory(),
                },
            ),
            (
                1,
                "ClientAttached",
                SessionEventKind::ClientAttached { client_id },
            ),
            (
                2,
                "ClientDetached",
                SessionEventKind::ClientDetached { client_id },
            ),
            (
                3,
                "UserMessage",
                SessionEventKind::UserMessage {
                    client_id,
                    text: "user".to_string(),
                    admission: bcode_session_models::TurnAdmissionMetadata::default(),
                },
            ),
            (
                4,
                "AssistantDelta",
                SessionEventKind::AssistantDelta {
                    text: "delta".to_string(),
                },
            ),
            (
                5,
                "AssistantMessage",
                SessionEventKind::AssistantMessage {
                    text: "message".to_string(),
                },
            ),
            (
                6,
                "ToolCallRequested",
                SessionEventKind::ToolCallRequested {
                    tool_call_id: "call".to_string(),
                    producer_plugin_id: None,
                    tool_name: "tool".to_string(),
                    arguments_json: "{}".to_string(),
                    working_directory: None,
                },
            ),
            (
                7,
                "PermissionRequested",
                SessionEventKind::PermissionRequested {
                    permission_id: "permission".to_string(),
                    tool_call_id: "call".to_string(),
                    producer_plugin_id: None,
                    tool_name: "tool".to_string(),
                    arguments_json: "{}".to_string(),
                    batch: None,
                    policy_source: None,
                    policy_reason: None,
                    owner: None,
                },
            ),
            (
                8,
                "PermissionResolved",
                SessionEventKind::PermissionResolved {
                    permission_id: "permission".to_string(),
                    approved: true,
                },
            ),
            (
                9,
                "ModelChanged",
                SessionEventKind::ModelChanged {
                    provider: "provider".to_string(),
                    model: "model".to_string(),
                    selection_source: bcode_session_models::ModelSelectionSource::UserExplicit,
                    external_auth_binding: None,
                    account_reference: None,
                    execution_fingerprint: None,
                },
            ),
            (
                10,
                "SystemMessage",
                SessionEventKind::SystemMessage {
                    text: "system".to_string(),
                },
            ),
            (
                11,
                "AgentChanged",
                SessionEventKind::AgentChanged {
                    agent_id: "build".to_string(),
                },
            ),
            (
                12,
                "ModelTurnStarted",
                SessionEventKind::ModelTurnStarted {
                    turn_id: "turn".to_string(),
                },
            ),
            (
                13,
                "ModelTurnFinished",
                SessionEventKind::ModelTurnFinished {
                    turn_id: "turn".to_string(),
                    outcome: bcode_session_models::ModelTurnOutcome::Completed,
                    message: None,
                },
            ),
            (
                14,
                "ModelUsage",
                SessionEventKind::ModelUsage {
                    turn_id: "turn".to_string(),
                    usage: bcode_session_models::SessionTokenUsage {
                        input_tokens: Some(1),
                        output_tokens: Some(2),
                        total_tokens: Some(3),
                        cached_input_tokens: None,
                        cache_write_input_tokens: None,
                        reasoning_tokens: None,
                        ..bcode_session_models::SessionTokenUsage::default()
                    },
                },
            ),
            (
                15,
                "ContextCompacted",
                SessionEventKind::ContextCompacted {
                    summary: "summary".to_string(),
                    compacted_through_sequence: 1,
                },
            ),
            (
                16,
                "SessionRenamed",
                SessionEventKind::SessionRenamed {
                    name: Some("renamed".to_string()),
                },
            ),
            (
                17,
                "TraceEvent",
                SessionEventKind::TraceEvent {
                    trace: Box::new(SessionTraceEvent {
                        timestamp_ms: 1,
                        turn_id: None,
                        phase: SessionTracePhase::ModelProviderEvent,
                        payload: SessionTracePayload::ProviderEvent {
                            event_type: "event".to_string(),
                            detail: None,
                        },
                    }),
                },
            ),
            (
                18,
                "SkillInvoked",
                SessionEventKind::SkillInvoked {
                    skill_id: skill_id.clone(),
                    arguments: String::new(),
                    source: None,
                    invoked_at_ms: 1,
                },
            ),
            (
                19,
                "SkillSuggested",
                SessionEventKind::SkillSuggested {
                    skill_id: skill_id.clone(),
                    reason: None,
                    suggested_at_ms: 1,
                },
            ),
            (
                20,
                "SkillActivated",
                SessionEventKind::SkillActivated {
                    skill_id: skill_id.clone(),
                    source: None,
                    mode: SkillActivationMode::Explicit,
                    activated_at_ms: 1,
                },
            ),
            (
                21,
                "SkillDeactivated",
                SessionEventKind::SkillDeactivated {
                    skill_id: skill_id.clone(),
                    deactivated_at_ms: 1,
                },
            ),
            (
                22,
                "SkillContextLoaded",
                SessionEventKind::SkillContextLoaded {
                    skill_id: skill_id.clone(),
                    bytes_loaded: 1,
                    truncated: false,
                    loaded_at_ms: 1,
                    source: None,
                    preview: None,
                },
            ),
            (
                23,
                "SkillInvocationFailed",
                SessionEventKind::SkillInvocationFailed {
                    skill_id,
                    error: "error".to_string(),
                    failed_at_ms: 1,
                },
            ),
            (
                24,
                "AssistantReasoningDelta",
                SessionEventKind::AssistantReasoningDelta {
                    text: "reasoning".to_string(),
                },
            ),
            (
                25,
                "AssistantReasoningMessage",
                SessionEventKind::AssistantReasoningMessage {
                    text: "reasoning".to_string(),
                },
            ),
            (
                26,
                "RuntimeWorkStarted",
                SessionEventKind::RuntimeWorkStarted {
                    work_id: WorkId::new("work"),
                    kind: RuntimeWorkKind::Tool,
                    label: "tool".to_string(),
                    tool_call_id: Some("call".to_string()),
                    plugin_id: Some("plugin".to_string()),
                    service_interface: Some("service".to_string()),
                    operation: Some("invoke".to_string()),
                    parent_work_id: None,
                    started_at_ms: Some(1),
                    cancellable: true,
                },
            ),
            (
                27,
                "RuntimeWorkCancelRequested",
                SessionEventKind::RuntimeWorkCancelRequested {
                    work_id: WorkId::new("work"),
                    requested_at_ms: Some(2),
                    client_id: Some(client_id),
                },
            ),
            (
                28,
                "RuntimeWorkFinished",
                SessionEventKind::RuntimeWorkFinished {
                    work_id: WorkId::new("work"),
                    status: RuntimeWorkStatus::Completed,
                    finished_at_ms: Some(3),
                    message: None,
                },
            ),
            (
                29,
                "RuntimeWorkProgress",
                SessionEventKind::RuntimeWorkProgress {
                    work_id: WorkId::new("work"),
                    message: "progress".to_string(),
                    progress_at_ms: Some(4),
                    completed_units: Some(1),
                    total_units: Some(2),
                },
            ),
            (
                30,
                "ModelTurnCancelRequested",
                SessionEventKind::ModelTurnCancelRequested {
                    turn_id: "turn".to_string(),
                    requested_at_ms: Some(4),
                    client_id: Some(client_id),
                },
            ),
            (
                31,
                "WorkingDirectoryChanged",
                SessionEventKind::WorkingDirectoryChanged {
                    old_working_directory: test_working_directory(),
                    new_working_directory: test_working_directory().join("worktree"),
                },
            ),
            (
                32,
                "SessionImported",
                SessionEventKind::SessionImported {
                    content_digest: None,
                    source_id: "pi".to_string(),
                    source_display_name: "Pi".to_string(),
                    external_session_id: "external".to_string(),
                    imported_at_ms: 1,
                },
            ),
            (
                34,
                "RalphLifecycle",
                SessionEventKind::RalphLifecycle {
                    loop_name: "loop".to_string(),
                    state_dir: test_working_directory(),
                    kind: "started".to_string(),
                    message: "message".to_string(),
                    occurred_at_ms: 1,
                },
            ),
            (
                35,
                "ReasoningChanged",
                SessionEventKind::ReasoningChanged {
                    effort: Some("medium".to_string()),
                    summary: Some("auto".to_string()),
                    model_scope: None,
                },
            ),
            (
                38,
                "ProviderContextCompacted",
                SessionEventKind::ProviderContextCompacted {
                    snapshot: bcode_session_models::ProviderContextSnapshot {
                        provider_plugin_id: "provider".to_string(),
                        model_id: "model".to_string(),
                        auth_profile: None,
                        format_version: 1,
                        compatibility_key: "key".to_string(),
                        messages_json: "[]".to_string(),
                        portable_summary: "summary".to_string(),
                        origin:
                            bcode_session_models::ProviderContextSnapshotOrigin::ProviderManaged,
                        request_id: None,
                        request_fingerprint: None,
                    },
                    compacted_through_sequence: 1,
                },
            ),
            (
                39,
                "RequestContextObserved",
                SessionEventKind::RequestContextObserved {
                    observation: bcode_session_models::RequestContextObservation {
                        request: bcode_session_models::ModelRequestIdentity {
                            provider_plugin_id: "provider".to_string(),
                            requested_model_id: None,
                            effective_model_id: "model".to_string(),
                            request_id: "request".to_string(),
                            model_turn_id: "turn".to_string(),
                            round: 0,
                            request_fingerprint: "fingerprint".to_string(),
                            effective_auth_profile: None,
                            context_format_version: None,
                            compatibility_key: None,
                            context_epoch: 0,
                        },
                        context_through_sequence: 1,
                        context_tokens: bcode_session_models::RequestContextTokenCount::Estimated(
                            1,
                        ),
                        local_estimate: bcode_session_models::LocalContextEstimate {
                            tokens: 1,
                            algorithm_version: 1,
                        },
                    },
                },
            ),
            (
                40,
                "PluginStatusNote",
                SessionEventKind::PluginStatusNote {
                    plugin_id: "plugin".to_string(),
                    note_id: "note".to_string(),
                    text: "status".to_string(),
                    metadata: BTreeMap::new(),
                },
            ),
            (
                41,
                "InertHistory",
                SessionEventKind::InertHistory {
                    event_type: "legacy".to_string(),
                    payload: serde_json::Value::Null,
                },
            ),
            (
                42,
                "ToolInvocationLifecycle",
                SessionEventKind::ToolInvocationLifecycle {
                    event: bcode_session_models::ToolInvocationLifecycleEvent {
                        invocation_id: "call".to_string(),
                        sequence: 1,
                        stage: bcode_session_models::ToolInvocationLifecycleStage::Started,
                        message: None,
                        metadata: serde_json::Value::Null,
                    },
                },
            ),
            (
                43,
                "ToolContribution",
                SessionEventKind::ToolContribution {
                    event: bcode_session_models::ToolContributionEvent {
                        invocation_id: "call".to_string(),
                        contribution_id: "surface".to_string(),
                        sequence: 1,
                        producer_id: "producer".to_string(),
                        schema: "example.unknown".to_string(),
                        schema_version: 7,
                        operation: bcode_session_models::ToolContributionOperation::Upsert,
                        persistence: bcode_session_models::ToolContributionPersistence::Durable,
                        artifact: None,
                        payload: serde_json::json!({"opaque": true}),
                    },
                },
            ),
            (
                36,
                "ToolExchangeRequested",
                SessionEventKind::ToolExchangeRequested {
                    request: bcode_session_models::ToolExchangeRequest {
                        invocation_id: "call".to_string(),
                        exchange_id: "question".to_string(),
                        producer_id: "producer".to_string(),
                        schema: "example.question".to_string(),
                        schema_version: 1,
                        payload: serde_json::json!({"opaque": "request"}),
                        response_policy: bcode_session_models::ToolExchangeResponsePolicy::Required,
                    },
                },
            ),
            (
                37,
                "ToolExchangeResolved",
                SessionEventKind::ToolExchangeResolved {
                    event: bcode_session_models::ToolExchangeResolutionEvent {
                        invocation_id: "call".to_string(),
                        exchange_id: "question".to_string(),
                        resolution: bcode_session_models::ToolExchangeResolution::Responded {
                            payload: serde_json::json!({"opaque": "response"}),
                        },
                    },
                },
            ),
            (
                44,
                "ToolInvocationResultRecorded",
                SessionEventKind::ToolInvocationResultRecorded {
                    record: bcode_session_models::ToolInvocationResultRecord {
                        invocation_id: "call".to_owned(),
                        model_output: "done".to_owned(),
                        is_error: false,
                        presentation: None,
                        result: None,
                        content: Vec::new(),
                    },
                },
            ),
            (
                45,
                "ToolContributionPlaced",
                SessionEventKind::ToolContributionPlaced {
                    envelope: bcode_session_models::ToolContributionEnvelope::new(
                        bcode_session_models::ToolContributionPlacement::Request,
                        bcode_session_models::ToolContributionEvent {
                            invocation_id: "call".to_owned(),
                            contribution_id: "request".to_owned(),
                            sequence: 1,
                            producer_id: "producer".to_owned(),
                            schema: "example.request".to_owned(),
                            schema_version: 1,
                            operation: bcode_session_models::ToolContributionOperation::Upsert,
                            persistence: bcode_session_models::ToolContributionPersistence::Durable,
                            artifact: None,
                            payload: serde_json::json!({"path": "src/lib.rs"}),
                        },
                    ),
                },
            ),
            (
                76,
                "PageResourcesResolved",
                SessionEventKind::PageResourcesResolved {
                    page_id: "page".to_owned(),
                    source_digest: "digest".to_owned(),
                    message_sequence: 1,
                    page: None,
                    pending: Vec::new(),
                    not_fetched: Vec::new(),
                },
            ),
        ]
    }

    fn session_trace_phase_tag_cases() -> Vec<(u32, &'static str, SessionTracePhase)> {
        vec![
            (0, "ModelRequestBuilt", SessionTracePhase::ModelRequestBuilt),
            (
                1,
                "ModelProviderRoundStarted",
                SessionTracePhase::ModelProviderRoundStarted,
            ),
            (
                2,
                "ModelProviderRoundFinished",
                SessionTracePhase::ModelProviderRoundFinished,
            ),
            (
                3,
                "ModelProviderEvent",
                SessionTracePhase::ModelProviderEvent,
            ),
            (
                4,
                "ToolInvocationStarted",
                SessionTracePhase::ToolInvocationStarted,
            ),
            (
                5,
                "ToolPolicyEvaluated",
                SessionTracePhase::ToolPolicyEvaluated,
            ),
            (
                6,
                "ToolPermissionWaitStarted",
                SessionTracePhase::ToolPermissionWaitStarted,
            ),
            (
                7,
                "ToolPermissionWaitFinished",
                SessionTracePhase::ToolPermissionWaitFinished,
            ),
            (
                8,
                "ToolInvocationFinished",
                SessionTracePhase::ToolInvocationFinished,
            ),
            (9, "SkillInvoked", SessionTracePhase::SkillInvoked),
            (10, "SkillSuggested", SessionTracePhase::SkillSuggested),
            (11, "SkillActivated", SessionTracePhase::SkillActivated),
            (12, "SkillDeactivated", SessionTracePhase::SkillDeactivated),
            (
                13,
                "SkillContextLoaded",
                SessionTracePhase::SkillContextLoaded,
            ),
            (
                14,
                "SkillInvocationFailed",
                SessionTracePhase::SkillInvocationFailed,
            ),
            (
                15,
                "ContextCompactionSkipped",
                SessionTracePhase::ContextCompactionSkipped,
            ),
            (
                16,
                "ContextCompactionStarted",
                SessionTracePhase::ContextCompactionStarted,
            ),
            (
                17,
                "ContextCompactionFinished",
                SessionTracePhase::ContextCompactionFinished,
            ),
            (
                18,
                "ToolInvocationOutput",
                SessionTracePhase::ToolInvocationOutput,
            ),
            (
                19,
                "ContextCompactionDiagnostic",
                SessionTracePhase::ContextCompactionDiagnostic,
            ),
        ]
    }

    #[allow(clippy::too_many_lines)]
    fn session_trace_payload_tag_cases() -> Vec<(u32, &'static str, SessionTracePayload)> {
        let mut metadata = BTreeMap::new();
        metadata.insert("conversation_hash".to_string(), "abc123".to_string());
        vec![
            (
                0,
                "ModelRequestBuilt",
                SessionTracePayload::ModelRequestBuilt {
                    provider: "provider".to_string(),
                    model: "model".to_string(),
                    agent_id: "build".to_string(),
                    message_count: 1,
                    tool_count: 2,
                    system_prompt_chars: 3,
                    prompt_cache_mode: "auto".to_string(),
                    conversation_reuse_mode: "auto".to_string(),
                    uses_previous_provider_response: false,
                    metadata,
                    request: None,
                },
            ),
            (
                1,
                "ProviderRound",
                SessionTracePayload::ProviderRound {
                    provider_turn_id: Some("provider-turn".to_string()),
                    provider: "provider".to_string(),
                    round: Some(1),
                    stop_reason: Some("stop".to_string()),
                    duration_ms: Some(42),
                    error: None,
                },
            ),
            (
                2,
                "ProviderEvent",
                SessionTracePayload::ProviderEvent {
                    event_type: "event".to_string(),
                    detail: Some("detail".to_string()),
                },
            ),
            (
                3,
                "ToolInvocationStarted",
                SessionTracePayload::ToolInvocationStarted {
                    tool_call_id: "call".to_string(),
                    plugin_id: "plugin".to_string(),
                    tool_name: "tool".to_string(),
                    side_effect: "read_only".to_string(),
                    requires_permission: false,
                    arguments: None,
                },
            ),
            (
                4,
                "ToolPolicyEvaluated",
                SessionTracePayload::ToolPolicyEvaluated {
                    tool_call_id: "call".to_string(),
                    agent_id: "build".to_string(),
                    decision: "allow".to_string(),
                    reason: None,
                },
            ),
            (
                5,
                "ToolPermissionWait",
                SessionTracePayload::ToolPermissionWait {
                    permission_id: "permission".to_string(),
                    tool_call_id: "call".to_string(),
                    approved: Some(true),
                    duration_ms: Some(7),
                },
            ),
            (
                6,
                "ToolInvocationFinished",
                SessionTracePayload::ToolInvocationFinished {
                    tool_call_id: "call".to_string(),
                    duration_ms: 9,
                    is_error: false,
                    output_bytes: 12,
                    output: None,
                },
            ),
            (
                7,
                "ContextCompaction",
                SessionTracePayload::ContextCompaction {
                    reason: "manual".to_string(),
                    projected_context_chars: 123,
                    compacted: true,
                    message: None,
                },
            ),
            (
                8,
                "ProviderStreamEvent",
                SessionTracePayload::ProviderStreamEvent(ProviderStreamEvent::TurnStarted),
            ),
        ]
    }

    #[tokio::test]
    async fn background_execution_sessions_are_hidden_but_inspectable() {
        let manager = SessionManager::default();
        let parent = manager
            .create_session(Some("parent".to_string()), test_working_directory())
            .await
            .expect("parent");
        let provenance = ExecutionSessionProvenance {
            version: bcode_session_models::EXECUTION_SESSION_PROVENANCE_VERSION,
            owner: "workflow".to_string(),
            run_id: "run-1".to_string(),
            node_id: "review-a".to_string(),
            activation_id: None,
            attempt: 1,
            parent_session_id: parent.id,
            workspace_snapshot: Some("snapshot-1".to_string()),
            context_mode: ExecutionSessionContextMode::FreshIsolated,
            parent_generation: None,
        };
        let child = manager
            .create_fresh_execution_session(Some("review".to_string()), provenance.clone(), None)
            .await
            .expect("child");

        assert_eq!(
            child.execution.as_ref().expect("execution").visibility,
            SessionVisibility::Background
        );
        assert_eq!(
            child
                .execution
                .as_ref()
                .map(|execution| &execution.provenance),
            Some(&provenance)
        );
        assert_eq!(child.working_directory, parent.working_directory);
        assert_eq!(
            manager.list_sessions(&parent.working_directory).await,
            vec![parent]
        );
        assert!(
            manager
                .list_sessions_with_background(&child.working_directory, true)
                .await
                .iter()
                .any(|summary| summary.id == child.id)
        );
        assert_eq!(
            manager
                .session_summary(child.id)
                .await
                .expect("direct inspect")
                .id,
            child.id
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn two_fixed_generation_reviewers_have_independent_transcripts() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager");
        let parent = manager
            .create_session(Some("parent".to_string()), test_working_directory())
            .await
            .expect("parent");
        manager
            .append_event(
                parent.id,
                SessionEventKind::UserMessage {
                    client_id: bcode_session_models::ClientId::new(),
                    text: "shared snapshot".to_string(),
                    admission: bcode_session_models::TurnAdmissionMetadata::default(),
                },
            )
            .await
            .expect("snapshot prompt");
        let generation = manager
            .session_history(parent.id)
            .await
            .expect("history")
            .last()
            .expect("event")
            .sequence;
        let create = |node_id: &str| ExecutionSessionProvenance {
            version: bcode_session_models::EXECUTION_SESSION_PROVENANCE_VERSION,
            owner: "workflow".to_string(),
            run_id: "run-1".to_string(),
            node_id: node_id.to_string(),
            activation_id: None,
            attempt: 1,
            parent_session_id: parent.id,
            workspace_snapshot: Some("snapshot-1".to_string()),
            context_mode: ExecutionSessionContextMode::FixedGenerationFork,
            parent_generation: Some(generation),
        };
        let (left, right) = tokio::join!(
            manager.create_fixed_generation_execution_session(
                Some("left".to_string()),
                create("review-left"),
                generation,
                None,
            ),
            manager.create_fixed_generation_execution_session(
                Some("right".to_string()),
                create("review-right"),
                generation,
                None,
            ),
        );
        let left = left.expect("left");
        let right = right.expect("right");
        assert_ne!(left.id, right.id);
        assert_eq!(left.working_directory, right.working_directory);
        assert_eq!(
            left.execution
                .as_ref()
                .and_then(|execution| execution.provenance.workspace_snapshot.as_deref()),
            Some("snapshot-1")
        );
        assert_eq!(
            left.execution
                .as_ref()
                .and_then(|execution| execution.provenance.workspace_snapshot.as_deref()),
            right
                .execution
                .as_ref()
                .and_then(|execution| execution.provenance.workspace_snapshot.as_deref())
        );
        let left_history = manager
            .session_history(left.id)
            .await
            .expect("left history");
        let right_history = manager
            .session_history(right.id)
            .await
            .expect("right history");
        let inherited = |events: &[SessionEvent]| {
            events
                .iter()
                .filter_map(|event| match &event.kind {
                    SessionEventKind::UserMessage { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(inherited(&left_history), ["shared snapshot".to_string()]);
        assert_eq!(inherited(&right_history), ["shared snapshot".to_string()]);

        manager
            .append_event(
                left.id,
                SessionEventKind::SystemMessage {
                    text: "left-only".to_string(),
                },
            )
            .await
            .expect("left note");
        assert!(
            !manager
                .session_history(right.id)
                .await
                .expect("right history")
                .iter()
                .any(|event| matches!(
                    &event.kind,
                    SessionEventKind::SystemMessage { text } if text == "left-only"
                ))
        );
    }

    #[tokio::test]
    async fn undeclared_fresh_directory_is_rejected() {
        let manager = SessionManager::default();
        let parent = manager
            .create_session(Some("parent".to_string()), test_working_directory())
            .await
            .expect("parent");
        let other = unique_temp_dir();
        std::fs::create_dir_all(&other).expect("other directory");
        let error = manager
            .create_fresh_execution_session(
                Some("invalid".to_string()),
                ExecutionSessionProvenance {
                    version: bcode_session_models::EXECUTION_SESSION_PROVENANCE_VERSION,
                    owner: "workflow".to_string(),
                    run_id: "run-1".to_string(),
                    node_id: "review".to_string(),
                    activation_id: None,
                    attempt: 1,
                    parent_session_id: parent.id,
                    workspace_snapshot: Some("snapshot-1".to_string()),
                    context_mode: ExecutionSessionContextMode::FreshIsolated,
                    parent_generation: None,
                },
                Some(other.clone()),
            )
            .await
            .expect_err("undeclared directory rejected");
        assert!(matches!(
            error,
            SessionError::InvalidExecutionSessionProvenance(reason)
                if reason.contains("declared-worktree")
        ));
        std::fs::remove_dir_all(other).expect("cleanup");
    }

    #[tokio::test]
    async fn worktree_execution_uses_owner_validated_directory() {
        let manager = SessionManager::default();
        let parent = manager
            .create_session(Some("parent".to_string()), test_working_directory())
            .await
            .expect("parent");
        let worktree = test_working_directory();
        let provenance = ExecutionSessionProvenance {
            version: bcode_session_models::EXECUTION_SESSION_PROVENANCE_VERSION,
            owner: "workflow".to_string(),
            run_id: "run-1".to_string(),
            node_id: "review".to_string(),
            activation_id: None,
            attempt: 1,
            parent_session_id: parent.id,
            workspace_snapshot: Some("snapshot-1".to_string()),
            context_mode: ExecutionSessionContextMode::FreshIsolated,
            parent_generation: None,
        };
        let child = manager
            .create_fresh_execution_session_in_worktree(
                Some("review".to_string()),
                provenance,
                &worktree,
            )
            .await
            .expect("worktree child");
        assert_eq!(child.working_directory, worktree);
    }

    #[tokio::test]
    async fn execution_session_rejects_unknown_future_provenance_version() {
        let manager = SessionManager::default();
        let parent = manager
            .create_session(Some("parent".to_string()), test_working_directory())
            .await
            .expect("parent");
        let error = manager
            .create_fresh_execution_session(
                Some("future".to_string()),
                ExecutionSessionProvenance {
                    version: bcode_session_models::EXECUTION_SESSION_PROVENANCE_VERSION + 1,
                    owner: "workflow".to_string(),
                    run_id: "run-1".to_string(),
                    node_id: "review".to_string(),
                    activation_id: Some("activation-1".to_string()),
                    attempt: 1,
                    parent_session_id: parent.id,
                    workspace_snapshot: Some("snapshot-1".to_string()),
                    context_mode: ExecutionSessionContextMode::FreshIsolated,
                    parent_generation: None,
                },
                None,
            )
            .await
            .expect_err("future provenance rejected");
        assert!(matches!(
            error,
            SessionError::InvalidExecutionSessionProvenance(reason)
                if reason.contains("unsupported provenance version")
        ));
    }

    #[tokio::test]
    async fn execution_session_rejects_missing_snapshot_identity() {
        let manager = SessionManager::default();
        let parent = manager
            .create_session(Some("parent".to_string()), test_working_directory())
            .await
            .expect("parent");
        let error = manager
            .create_fresh_execution_session(
                Some("invalid".to_string()),
                ExecutionSessionProvenance {
                    version: bcode_session_models::EXECUTION_SESSION_PROVENANCE_VERSION,
                    owner: "workflow".to_string(),
                    run_id: "run-1".to_string(),
                    node_id: "review".to_string(),
                    activation_id: None,
                    attempt: 1,
                    parent_session_id: parent.id,
                    workspace_snapshot: None,
                    context_mode: ExecutionSessionContextMode::FreshIsolated,
                    parent_generation: None,
                },
                None,
            )
            .await
            .expect_err("missing snapshot rejected");
        assert!(matches!(
            error,
            SessionError::InvalidExecutionSessionProvenance(reason)
                if reason.contains("workspace_snapshot")
        ));
    }

    #[tokio::test]
    async fn background_execution_provenance_survives_persistent_restore() {
        let root = unique_temp_dir();
        let child_id;
        {
            let manager = SessionManager::persistent(&root).expect("manager");
            let parent = manager
                .create_session(Some("parent".to_string()), test_working_directory())
                .await
                .expect("parent");
            let child = manager
                .create_fresh_execution_session(
                    Some("review".to_string()),
                    ExecutionSessionProvenance {
                        version: bcode_session_models::EXECUTION_SESSION_PROVENANCE_VERSION,
                        owner: "workflow".to_string(),
                        run_id: "run-1".to_string(),
                        node_id: "review".to_string(),
                        activation_id: None,
                        attempt: 1,
                        parent_session_id: parent.id,
                        workspace_snapshot: Some("snapshot-1".to_string()),
                        context_mode: ExecutionSessionContextMode::FreshIsolated,
                        parent_generation: None,
                    },
                    None,
                )
                .await
                .expect("child");
            child_id = child.id;
        }

        let restored = SessionManager::persistent(&root).expect("restored");
        let summary = restored
            .session_summary(child_id)
            .await
            .expect("inspect restored child");
        assert_eq!(
            summary.execution.as_ref().expect("execution").visibility,
            SessionVisibility::Background
        );
        assert!(summary.execution.as_ref().is_some_and(|execution| {
            execution.provenance.owner == "workflow"
                && execution.provenance.run_id == "run-1"
                && execution.provenance.node_id == "review"
        }));
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[tokio::test]
    async fn fixed_generation_execution_session_copies_exact_parent_snapshot() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager");
        let parent = manager
            .create_session(Some("parent".to_string()), test_working_directory())
            .await
            .expect("parent");
        manager
            .append_event(
                parent.id,
                SessionEventKind::UserMessage {
                    client_id: bcode_session_models::ClientId::new(),
                    text: "snapshot".to_string(),
                    admission: bcode_session_models::TurnAdmissionMetadata::default(),
                },
            )
            .await
            .expect("prompt");
        let generation = manager
            .session_history(parent.id)
            .await
            .expect("history")
            .last()
            .expect("event")
            .sequence;
        let provenance = ExecutionSessionProvenance {
            version: bcode_session_models::EXECUTION_SESSION_PROVENANCE_VERSION,
            owner: "workflow".to_string(),
            run_id: "run-1".to_string(),
            node_id: "review-a".to_string(),
            activation_id: None,
            attempt: 1,
            parent_session_id: parent.id,
            workspace_snapshot: Some("snapshot-1".to_string()),
            context_mode: ExecutionSessionContextMode::FixedGenerationFork,
            parent_generation: Some(generation),
        };
        let child = manager
            .create_fixed_generation_execution_session(
                Some("review".to_string()),
                provenance.clone(),
                generation,
                None,
            )
            .await
            .expect("fixed clone");

        assert_eq!(
            child
                .execution
                .as_ref()
                .map(|execution| &execution.provenance),
            Some(&provenance)
        );
        assert_eq!(child.working_directory, parent.working_directory);
        let child_history = manager
            .session_history(child.id)
            .await
            .expect("child history");
        assert!(child_history.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::UserMessage { text, .. } if text == "snapshot"
        )));

        manager
            .append_event(
                parent.id,
                SessionEventKind::SystemMessage {
                    text: "later".to_string(),
                },
            )
            .await
            .expect("later event");
        let stale = manager
            .create_fixed_generation_execution_session(
                Some("stale".to_string()),
                ExecutionSessionProvenance {
                    node_id: "review-b".to_string(),
                    ..child.execution.expect("execution").provenance
                },
                generation,
                None,
            )
            .await
            .expect_err("stale generation rejected");
        assert!(matches!(stale, SessionError::CloneGenerationChanged { .. }));
    }

    #[tokio::test]
    async fn pinned_generation_execution_excludes_later_parent_events() {
        let root = unique_temp_dir();
        let manager = SessionManager::persistent(&root).expect("manager");
        let parent = manager
            .create_session(Some("parent".to_string()), test_working_directory())
            .await
            .expect("parent");
        manager
            .append_event(
                parent.id,
                SessionEventKind::SystemMessage {
                    text: "pinned".to_string(),
                },
            )
            .await
            .expect("pinned event");
        let generation = manager
            .current_session_generation(parent.id)
            .await
            .expect("generation");
        manager
            .append_event(
                parent.id,
                SessionEventKind::SystemMessage {
                    text: "later".to_string(),
                },
            )
            .await
            .expect("later event");
        let child = manager
            .create_pinned_generation_execution_session(
                Some("child".to_string()),
                ExecutionSessionProvenance {
                    version: bcode_session_models::EXECUTION_SESSION_PROVENANCE_VERSION,
                    owner: "workflow".to_string(),
                    run_id: "run-1".to_string(),
                    node_id: "review".to_string(),
                    activation_id: Some("activation-1".to_string()),
                    attempt: 1,
                    parent_session_id: parent.id,
                    workspace_snapshot: Some("snapshot-1".to_string()),
                    context_mode: ExecutionSessionContextMode::FixedGenerationFork,
                    parent_generation: Some(generation),
                },
                generation,
                None,
            )
            .await
            .expect("pinned child");
        let history = manager.session_history(child.id).await.expect("history");
        assert!(history.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::SystemMessage { text } if text == "pinned"
        )));
        assert!(!history.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::SystemMessage { text } if text == "later"
        )));
    }

    #[tokio::test]
    async fn shared_execution_admission_serializes_one_parent() {
        let manager = SessionManager::default();
        let parent = manager
            .create_session(Some("parent".to_string()), test_working_directory())
            .await
            .expect("parent");
        let provenance = ExecutionSessionProvenance {
            version: bcode_session_models::EXECUTION_SESSION_PROVENANCE_VERSION,
            owner: "workflow".to_string(),
            run_id: "run-1".to_string(),
            node_id: "sequential".to_string(),
            activation_id: None,
            attempt: 1,
            parent_session_id: parent.id,
            workspace_snapshot: Some("snapshot-1".to_string()),
            context_mode: ExecutionSessionContextMode::SharedSequential,
            parent_generation: None,
        };
        let first = manager
            .admit_shared_execution_session(parent.id, &provenance)
            .await
            .expect("first permit");
        assert_eq!(first.session_id(), parent.id);
        let waiting = {
            let manager = manager.clone();
            let provenance = provenance.clone();
            tokio::spawn(async move {
                manager
                    .admit_shared_execution_session(parent.id, &provenance)
                    .await
                    .expect("second permit")
            })
        };
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        drop(first);
        assert_eq!(waiting.await.expect("join").session_id(), parent.id);
    }

    #[test]
    fn shared_execution_requires_declared_parent_and_no_child() {
        let parent = SessionId::new();
        let provenance = ExecutionSessionProvenance {
            version: bcode_session_models::EXECUTION_SESSION_PROVENANCE_VERSION,
            owner: "workflow".to_string(),
            run_id: "run-1".to_string(),
            node_id: "sequential".to_string(),
            activation_id: None,
            attempt: 1,
            parent_session_id: parent,
            workspace_snapshot: Some("snapshot-1".to_string()),
            context_mode: ExecutionSessionContextMode::SharedSequential,
            parent_generation: None,
        };
        assert_eq!(
            shared_execution_session(parent, &provenance).expect("shared parent"),
            parent
        );
        assert!(shared_execution_session(SessionId::new(), &provenance).is_err());
    }

    fn encoded_variant_tag(value: &impl Serialize) -> u32 {
        let bytes = bmux_codec::to_positional_vec(value).expect("value should encode");
        let (tag, _) = bmux_codec::varint::decode_u32(&bytes).expect("variant tag should decode");
        tag
    }

    fn test_working_directory() -> std::path::PathBuf {
        "/tmp/bcode-session-test-working-directory".into()
    }

    fn unique_temp_dir() -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after epoch")
            .as_nanos();
        let counter = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "bcode-session-test-{}-{nanos}-{counter}",
            std::process::id()
        ))
    }
}
