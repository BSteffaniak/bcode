#![allow(clippy::module_name_repetitions)]

//! Switchy-backed session database primitives.
//!
//! This module is the first CQRS/event-store database slice for Bcode sessions. It
//! intentionally keeps Turso-specific details at connection boundaries and uses
//! `switchy` database traits for migrations and repository operations.

#[path = "db_external_backend.rs"]
mod external_backend;
#[path = "external_backend_manager.rs"]
mod external_backend_manager;
#[path = "harness_manager.rs"]
mod harness_manager;
#[path = "db_harness_operation.rs"]
pub(crate) mod harness_operation;
#[path = "harness_prepare.rs"]
mod harness_prepare;
#[path = "db_recorded_activity.rs"]
mod recorded_activity;
use external_backend::{project_external_backend, validate_external_backend_append};

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::current_schema::{global_migrations, session_migrations};
use crate::db_artifact::{finalized_artifact_reference_from_row, project_artifact_references};
pub use crate::db_close::DatabaseClose;
use crate::db_connection::init_turso_local_with_retry;
use crate::db_context::{
    ContextHistoryRole, canonical_model_context_from_events, context_history_role,
    is_model_context_event_type, model_context_event_kind_name,
};
use crate::db_event_store::{
    event_created_at_ms, event_kind_name, insert_event, last_sequence, seq_to_value,
    strict_event_from_row, strict_events,
};
pub use crate::db_path::{global_catalog_db_path, session_db_path, session_dir_path};
pub use crate::db_projection::MaterializedProjection;
use crate::db_projection::{
    BASE_MATERIALIZED_PROJECTIONS, projection_checkpoint_snapshot, update_projection_checkpoint,
};
use crate::db_projection_row::{
    runtime_work_from_row, session_summary_from_catalog_row, tool_run_from_row,
    transcript_item_from_row,
};
use crate::db_row::{
    i64_to_u64, optional_i64, optional_string, required_i64, required_non_negative_u64,
    required_string,
};
use crate::db_runtime_work::{runtime_work_kind_name, runtime_work_status_name};

const fn bool_to_value(value: bool) -> DatabaseValue {
    DatabaseValue::Int32(if value { 1 } else { 0 })
}
use crate::db_user_input_history::InputHistoryLimits;
use crate::db_validation::{
    compaction_boundary, validate_append_identity, validate_append_tail,
    validate_canonical_event_identity, validate_context_occupancy_precondition,
    validate_model_context_postcondition, validate_model_context_precondition,
    validate_projection_checkpoint_snapshot,
};
use crate::persisted::{PersistedSessionEventError, decode_session_event, encode_session_event};
use async_trait::async_trait;
use bcode_session_migration_target::MigrationTarget as _;
use sha2::{Digest as _, Sha256};

use bcode_database_observability::{ObservedDatabase, is_database_lock_error};
use bcode_metrics::{DatabaseMetrics, DatabaseOperation, MetricsRegistry};
use bcode_session_models::{
    ExecutionSessionProvenance, MAX_SESSION_HISTORY_READ_EVENTS, MAX_SESSION_INSPECTION_EVENTS,
    RuntimeWorkKind, RuntimeWorkStatus, SessionEvent, SessionEventKind, SessionHistoryAroundQuery,
    SessionHistoryCursor, SessionHistoryDirection, SessionHistoryPage, SessionHistoryQuery,
    SessionHistoryWindow, SessionId, SessionInputHistoryEntry, SessionInputHistoryPage,
    SessionInspectionCategory, SessionInspectionPage, SessionInspectionQuery, SessionSummary,
    SessionTokenUsage, SessionUsageSummary, SessionVisibility, ToolInvocationResult, WorkId,
};
use switchy::{
    database::{
        Database, DatabaseError, DatabaseValue,
        query::{FilterableQuery, SortDirection},
    },
    schema::{
        MigrationError,
        migration::MigrationSource,
        runner::{ExecutionStrategy, MigrationRunner},
    },
};
use thiserror::Error;

#[path = "db_compaction_inspection.rs"]
mod compaction_inspection;
pub(crate) use compaction_inspection::memory_compaction_inspection_page;

const GLOBAL_MIGRATIONS_TABLE: &str = "__bcode_global_migrations";
const SESSION_MIGRATIONS_TABLE: &str = "__bcode_session_migrations";

#[cfg(test)]
fn abort_at_migration_crash_boundary(boundary: &str) {
    if std::env::var("BCODE_MIGRATION_CRASH_PHASE").as_deref() == Ok(boundary) {
        std::process::abort();
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MigrationFaultPhase {
    Disabled,
    CanonicalDecode,
    Projection,
    FinalValidation,
    Receipt,
    WriterEpochFinalization,
}

fn inject_migration_fault(
    configured: MigrationFaultPhase,
    phase: MigrationFaultPhase,
) -> SessionDbResult<()> {
    if configured == phase && configured != MigrationFaultPhase::Disabled {
        return Err(SessionDbError::MigrationHistoryIncompatible {
            reason: format!("injected migration fault at {phase:?}"),
        });
    }
    Ok(())
}

fn session_visibility_from_row(row: &switchy::database::Row) -> SessionDbResult<SessionVisibility> {
    optional_string(row, "visibility")
        .map(|value| serde_json::from_str::<SessionVisibility>(&value))
        .transpose()
        .map_err(|_| SessionDbError::InvalidRow {
            column: "visibility".to_owned(),
        })
        .map(Option::unwrap_or_default)
}

const MIGRATION_EVENT_PAGE_SIZE: usize = 1_000;
/// Durable storage writer epoch understood by this session database implementation.
pub const CURRENT_SESSION_STORAGE_WRITER_EPOCH: u32 =
    crate::lease::CURRENT_SESSION_STORAGE_WRITER_EPOCH;
pub(crate) const LEGACY_SESSION_STORAGE_WRITER_EPOCH: u32 = 2;
#[cfg(test)]
const PREVIOUS_SESSION_STORAGE_WRITER_EPOCH: u32 = 3;
const SESSION_STORAGE_CONTRACT_ID: i32 = 1;
const SESSION_STORAGE_CONTRACT_SCHEMA_VERSION: u32 = 1;
const MODEL_CONTEXT_PROJECTION_SCHEMA_VERSION: u32 = 3;
const MODEL_CONTEXT_PROJECTION_ID: i32 = 1;
const CONTEXT_OCCUPANCY_PROJECTION_SCHEMA_VERSION: u32 = 4;
const CONTEXT_OCCUPANCY_PROJECTION_ID: i32 = 1;

/// Errors returned by Switchy-backed session database operations.
#[derive(Debug, Error)]
pub enum SessionDbError {
    /// Stored or supplied data is invalid or inconsistent, not only turn evidence.
    #[error("invalid turn evidence: {0}")]
    InvalidData(String),
    /// Database connection initialization failed.
    #[error("failed to initialize database connection: {0}")]
    Connection(#[from] switchy::database_connection::InitTursoError),
    /// Database operation failed.
    #[error(transparent)]
    Database(#[from] DatabaseError),
    /// Schema migration failed.
    #[error(transparent)]
    Migration(#[from] MigrationError),
    /// A filesystem operation failed.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Cross-process lease operation failed.
    #[error(transparent)]
    Lease(#[from] crate::lease::SessionLeaseError),
    /// Event serialization failed.
    #[error(transparent)]
    Serialize(#[from] serde_json::Error),
    /// Strict persisted event decode failed.
    #[error(transparent)]
    PersistedEvent(#[from] PersistedSessionEventError),
    /// Transient contribution envelopes cannot enter durable session storage.
    #[error("transient tool contribution {contribution_id} cannot be persisted")]
    TransientContribution { contribution_id: String },
    /// The durable model-context projection exists but is not current.
    #[error(
        "model-context projection is stale: checkpoint #{checkpoint}, canonical history ends at #{expected}"
    )]
    ModelContextProjectionStale { checkpoint: u64, expected: u64 },
    /// The durable model-context projection schema is unsupported.
    #[error("unsupported model-context projection schema version {actual}; expected {expected}")]
    ModelContextProjectionVersion { actual: u64, expected: u64 },
    /// The durable session storage writer contract is absent or unsupported.
    #[error(
        "unsupported session storage writer epoch: actual={actual:?} expected={expected}; explicit migration is required"
    )]
    WriterIncompatible { actual: Option<u64>, expected: u64 },
    /// Canonical append attempted a sequence other than the next contiguous event.
    #[error("invalid canonical append sequence: expected #{expected}, found #{actual}")]
    InvalidCanonicalAppendSequence { expected: u64, actual: u64 },
    /// Canonical event sequences cannot produce a trustworthy incremental projection.
    #[error("invalid canonical event sequence for reindex: expected #{expected}, found #{actual}")]
    InvalidCanonicalSequence { expected: u64, actual: u64 },
    /// A materialized projection does not match the canonical event tail.
    #[error(
        "session DB projection is stale: {projection} checkpoint={checkpoint:?} expected={expected}"
    )]
    ProjectionStale {
        projection: &'static str,
        checkpoint: Option<u64>,
        expected: u64,
    },
    /// A materialized projection uses an unsupported schema.
    #[error(
        "unsupported session DB projection schema: {projection} actual={actual} expected={expected}"
    )]
    ProjectionIncompatible {
        projection: &'static str,
        actual: u64,
        expected: u64,
    },
    /// A compaction marker is malformed or internally inconsistent.
    #[error("invalid context compaction marker at event #{sequence}: {message}")]
    InvalidCompactionMarker { sequence: u64, message: String },
    /// A database row did not contain the expected column/type.
    #[error("invalid session database row: missing or invalid column {column}")]
    InvalidRow { column: String },
    /// The session uses storage features this build lacks, so it may not write the session
    /// (`readable`) or may not read it at all.
    #[error(
        "session uses storage features this build does not support{}: {}",
        if *readable { " for writing" } else { "" },
        bcode_session_models::describe_missing_storage_features(features)
    )]
    RequiresStorageFeatures {
        features: Vec<bcode_session_models::RecordedStorageFeature>,
        readable: bool,
    },
    /// The write-ahead log was not emptied, so its database file cannot be copied, moved or removed.
    #[error(
        "the database log could not be emptied: another reader uses the database, its disk fails, \
         or it is damaged"
    )]
    LogNotEmptied,
    /// Session migration history is not a known clean prefix of this build's migrations.
    #[error("unsupported or inconsistent session migration history: {reason}")]
    MigrationHistoryIncompatible { reason: String },
    /// A normal bounded history read requested too many events.
    #[error("session history read limit {requested} exceeds maximum {maximum}")]
    HistoryReadLimitExceeded { requested: usize, maximum: usize },
}

impl SessionDbError {
    /// The storage features this build lacks, when that is why the operation was refused.
    #[must_use]
    pub fn missing_storage_features(&self) -> &[bcode_session_models::RecordedStorageFeature] {
        match self {
            Self::RequiresStorageFeatures { features, .. } => features,
            _ => &[],
        }
    }
}

/// Read-only compatibility classification for a session database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStorageCompatibility {
    /// The database implements this build's complete storage contract.
    Current { writer_epoch: u64 },
    /// The database is a known legacy generation that this build can migrate.
    KnownLegacy { writer_epoch: u64 },
}

impl SessionDbError {
    /// Return whether this error indicates transient ownership of the database lock, of the
    /// session lock taken around it, or of the storage gate that maintenance also takes (an I/O
    /// error saying the operation would block).
    #[must_use]
    pub fn is_lock_error(&self) -> bool {
        matches!(self, Self::Connection(error) if is_database_lock_error(error))
            || matches!(self, Self::Database(error) if is_database_lock_error(error))
            || matches!(self, Self::Lease(error) if error.is_lock_error())
            || matches!(self, Self::Io(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    }
}

/// Result type for session DB operations.
pub type SessionDbResult<T> = Result<T, SessionDbError>;

/// Diagnostic state for the durable model-context projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelContextProjectionStatus {
    /// No projection state exists, so normal reads require explicit reindex/repair.
    Missing,
    /// Projection state matches canonical history and the current schema.
    Fresh { checkpoint: u64 },
    /// Projection state trails or exceeds canonical history.
    Stale { checkpoint: u64, expected: u64 },
    /// Projection state uses an unsupported schema.
    Incompatible { actual: u64, expected: u64 },
}

/// Typed tool-run projection row stored in a per-session database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolRun {
    /// Provider/tool-call identifier.
    pub tool_call_id: String,
    /// Event sequence that requested the tool call.
    pub event_seq_start: u64,
    /// Event sequence that finished the tool call, when complete.
    pub event_seq_end: Option<u64>,
    /// Projection status, for example `running`, `complete`, or `error`.
    pub status: String,
    /// Tool name, when known.
    pub tool_name: Option<String>,
    /// Start timestamp, when known.
    pub started_at_ms: Option<u64>,
    /// Completion timestamp, when terminal and known.
    pub completed_at_ms: Option<u64>,
    /// Final output size, when recorded.
    pub output_bytes: Option<u64>,
    /// Whether the completed tool call ended in error.
    pub is_error: Option<bool>,
}

/// Projected runtime-work row stored in a per-session database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeWorkProjection {
    /// Runtime work identifier.
    pub work_id: WorkId,
    /// Event sequence that started the work.
    pub event_seq_start: u64,
    /// Event sequence that finished the work, when terminal.
    pub event_seq_end: Option<u64>,
    /// Runtime work category.
    pub kind: RuntimeWorkKind,
    /// Display label.
    pub label: String,
    /// Current status.
    pub status: RuntimeWorkStatus,
    /// Parent runtime work id, when nested.
    pub parent_work_id: Option<WorkId>,
    /// Start timestamp, when known.
    pub started_at_ms: Option<u64>,
    /// Finish timestamp, when terminal and known.
    pub finished_at_ms: Option<u64>,
    /// Latest progress or terminal message, when known.
    pub message: Option<String>,
    /// Whether the work advertised cancellation support.
    pub cancellable: bool,
}

/// Serialized form of one remembered per-model reasoning selection.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct ReasoningByModelEntry {
    provider: String,
    model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
}

/// Decode a persisted model-selection source, treating unknown values as the default.
///
/// Unknown values are treated as [`bcode_session_models::ModelSelectionSource::ConfigDefault`]
/// because a derived projection must never upgrade an unrecognized value into a sticky
/// user selection.
fn decode_model_selection_source(
    value: &str,
) -> Option<bcode_session_models::ModelSelectionSource> {
    serde_json::from_str(value).ok()
}

/// Encode a model-selection source for the session-state projection.
fn encode_model_selection_source(source: bcode_session_models::ModelSelectionSource) -> String {
    serde_json::to_string(&source).expect("model selection source serializes")
}

type ReasoningMemory = (
    std::collections::BTreeMap<
        bcode_session_models::ModelScopeKey,
        crate::state::RememberedReasoning,
    >,
    Vec<bcode_session_models::ModelScopeKey>,
);

/// Decode remembered per-model reasoning selections, preserving least-recently-updated order.
///
/// Malformed derived state decodes as empty rather than failing the read, because this projection
/// is disposable and is rebuilt incrementally from subsequent events.
fn decode_reasoning_by_model(value: &str) -> ReasoningMemory {
    let Ok(entries) = serde_json::from_str::<Vec<ReasoningByModelEntry>>(value) else {
        return ReasoningMemory::default();
    };
    let mut map = std::collections::BTreeMap::new();
    let mut order = Vec::with_capacity(entries.len());
    for entry in entries {
        let scope = bcode_session_models::ModelScopeKey::new(entry.provider, entry.model);
        order.retain(|existing: &bcode_session_models::ModelScopeKey| existing != &scope);
        map.insert(
            scope.clone(),
            crate::state::RememberedReasoning {
                effort: entry.effort,
                summary: entry.summary,
            },
        );
        order.push(scope);
    }
    (map, order)
}

/// Encode remembered per-model reasoning selections in least-recently-updated order.
fn encode_reasoning_by_model(
    memory: &std::collections::BTreeMap<
        bcode_session_models::ModelScopeKey,
        crate::state::RememberedReasoning,
    >,
    order: &[bcode_session_models::ModelScopeKey],
) -> String {
    let entries = order
        .iter()
        .filter_map(|scope| {
            memory.get(scope).map(|reasoning| ReasoningByModelEntry {
                provider: scope.provider.clone(),
                model: scope.model.clone(),
                effort: reasoning.effort.clone(),
                summary: reasoning.summary.clone(),
            })
        })
        .collect::<Vec<_>>();
    serde_json::to_string(&entries).expect("reasoning memory serializes")
}

/// Typed session-state projection row stored in a per-session database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDbState {
    /// Session id owned by this state row.
    pub session_id: SessionId,
    /// Last durable event sequence applied to the state projection.
    pub last_event_seq: u64,
    /// Current explicit/display title, if any.
    pub title: Option<String>,
    /// Explicit name, separate from generated titles.
    pub explicit_name: Option<String>,
    /// Original first-prompt title.
    pub derived_title: Option<String>,
    /// Generated title.
    pub automatic_title: Option<String>,
    /// Canonical generated-title sequence.
    pub automatic_title_source_sequence: Option<u64>,
    /// Current working directory.
    pub working_directory: std::path::PathBuf,
    /// Current agent selection, if any.
    pub current_agent: Option<String>,
    /// Current provider selection, if any.
    pub current_provider: Option<String>,
    /// Current model selection, if any.
    pub current_model: Option<String>,
    /// Why the current model became active.
    pub model_selection_source: bcode_session_models::ModelSelectionSource,
    /// Approved external credential connection selected with the current model, if any.
    pub external_auth_binding: Option<String>,
    /// Explicit provider account reference, never credential material.
    pub account_reference: Option<String>,
    /// Current reasoning effort selection, if any.
    pub reasoning_effort: Option<String>,
    /// Current reasoning summary selection, if any.
    pub reasoning_summary: Option<String>,
    /// Reasoning selections remembered per provider/model pair.
    pub reasoning_by_model: std::collections::BTreeMap<
        bcode_session_models::ModelScopeKey,
        crate::state::RememberedReasoning,
    >,
    /// Least-recently-updated ordering for `reasoning_by_model`.
    pub reasoning_by_model_order: Vec<bcode_session_models::ModelScopeKey>,
    /// Projection-updated timestamp, when known.
    pub updated_at_ms: Option<u64>,
    /// Whether the user has written at least one input; producer submissions do not count.
    pub has_user_message: bool,
    /// Latest compacted-through canonical sequence, if any.
    pub latest_compaction_sequence: Option<u64>,
    /// Session picker visibility.
    pub visibility: SessionVisibility,
    /// Immutable ordinary-session parent, independent of execution provenance.
    pub parent_id: Option<SessionId>,
    /// Background execution provenance, when applicable.
    pub execution: Option<ExecutionSessionProvenance>,
    /// Application that created the session, read from the creation event.
    ///
    /// `None` when no origin was recorded or the creation event cannot be decoded; an
    /// unreadable origin never hides or fails the session.
    pub origin: Option<bcode_session_models::SessionOrigin>,
    /// Import provenance, read from the creation prefix of an imported session.
    pub import: Option<bcode_session_models::SessionImportSummary>,
}

/// Typed transcript projection row stored in a per-session database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptItem {
    /// Monotonic transcript sequence.
    pub transcript_seq: u64,
    /// First durable event sequence covered by this item.
    pub event_seq_start: u64,
    /// Last durable event sequence covered by this item.
    pub event_seq_end: u64,
    /// UI role, for example `user`, `assistant`, or `tool`.
    pub role: String,
    /// Transcript item kind.
    pub kind: String,
    /// Projection status, for example `complete`, `running`, or `error`.
    pub status: String,
    /// Optional display content.
    pub content: Option<String>,
}

/// Generic finalized artifact reference stored in a bounded session projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalizedArtifactReference {
    /// Stable artifact identifier within the session.
    pub artifact_id: String,
    /// Plugin-owned reference key.
    pub reference_key: String,
    /// Plugin that produced the artifact.
    pub producer_plugin_id: String,
    /// Plugin-owned artifact schema identifier.
    pub schema: String,
    /// Artifact schema version.
    pub schema_version: u32,
    /// Storage URI, when the artifact is externally readable.
    pub storage_uri: Option<String>,
    /// Media type, when known.
    pub content_type: Option<String>,
    /// Referenced byte length, when known.
    pub byte_len: Option<u64>,
    /// Generic availability state supplied by the producer, when known.
    pub availability: Option<String>,
    /// Whether the producer marked this reference complete.
    pub complete: Option<bool>,
    /// Generic SHA-256 integrity digest, when supplied by the producer.
    pub checksum_sha256: Option<String>,
    /// Canonical event that finalized this reference.
    pub finalized_event_seq: u64,
}

/// One authoritative draft-session composer row stored in a catalog database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogComposerDraft {
    /// Normalized launch working directory used as the draft scope key.
    pub launch_working_directory: PathBuf,
    /// Draft text.
    pub text: String,
    /// Last update timestamp in Unix milliseconds.
    pub updated_at_ms: u64,
}

/// Result of inspecting authoritative composer drafts in a retired catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogComposerDraftInventory {
    /// The catalog predates durable composer drafts and therefore contains none.
    TableAbsent,
    /// The catalog contains the authoritative draft rows listed here.
    Rows(Vec<CatalogComposerDraft>),
}

/// Backend-agnostic handle for Bcode's global session catalog database.
///
/// Handles opened under the catalog lock hold it, shared by clones, until [`Self::close`] or
/// the last clone is dropped.
#[derive(Debug, Clone)]
pub struct GlobalSessionDb {
    db: Arc<Box<dyn Database>>,
    catalog_lock: Arc<std::sync::Mutex<Option<crate::lease::CatalogLockGuard>>>,
}

impl GlobalSessionDb {
    async fn open_observed_connection(
        path: &Path,
        metrics: MetricsRegistry,
        catalog_lock: Option<crate::lease::CatalogLockGuard>,
    ) -> SessionDbResult<Self> {
        let open_started = std::time::Instant::now();
        let db = init_turso_local_with_retry(path).await;
        DatabaseMetrics::new(metrics.clone(), "session_catalog", "turso").record(
            DatabaseOperation::Open,
            None,
            "none",
            db.is_ok(),
            u64::try_from(open_started.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        let db = db?;
        let db: Box<dyn Database> = Box::new(ObservedDatabase::new(
            db,
            metrics,
            "session_catalog",
            "turso",
        ));
        Ok(Self {
            db: Arc::new(db),
            catalog_lock: Arc::new(std::sync::Mutex::new(catalog_lock)),
        })
    }

    /// Open and initialize the global session catalog under `root`.
    ///
    /// # Errors
    ///
    /// Returns an error if the catalog cannot be opened or initialized.
    pub async fn initialize_turso_in_root(root: &Path) -> SessionDbResult<Self> {
        Self::initialize_turso_in_root_observed(root, MetricsRegistry::disabled()).await
    }

    /// Open and initialize the global catalog under `root` with observability.
    ///
    /// # Errors
    ///
    /// Returns an error if the catalog cannot be opened or initialized.
    pub async fn initialize_turso_in_root_observed(
        root: &Path,
        metrics: MetricsRegistry,
    ) -> SessionDbResult<Self> {
        let path = global_catalog_db_path(root);
        bcode_confined_fs::create_private_dir_all(root)?;
        let catalog_lock = crate::lease::acquire_catalog_lock(root)?;
        let catalog =
            Self::open_observed_connection(&path, metrics.clone(), Some(catalog_lock)).await?;
        run_global_migrations(&**catalog.db).await?;
        catalog.with_small_log(root, metrics).await
    }

    /// Open an already initialized global catalog for bounded reading without schema mutation.
    ///
    /// # Errors
    ///
    /// Returns an error if the catalog cannot be opened or does not contain the expected schema.
    pub async fn open_existing_turso_in_root(root: &Path) -> SessionDbResult<Self> {
        Self::open_existing_turso_in_root_observed(root, MetricsRegistry::disabled()).await
    }

    /// Open an already initialized global catalog with observability and no schema mutation.
    ///
    /// # Errors
    ///
    /// Returns an error if the catalog cannot be opened or does not contain the expected schema.
    pub async fn open_existing_turso_in_root_observed(
        root: &Path,
        metrics: MetricsRegistry,
    ) -> SessionDbResult<Self> {
        let path = global_catalog_db_path(root);
        if !path.exists() {
            return Err(SessionDbError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("catalog database does not exist: {}", path.display()),
            )));
        }
        let catalog = Self::open_observed_connection(
            &path,
            metrics,
            Some(crate::lease::acquire_catalog_lock(root)?),
        )
        .await?;
        catalog.verify_schema().await?;
        Ok(catalog)
    }

    /// Empty the log of the catalog under `root` before writing, if it has grown large. That takes
    /// a new connection, and the catalog stays locked.
    ///
    /// # Errors
    ///
    /// Returns an error if the log cannot be inspected or emptied, or if opening again fails.
    pub(crate) async fn with_small_log(
        self,
        root: &Path,
        metrics: MetricsRegistry,
    ) -> SessionDbResult<Self> {
        let path = global_catalog_db_path(root);
        let Self { db, catalog_lock } = self;
        if let Some(db) = crate::db_close::empty_large_log(db, &path).await? {
            return Ok(Self { db, catalog_lock });
        }
        let reopened = Self::open_observed_connection(&path, metrics, None).await?;
        Ok(Self {
            db: reopened.db,
            catalog_lock,
        })
    }

    async fn verify_schema(&self) -> SessionDbResult<()> {
        for table in ["sessions", "composer_drafts"] {
            if !self.db.table_exists(table).await? {
                return Err(SessionDbError::MigrationHistoryIncompatible {
                    reason: format!("global catalog is missing required table {table}"),
                });
            }
        }
        // Table existence alone is not compatibility: current writers require these
        // columns even when an older catalog has the same table names. Validate without
        // reading rows or mutating/migrating derived state.
        for column in ["session_id", "parent_id", "db_path", "updated_at_ms"] {
            if !self.db.column_exists("sessions", column).await? {
                return Err(SessionDbError::MigrationHistoryIncompatible {
                    reason: format!(
                        "global catalog lacks required column {column}; explicit catalog maintenance required"
                    ),
                });
            }
        }
        Ok(())
    }

    /// Open the global session catalog database under `root` and apply cheap schema migrations.
    ///
    /// # Errors
    ///
    /// Returns an error if the catalog DB cannot be opened or migrated.
    pub async fn open_turso_in_root(root: &Path) -> SessionDbResult<Self> {
        Self::open_turso_in_root_observed(root, MetricsRegistry::disabled()).await
    }

    /// Open the global catalog under `root` with centralized observability.
    ///
    /// # Errors
    ///
    /// Returns an error if the catalog DB cannot be opened or migrated.
    pub async fn open_turso_in_root_observed(
        root: &Path,
        metrics: MetricsRegistry,
    ) -> SessionDbResult<Self> {
        let path = global_catalog_db_path(root);
        Self::open_turso_observed(&path, metrics).await
    }

    /// Open the global session catalog database at `path` and apply cheap schema migrations.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * the Turso connection cannot be opened after bounded lock retries
    /// * schema migrations fail
    pub async fn open_turso(path: &Path) -> SessionDbResult<Self> {
        Self::open_turso_observed(path, MetricsRegistry::disabled()).await
    }

    /// Open the global catalog with centralized database observability.
    ///
    /// # Errors
    ///
    /// Returns an error if the catalog DB cannot be opened or migrated.
    pub async fn open_turso_observed(
        path: &Path,
        metrics: MetricsRegistry,
    ) -> SessionDbResult<Self> {
        let root = path.parent().unwrap_or_else(|| Path::new("."));
        bcode_confined_fs::create_private_dir_all(root)?;
        let catalog_lock = crate::lease::acquire_catalog_lock(root)?;
        let catalog = Self::open_observed_connection(path, metrics, Some(catalog_lock)).await?;
        run_global_migrations(&**catalog.db).await?;
        Ok(catalog)
    }

    /// Open an existing catalog at an arbitrary path for explicit maintenance that already owns
    /// the applicable catalog lock. This path never runs schema migrations.
    ///
    /// # Errors
    ///
    /// Returns an error if the catalog cannot be opened or lacks the expected schema.
    pub async fn open_existing_turso_without_catalog_lock(path: &Path) -> SessionDbResult<Self> {
        if !path.exists() {
            return Err(SessionDbError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("catalog database does not exist: {}", path.display()),
            )));
        }
        let catalog =
            Self::open_observed_connection(path, MetricsRegistry::disabled(), None).await?;
        catalog.verify_schema().await?;
        Ok(catalog)
    }

    /// Open an existing retired catalog at an arbitrary path for explicit maintenance that already
    /// owns the applicable catalog lock. This path never runs schema migrations and accepts
    /// catalogs that predate durable composer drafts.
    ///
    /// # Errors
    ///
    /// Returns an error if the catalog cannot be opened or lacks its baseline catalog schema.
    pub async fn open_retired_turso_without_catalog_lock(path: &Path) -> SessionDbResult<Self> {
        if !path.exists() {
            return Err(SessionDbError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("catalog database does not exist: {}", path.display()),
            )));
        }
        let catalog =
            Self::open_observed_connection(path, MetricsRegistry::disabled(), None).await?;
        if !catalog.db.table_exists("sessions").await? {
            return Err(SessionDbError::MigrationHistoryIncompatible {
                reason: "global catalog is missing required table sessions".to_owned(),
            });
        }
        Ok(catalog)
    }

    /// Open an existing catalog only to look at it. One of an earlier version is not migrated, but
    /// must be able to be: the next ordinary open does that.
    ///
    /// # Errors
    ///
    /// * The catalog does not exist, cannot be opened, or has no sessions table
    /// * An ordinary open could not migrate it, as when a migration was left in progress
    pub(crate) async fn open_turso_for_diagnosis(path: &Path) -> SessionDbResult<Self> {
        let catalog = Self::open_retired_turso_without_catalog_lock(path).await?;
        global_migration_runner()
            .with_strategy(ExecutionStrategy::DryRun)
            .run(&**catalog.db)
            .await?;
        Ok(catalog)
    }

    /// Inspect authoritative composer drafts without mutating a retired catalog.
    ///
    /// # Errors
    ///
    /// Returns an error if schema inspection or draft-row reading fails.
    pub async fn retired_composer_draft_inventory(
        &self,
    ) -> SessionDbResult<CatalogComposerDraftInventory> {
        if !self.db.table_exists("composer_drafts").await? {
            return Ok(CatalogComposerDraftInventory::TableAbsent);
        }
        self.list_draft_session_composer_drafts()
            .await
            .map(CatalogComposerDraftInventory::Rows)
    }

    /// Open the global session catalog database at `path` without acquiring the catalog lock.
    ///
    /// This is intended for maintenance code that already holds the catalog lock or is running in
    /// dry-run diagnostic mode.
    ///
    /// # Errors
    ///
    /// Returns an error if the Turso connection cannot be opened or schema migrations fail.
    pub async fn open_turso_without_catalog_lock(path: &Path) -> SessionDbResult<Self> {
        let catalog =
            Self::open_observed_connection(path, MetricsRegistry::disabled(), None).await?;
        run_global_migrations(&**catalog.db).await?;
        Ok(catalog)
    }

    /// Return whether the underlying abstract database has completed terminal close.
    ///
    /// # Errors
    ///
    /// Returns an error when the probe operation fails for a reason other than terminal close.
    pub async fn is_closed(&self) -> SessionDbResult<bool> {
        match self.db.check_connection().await {
            Ok(()) => Ok(false),
            Err(error) if error.is_connection_error() => Ok(true),
            Err(error) => Err(error.into()),
        }
    }

    /// Close the global catalog and release its connection and lock.
    ///
    /// After an incomplete checkpoint, a clone of this handle keeps both until it is dropped.
    ///
    /// # Errors
    ///
    /// Returns an error if backend-specific graceful shutdown fails. An incomplete checkpoint is an
    /// outcome that says nothing about the data (see [`DatabaseClose::CheckpointIncomplete`]).
    pub async fn close(self) -> SessionDbResult<DatabaseClose> {
        let closed = crate::db_close::close(&**self.db).await?;
        if closed == DatabaseClose::CheckpointIncomplete {
            tracing::warn!(
                "the checkpoint at the close of the catalog did not complete, for an unknown \
                 reason; usually another reader uses it"
            );
            // Only the last handle ends the connection, and the lock must not go before it.
            return Ok(closed);
        }
        self.catalog_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        Ok(closed)
    }

    /// Close the global catalog once its log is empty, so that its file can be removed.
    ///
    /// # Errors
    ///
    /// Returns [`SessionDbError::LogNotEmptied`] if the checkpoint did not complete, and an error
    /// if backend-specific graceful shutdown fails.
    pub async fn close_with_empty_log(self) -> SessionDbResult<()> {
        let Self { db, catalog_lock } = self;
        let closed = crate::db_close::close_with_empty_log(db).await;
        // The lock must not go before the last connection.
        drop(catalog_lock);
        closed
    }

    async fn upsert_session_on(
        db: &dyn Database,
        summary: &SessionSummary,
        db_path: &Path,
    ) -> SessionDbResult<()> {
        let existing = db
            .select("sessions")
            .columns(&["session_id", "updated_at_ms"])
            .where_eq("session_id", summary.id.to_string())
            .execute_first(db)
            .await?;
        if existing.as_ref().is_some_and(|row| {
            optional_i64(row, "updated_at_ms")
                .map(i64_to_u64)
                .is_some_and(|updated_at_ms| updated_at_ms > summary.updated_at_ms)
        }) {
            return Ok(());
        }
        let title = summary.name.clone();
        let working_directory = summary.working_directory.to_string_lossy().to_string();
        let db_path = db_path.to_string_lossy().to_string();
        if existing.is_some() {
            db.update("sessions")
                .value("parent_id", summary.parent_id.map(|id| id.to_string()))
                .value("db_path", db_path)
                .value("title", title)
                .value("working_directory", working_directory)
                .value("created_at_ms", seq_to_value(summary.created_at_ms))
                .value("updated_at_ms", seq_to_value(summary.updated_at_ms))
                .value("state", "active")
                .value("projection_status", "fresh")
                .where_eq("session_id", summary.id.to_string())
                .execute(db)
                .await?;
        } else {
            db.insert("sessions")
                .value("parent_id", summary.parent_id.map(|id| id.to_string()))
                .value("session_id", summary.id.to_string())
                .value("db_path", db_path)
                .value("title", title)
                .value("working_directory", working_directory)
                .value("created_at_ms", seq_to_value(summary.created_at_ms))
                .value("updated_at_ms", seq_to_value(summary.updated_at_ms))
                .value("state", "active")
                .value("projection_status", "fresh")
                .execute(db)
                .await?;
        }
        Ok(())
    }

    /// Apply deletions and latest summary rows atomically in one catalog transaction.
    ///
    /// # Errors
    ///
    /// Returns an error if the transaction cannot begin, a row cannot be changed, rollback fails,
    /// or commit fails.
    pub async fn apply_catalog_batch(
        &self,
        root: &Path,
        summaries: &[SessionSummary],
        deleted: impl IntoIterator<Item = SessionId>,
    ) -> SessionDbResult<()> {
        let transaction = self.db.begin_transaction().await?;
        configure_turso_connection(&*transaction).await?;
        let result = async {
            for session_id in deleted {
                transaction
                    .delete("sessions")
                    .where_eq("session_id", session_id.to_string())
                    .execute(&*transaction)
                    .await?;
            }
            for summary in summaries {
                Self::upsert_session_on(&*transaction, summary, &session_db_path(root, summary.id))
                    .await?;
            }
            Ok::<(), SessionDbError>(())
        }
        .await;
        if let Err(error) = result {
            transaction.rollback().await?;
            return Err(error);
        }
        transaction.commit().await?;
        Ok(())
    }

    /// Upsert the latest catalog rows in one transaction.
    ///
    /// Older summaries are ignored so delayed writers cannot regress catalog metadata.
    ///
    /// # Errors
    ///
    /// Returns an error if the transaction cannot begin, a row cannot be written, or commit fails.
    pub async fn upsert_sessions(
        &self,
        root: &Path,
        summaries: &[SessionSummary],
    ) -> SessionDbResult<()> {
        self.apply_catalog_batch(root, summaries, std::iter::empty())
            .await
    }

    /// Remove a session catalog row.
    ///
    /// # Errors
    ///
    /// Returns an error if the delete fails.
    pub async fn delete_session(&self, session_id: SessionId) -> SessionDbResult<()> {
        self.db
            .delete("sessions")
            .where_eq("session_id", session_id.to_string())
            .execute(&**self.db)
            .await?;
        Ok(())
    }

    /// Read all global catalog session rows.
    ///
    /// # Errors
    ///
    /// Returns an error if the query or row conversion fails.
    pub async fn list_sessions(&self) -> SessionDbResult<Vec<SessionSummary>> {
        self.db
            .select("sessions")
            .columns(&[
                "session_id",
                "title",
                "working_directory",
                "created_at_ms",
                "updated_at_ms",
            ])
            .sort("updated_at_ms", SortDirection::Desc)
            .execute(&**self.db)
            .await?
            .iter()
            .map(session_summary_from_catalog_row)
            .collect()
    }

    /// Read a bounded page of disposable catalog summaries in session-ID order.
    ///
    /// Pass the last returned ID as `after` to continue. Pages contain at most 256
    /// rows; a zero limit returns no rows. These summaries confer no canonical
    /// validity or ownership authority. Concurrent changes require reconciliation
    /// by the caller; separate pages do not form a database snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error if the query or row conversion fails.
    pub async fn list_sessions_page(
        &self,
        after: Option<SessionId>,
        limit: usize,
    ) -> SessionDbResult<Vec<SessionSummary>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.db
            .select("sessions")
            .columns(&[
                "session_id",
                "title",
                "working_directory",
                "created_at_ms",
                "updated_at_ms",
            ])
            .where_gt(
                "session_id",
                after.map_or_else(String::new, |id| id.to_string()),
            )
            .sort("session_id", SortDirection::Asc)
            .limit(limit.min(256))
            .execute(&**self.db)
            .await?
            .iter()
            .map(session_summary_from_catalog_row)
            .collect()
    }

    /// Read a window of at most 256 activity-ordered candidates using a keyset boundary.
    /// Equal keys may be included when merging a later readable location.
    ///
    /// # Errors
    /// Returns query or row conversion errors without migrating the catalog.
    pub async fn list_sessions_activity_page(
        &self,
        after: Option<bcode_session_models::SessionCatalogPosition>,
        include_boundary: bool,
        limit: usize,
    ) -> SessionDbResult<Vec<SessionSummary>> {
        use switchy::database::query::{
            where_and, where_eq, where_gt, where_gte, where_lt, where_or,
        };
        let mut query = self.db.select("sessions").columns(&[
            "session_id",
            "title",
            "working_directory",
            "created_at_ms",
            "updated_at_ms",
        ]);
        if let Some(after) = after {
            let identity: Box<dyn switchy::database::query::BooleanExpression> = if include_boundary
            {
                Box::new(where_gte("session_id", after.id.to_string()))
            } else {
                Box::new(where_gt("session_id", after.id.to_string()))
            };
            query = query.filter(Box::new(where_or(vec![
                Box::new(where_lt("updated_at_ms", seq_to_value(after.updated_at_ms))),
                Box::new(where_and(vec![
                    Box::new(where_eq("updated_at_ms", seq_to_value(after.updated_at_ms))),
                    Box::new(where_lt("created_at_ms", seq_to_value(after.created_at_ms))),
                ])),
                Box::new(where_and(vec![
                    Box::new(where_eq("updated_at_ms", seq_to_value(after.updated_at_ms))),
                    Box::new(where_eq("created_at_ms", seq_to_value(after.created_at_ms))),
                    identity,
                ])),
            ])));
        }
        query
            .sort("updated_at_ms", SortDirection::Desc)
            .sort("created_at_ms", SortDirection::Desc)
            .sort("session_id", SortDirection::Asc)
            .limit(limit.min(256))
            .execute(&**self.db)
            .await?
            .iter()
            .map(session_summary_from_catalog_row)
            .collect()
    }

    /// Read at most 129 indexed direct-child identities; rows remain disposable candidates.
    ///
    /// # Errors
    /// Returns an error for missing/incompatible catalog schema or malformed identities.
    pub async fn child_session_ids_page(
        &self,
        parent: SessionId,
        after: Option<SessionId>,
        limit: usize,
    ) -> SessionDbResult<Vec<SessionId>> {
        self.db
            .select("sessions")
            .columns(&["session_id"])
            .where_eq("parent_id", parent.to_string())
            .where_gt(
                "session_id",
                after.map_or_else(String::new, |id| id.to_string()),
            )
            .sort("session_id", SortDirection::Asc)
            .limit(limit.min(129))
            .execute(&**self.db)
            .await?
            .iter()
            .map(|row| {
                required_string(row, "session_id")?.parse().map_err(|_| {
                    SessionDbError::InvalidRow {
                        column: "session_id".into(),
                    }
                })
            })
            .collect()
    }

    /// Return every authoritative draft-session composer row.
    ///
    /// # Errors
    ///
    /// Returns an error if the query or row conversion fails.
    pub async fn list_draft_session_composer_drafts(
        &self,
    ) -> SessionDbResult<Vec<CatalogComposerDraft>> {
        self.db
            .select("composer_drafts")
            .columns(&["scope_key", "text", "updated_at_ms"])
            .where_eq("scope_kind", "draft_session")
            .execute(&**self.db)
            .await?
            .iter()
            .map(|row| {
                Ok(CatalogComposerDraft {
                    launch_working_directory: PathBuf::from(required_string(row, "scope_key")?),
                    text: required_string(row, "text")?,
                    updated_at_ms: i64_to_u64(required_i64(row, "updated_at_ms")?),
                })
            })
            .collect()
    }

    /// Return a complete launch-directory-scoped draft-session composer row.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails or the row is malformed.
    pub async fn draft_session_composer_draft_record(
        &self,
        launch_working_directory: &Path,
    ) -> SessionDbResult<Option<CatalogComposerDraft>> {
        let scope_key = launch_working_directory.to_string_lossy().to_string();
        self.db
            .select("composer_drafts")
            .columns(&["scope_key", "text", "updated_at_ms"])
            .where_eq("scope_kind", "draft_session")
            .where_eq("scope_key", scope_key)
            .execute_first(&**self.db)
            .await?
            .as_ref()
            .map(|row| {
                Ok(CatalogComposerDraft {
                    launch_working_directory: PathBuf::from(required_string(row, "scope_key")?),
                    text: required_string(row, "text")?,
                    updated_at_ms: i64_to_u64(required_i64(row, "updated_at_ms")?),
                })
            })
            .transpose()
    }

    /// Return a launch-directory-scoped draft-session composer draft.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails or the row is malformed.
    pub async fn draft_session_composer_draft(
        &self,
        launch_working_directory: &Path,
    ) -> SessionDbResult<Option<String>> {
        let scope_key = launch_working_directory.to_string_lossy().to_string();
        let row = self
            .db
            .select("composer_drafts")
            .columns(&["text"])
            .where_eq("scope_kind", "draft_session")
            .where_eq("scope_key", scope_key)
            .execute_first(&**self.db)
            .await?;
        row.as_ref()
            .map(|row| required_string(row, "text"))
            .transpose()
    }

    /// Upsert or clear a launch-directory-scoped draft-session composer draft.
    ///
    /// Non-empty text is ignored unless `updated_at_ms` is newer than the stored draft's.
    ///
    /// # Errors
    ///
    /// Returns an error if the write fails.
    pub async fn set_draft_session_composer_draft(
        &self,
        launch_working_directory: &Path,
        text: &str,
        updated_at_ms: u64,
    ) -> SessionDbResult<()> {
        let scope_key = launch_working_directory.to_string_lossy().to_string();
        if text.is_empty() {
            self.db
                .delete("composer_drafts")
                .where_eq("scope_kind", "draft_session")
                .where_eq("scope_key", scope_key)
                .execute(&**self.db)
                .await?;
            return Ok(());
        }
        let existing = self
            .db
            .select("composer_drafts")
            .columns(&["scope_key", "updated_at_ms"])
            .where_eq("scope_kind", "draft_session")
            .where_eq("scope_key", scope_key.clone())
            .execute_first(&**self.db)
            .await?;
        if existing.as_ref().is_some_and(|row| {
            optional_i64(row, "updated_at_ms")
                .map(i64_to_u64)
                .is_some_and(|existing_updated_at_ms| existing_updated_at_ms >= updated_at_ms)
        }) {
            return Ok(());
        }
        if existing.is_some() {
            self.db
                .update("composer_drafts")
                .value("launch_working_directory", scope_key.clone())
                .value("text", text.to_owned())
                .value("updated_at_ms", seq_to_value(updated_at_ms))
                .where_eq("scope_kind", "draft_session")
                .where_eq("scope_key", scope_key)
                .execute(&**self.db)
                .await?;
        } else {
            self.db
                .insert("composer_drafts")
                .value("scope_kind", "draft_session")
                .value("scope_key", scope_key.clone())
                .value("launch_working_directory", scope_key)
                .value("text", text.to_owned())
                .value("updated_at_ms", seq_to_value(updated_at_ms))
                .execute(&**self.db)
                .await?;
        }
        Ok(())
    }

    /// Return the underlying database trait object.
    #[must_use]
    pub fn database(&self) -> &dyn Database {
        &**self.db
    }
}

pub type SessionMigrationProgressCallback =
    Arc<dyn Fn(bcode_session_models::SessionMigrationProgress) + Send + Sync>;

/// Backend-agnostic handle for one isolated session database.
#[derive(Debug, Clone)]
pub struct SessionDb {
    session_id: SessionId,
    pub(crate) db: Arc<Box<dyn Database>>,
}

#[cfg(test)]
fn test_migration_policy_callbacks() -> bcode_session_migration_target::MigrationPolicyCallbacks {
    bcode_session_migration_target::MigrationPolicyCallbacks {
        normalize: Arc::new(|row| {
            let event = serde_json::from_str::<SessionEvent>(&row.payload)
                .map_err(|error| error.to_string())?;
            Ok(bcode_session_migration_target::NormalizedCanonicalRow {
                event,
                metric_counter: None,
                historical_source: None,
                retired_known: false,
            })
        }),
        build_receipt: Arc::new(|facts| {
            let source_writer_epoch =
                u32::try_from(facts.source_writer_epoch).map_err(|error| error.to_string())?;
            Ok(bcode_session_migration_target::MigrationReceipt {
                operation_id: facts
                    .operation_id
                    .unwrap_or_else(|| "explicit-maintenance".to_owned()),
                session_id: facts.session_id,
                source_writer_epoch,
                target_writer_epoch: CURRENT_SESSION_STORAGE_WRITER_EPOCH,
                migration_step_ids: vec!["test-current-materialization".to_owned()],
                source_event_count: facts.event_count,
                source_event_tail: facts.event_tail,
                source_payload_digest_sha256: facts.replay.source_payload_digest_sha256,
                target_event_count: facts.event_count,
                target_event_tail: facts.event_tail,
                target_payload_digest_sha256: facts.target_payload_digest_sha256,
                converted_events: facts.replay.converted_events,
                retired_known_events: facts.replay.retired_known_events,
                completed_at_ms: facts.completed_at_ms,
            })
        }),
    }
}

fn runtime_work_metadata_bytes(row: &switchy::database::Row) -> SessionDbResult<usize> {
    let mut bytes = 128_usize;
    for column in [
        "work_id",
        "kind",
        "label",
        "status",
        "parent_work_id",
        "message",
    ] {
        let length = match row.get(column) {
            Some(DatabaseValue::Null) if matches!(column, "parent_work_id" | "message") => 0,
            Some(_) => required_i64(row, column)?,
            None => {
                return Err(SessionDbError::InvalidRow {
                    column: column.to_owned(),
                });
            }
        };
        let length = usize::try_from(length)
            .map_err(|_| std::io::Error::other("invalid runtime work length"))?;
        bytes = bytes
            .checked_add(length)
            .ok_or_else(|| std::io::Error::other("runtime work length overflow"))?;
    }
    Ok(bytes)
}

/// Join pages of messages and of queued work, which has a table of its own, in acceptance order.
fn merge_queued_work(
    mut records: Vec<bcode_session_models::SubmissionRecord>,
    work: Vec<bcode_session_models::SubmissionRecord>,
    limit: usize,
) -> Vec<bcode_session_models::SubmissionRecord> {
    if !work.is_empty() {
        records.extend(work);
        records.sort_by_key(|record| record.receipt.accepted_event_sequence);
        records.truncate(limit.min(256));
    }
    records
}

impl SessionDb {
    /// Open an existing session database without applying migrations or rebuilding projections.
    ///
    /// This is the normal runtime/read path. It fails when the database file does not exist and
    /// never creates parent directories, runs DDL, or replays canonical events.
    ///
    /// # Errors
    ///
    /// Returns an error if the database does not exist or cannot be opened.
    pub async fn open_existing_turso_in_root(
        session_id: SessionId,
        root: &Path,
    ) -> SessionDbResult<Self> {
        Self::open_existing_turso_in_root_observed(session_id, root, MetricsRegistry::disabled())
            .await
    }

    /// Open an existing session database without mutation, with observability.
    ///
    /// # Errors
    ///
    /// Returns an error if the database does not exist or cannot be opened.
    pub async fn open_existing_turso_in_root_observed(
        session_id: SessionId,
        root: &Path,
        metrics: MetricsRegistry,
    ) -> SessionDbResult<Self> {
        let path = session_db_path(root, session_id);
        Self::open_existing_turso_observed(session_id, &path, metrics).await
    }

    /// Initialize a new session database with the complete current schema.
    ///
    /// # Errors
    ///
    /// Returns an error if the database already exists, cannot be created, or migrations fail.
    pub async fn initialize_turso_in_root(
        session_id: SessionId,
        root: &Path,
    ) -> SessionDbResult<Self> {
        let path = session_db_path(root, session_id);
        if path.exists() {
            return Err(SessionDbError::Io(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("session database already exists at {}", path.display()),
            )));
        }
        if let Some(parent) = path.parent() {
            bcode_confined_fs::create_private_dir_all(parent)?;
        }
        Self::initialize_turso_observed(session_id, &path, MetricsRegistry::disabled()).await
    }

    pub(crate) async fn open_runtime_turso_in_root_observed(
        session_id: SessionId,
        root: &Path,
        metrics: MetricsRegistry,
    ) -> SessionDbResult<Self> {
        let db =
            Self::open_existing_turso_in_root_observed(session_id, root, metrics.clone()).await?;
        // A write open catches up the extension projections an older build left behind.
        db.upgrade_storage_on_load().await?;
        db.validate_write_readiness().await?;
        db.with_small_log(root, metrics).await
    }

    /// Empty the log of this session under `root` before writing, if it has grown large. That takes
    /// a new connection.
    ///
    /// # Errors
    ///
    /// Returns an error if the log cannot be inspected or emptied, or if opening again fails.
    pub(crate) async fn with_small_log(
        self,
        root: &Path,
        metrics: MetricsRegistry,
    ) -> SessionDbResult<Self> {
        let Self { session_id, db } = self;
        let path = session_db_path(root, session_id);
        match crate::db_close::empty_large_log(db, &path).await? {
            Some(db) => Ok(Self { session_id, db }),
            None => Self::open_existing_turso_in_root_observed(session_id, root, metrics).await,
        }
    }

    pub(crate) async fn initialize_turso_in_root_observed(
        session_id: SessionId,
        root: &Path,
        metrics: MetricsRegistry,
    ) -> SessionDbResult<Self> {
        let path = session_db_path(root, session_id);
        if path.exists() {
            return Err(SessionDbError::Io(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("session database already exists at {}", path.display()),
            )));
        }
        if let Some(parent) = path.parent() {
            bcode_confined_fs::create_private_dir_all(parent)?;
        }
        Self::initialize_turso_observed(session_id, &path, metrics).await
    }

    /// Explicitly migrate an existing database while exclusive maintenance and write guards are
    /// held.
    ///
    /// # Errors
    ///
    /// Returns an error if the database cannot be opened, migrated, or reprojected.
    #[cfg(test)]
    pub(crate) async fn migrate_turso_in_root(
        session_id: SessionId,
        root: &Path,
        maintenance: &crate::lease::SessionMaintenanceGuard,
        write: &crate::lease::SessionWriteGuard,
    ) -> SessionDbResult<Self> {
        Self::migrate_turso_in_root_observed(
            session_id,
            root,
            maintenance,
            write,
            MetricsRegistry::disabled(),
            None,
        )
        .await
    }

    /// Explicitly migrate an existing database with observability.
    ///
    /// # Errors
    ///
    /// Returns an error if the database cannot be opened, migrated, or reprojected.
    #[cfg(test)]
    pub(crate) async fn migrate_turso_in_root_observed(
        session_id: SessionId,
        root: &Path,
        maintenance: &crate::lease::SessionMaintenanceGuard,
        write: &crate::lease::SessionWriteGuard,
        metrics: MetricsRegistry,
        progress: Option<SessionMigrationProgressCallback>,
    ) -> SessionDbResult<Self> {
        Self::migrate_turso_in_root_observed_with_operation(
            session_id,
            root,
            maintenance,
            write,
            metrics,
            progress,
            None,
            test_migration_policy_callbacks(),
        )
        .await
    }

    /// Execute migration through the policy-free current target transaction.
    ///
    /// # Errors
    ///
    /// Returns an error when opening, migration-target execution, commit, or checkpointing fails.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    pub async fn migrate_turso_in_root_observed_with_operation(
        session_id: SessionId,
        root: &Path,
        maintenance: &crate::lease::SessionMaintenanceGuard,
        write: &crate::lease::SessionWriteGuard,
        metrics: MetricsRegistry,
        progress: Option<SessionMigrationProgressCallback>,
        operation_id: Option<bcode_session_models::SessionOpenOperationId>,
        policy: bcode_session_migration_target::MigrationPolicyCallbacks,
    ) -> SessionDbResult<Self> {
        Self::migrate_turso_in_root_observed_with_fault(
            session_id,
            root,
            maintenance,
            write,
            metrics,
            progress,
            operation_id,
            policy,
            MigrationFaultPhase::Disabled,
        )
        .await
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    async fn migrate_turso_in_root_observed_with_fault(
        session_id: SessionId,
        root: &Path,
        _maintenance: &crate::lease::SessionMaintenanceGuard,
        _write: &crate::lease::SessionWriteGuard,
        metrics: MetricsRegistry,
        progress: Option<SessionMigrationProgressCallback>,
        operation_id: Option<bcode_session_models::SessionOpenOperationId>,
        policy: bcode_session_migration_target::MigrationPolicyCallbacks,
        fault: MigrationFaultPhase,
    ) -> SessionDbResult<Self> {
        let path = session_db_path(root, session_id);
        let db = Self::open_existing_turso_observed(session_id, &path, metrics.clone()).await?;
        let result = async {
            let source_writer_epoch = db.storage_writer_epoch().await?;
            #[cfg(test)]
            abort_at_migration_crash_boundary("before_transaction");
            #[cfg(test)]
            abort_at_migration_crash_boundary("transaction_start");
            let tx = db.db.begin_transaction().await?;
            let preparation = async {
                configure_turso_connection(&*tx).await?;
                let mut target = SessionMigrationTarget::new(&*tx, &metrics);
                report_migration_stage(
                    progress.as_ref(),
                    bcode_session_models::SessionMigrationStage::PreparingSchema,
                    "Preparing session storage schema",
                );
                let schema_timer = metrics.timer();
                target.materialize_current_schema().await?;
                metrics.record_histogram(
                    "session.migration.schema_duration_ms",
                    schema_timer.elapsed_ms(),
                );
                let migration_outcome = migrate_session_storage(
                    &mut target,
                    session_id,
                    &metrics,
                    progress.as_ref(),
                    &policy.normalize,
                    fault,
                )
                .await?;
                let receipt = build_target_migration_receipt(
                    &*tx,
                    session_id,
                    source_writer_epoch,
                    operation_id,
                    &migration_outcome,
                    &policy.build_receipt,
                )
                .await?;
                inject_migration_fault(fault, MigrationFaultPhase::Receipt)?;
                target.persist_migration_receipt(&receipt).await?;
                #[cfg(test)]
                abort_at_migration_crash_boundary("before_epoch_update");
                inject_migration_fault(fault, MigrationFaultPhase::WriterEpochFinalization)?;
                if CURRENT_SESSION_STORAGE_WRITER_EPOCH == 0 {
                    return Err(SessionDbError::MigrationHistoryIncompatible {
                        reason: "current writer epoch must be non-zero".to_owned(),
                    });
                }
                target.finalize_writer_contract().await?;
                #[cfg(test)]
                abort_at_migration_crash_boundary("after_epoch_update_before_commit");
                validate_storage_writer_contract(&*tx).await?;
                Ok::<(), SessionDbError>(())
            }
            .await;
            if let Err(error) = preparation {
                // Do not let async transaction Drop race maintenance-guard release.
                tx.rollback().await?;
                return Err(error);
            }
            #[cfg(test)]
            abort_at_migration_crash_boundary("during_transaction");
            report_migration_stage(
                progress.as_ref(),
                bcode_session_models::SessionMigrationStage::Committing,
                "Committing session migration",
            );
            let commit_timer = metrics.timer();
            tx.commit().await?;
            #[cfg(test)]
            abort_at_migration_crash_boundary("after_commit");
            #[cfg(test)]
            abort_at_migration_crash_boundary("post_commit_checkpoint");
            metrics.record_histogram(
                "session.migration.commit_duration_ms",
                commit_timer.elapsed_ms(),
            );
            Ok::<(), SessionDbError>(())
        }
        .await;
        // Failed preparation has already awaited transaction rollback. This connection is
        // local and has never escaped: dropping it releases its handles without invoking
        // `Database::close`, whose checkpoint would rewrite the pre-existing DB/WAL even
        // when the migration rolled back. Preserve the original failure as well.
        result?;
        // The log keeps the commit until the caller closes. A checkpoint here would make that close
        // the second one of the connection (see `db_close::close`).
        Ok(db)
    }

    /// Open one session database under `root`, initializing only when it does not yet exist.
    ///
    /// # Errors
    ///
    /// Returns an error if the session directory cannot be created, the database cannot be
    /// opened, or schema migrations fail.
    pub async fn open_turso_in_root(session_id: SessionId, root: &Path) -> SessionDbResult<Self> {
        Self::open_turso_in_root_observed(session_id, root, MetricsRegistry::disabled()).await
    }

    /// Open one session database under `root` with centralized observability.
    ///
    /// # Errors
    ///
    /// Returns an error if the database cannot be opened or migrated.
    pub async fn open_turso_in_root_observed(
        session_id: SessionId,
        root: &Path,
        metrics: MetricsRegistry,
    ) -> SessionDbResult<Self> {
        let path = session_db_path(root, session_id);
        if path.exists() {
            Self::open_existing_turso_observed(session_id, &path, metrics).await
        } else {
            if let Some(parent) = path.parent() {
                bcode_confined_fs::create_private_dir_all(parent)?;
            }
            Self::initialize_turso_observed(session_id, &path, metrics).await
        }
    }

    /// Open an existing database at `path` without applying migrations, or initialize a new one.
    ///
    /// # Errors
    ///
    /// Returns an error if the database cannot be opened or initialized.
    pub async fn open_turso(session_id: SessionId, path: &Path) -> SessionDbResult<Self> {
        if path.exists() {
            Self::open_existing_turso_observed(session_id, path, MetricsRegistry::disabled()).await
        } else {
            Self::initialize_turso_observed(session_id, path, MetricsRegistry::disabled()).await
        }
    }

    async fn open_existing_turso_observed(
        session_id: SessionId,
        path: &Path,
        metrics: MetricsRegistry,
    ) -> SessionDbResult<Self> {
        if !path.exists() {
            return Err(SessionDbError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("session database does not exist at {}", path.display()),
            )));
        }
        let path = crate::db_path::resolve_existing_session_db(path)?;
        Self::connect_turso_observed(session_id, &path, metrics).await
    }

    async fn initialize_turso_observed(
        session_id: SessionId,
        path: &Path,
        metrics: MetricsRegistry,
    ) -> SessionDbResult<Self> {
        let db = Self::connect_turso_observed(session_id, path, metrics).await?;
        let stage_timer = crate::child_creation_observation::timer(
            session_id,
            crate::child_creation_observation::ChildCreationStage::SchemaInitialization,
        );
        // A new database takes every schema migration in one transaction: committed one at a
        // time (each with its tracking-row updates), they cost hundreds of synchronous log
        // flushes, seconds on an ordinary disk, before the first event. All or none apply, so
        // an interrupted initialization leaves no partly migrated schema behind.
        let tx = db.db.begin_transaction().await?;
        // Keep migration runner state on the heap while polling the synchronous
        // database compiler through nested session-creation futures.
        match Box::pin(run_session_migrations(&*tx)).await {
            Ok(()) => tx.commit().await?,
            Err(error) => {
                let _ = tx.rollback().await;
                return Err(error.into());
            }
        }
        drop(stage_timer);
        let stage_timer = crate::child_creation_observation::timer(
            session_id,
            crate::child_creation_observation::ChildCreationStage::StorageContract,
        );
        initialize_current_storage_contract(&**db.db).await?;
        // A new session starts with every schema step and extension projection this build
        // maintains, checkpointed before its first event.
        crate::storage_upgrade::apply_schema_steps(&**db.db, crate::storage_upgrade::SCHEMA_STEPS)
            .await?;
        crate::storage_upgrade::catch_up_extension_projections(
            &**db.db,
            session_id,
            crate::storage_upgrade::EXTENSION_PROJECTIONS,
            crate::storage_upgrade::CATCH_UP_PAGE_EVENTS,
        )
        .await?;
        drop(stage_timer);
        Ok(db)
    }

    async fn connect_turso_observed(
        session_id: SessionId,
        path: &Path,
        metrics: MetricsRegistry,
    ) -> SessionDbResult<Self> {
        let stage_timer = crate::child_creation_observation::timer(
            session_id,
            crate::child_creation_observation::ChildCreationStage::DatabaseConnect,
        );
        let open_started = std::time::Instant::now();
        let db = init_turso_local_with_retry(path).await;
        drop(stage_timer);
        metrics.increment_counter("session.db.open_total");
        DatabaseMetrics::new(metrics.clone(), "session", "turso").record(
            DatabaseOperation::Open,
            None,
            "none",
            db.is_ok(),
            u64::try_from(open_started.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        let db = db?;
        let db: Box<dyn Database> =
            Box::new(ObservedDatabase::new(db, metrics, "session", "turso"));
        let stage_timer = crate::child_creation_observation::timer(
            session_id,
            crate::child_creation_observation::ChildCreationStage::DatabaseConfiguration,
        );
        configure_turso_connection(&*db).await?;
        drop(stage_timer);
        Ok(Self {
            session_id,
            db: Arc::new(db),
        })
    }

    /// Close this session database and release its connection.
    ///
    /// A clone of this handle keeps a connection open whose checkpoint did not complete.
    ///
    /// # Errors
    ///
    /// Returns an error if backend-specific graceful shutdown fails. An incomplete checkpoint is an
    /// outcome that says nothing about the data (see [`DatabaseClose::CheckpointIncomplete`]).
    pub async fn close(self) -> SessionDbResult<DatabaseClose> {
        self.close_connection().await
    }

    /// Close this session database once its log is empty, so that its file can be copied or moved.
    ///
    /// # Errors
    ///
    /// Returns [`SessionDbError::LogNotEmptied`] if the checkpoint did not complete, and an error
    /// if backend-specific graceful shutdown fails.
    pub async fn close_with_empty_log(self) -> SessionDbResult<()> {
        crate::db_close::close_with_empty_log(self.db).await
    }

    /// Close the connection, which stays open after a failure until its last handle drops. After a
    /// failure, never call this again for the same connection (see `db_close::close`).
    pub(crate) async fn close_connection(&self) -> SessionDbResult<DatabaseClose> {
        let closed = crate::db_close::close(&**self.db).await?;
        if closed == DatabaseClose::CheckpointIncomplete {
            tracing::warn!(
                session_id = %self.session_id,
                "the checkpoint at the close of a session database did not complete, for an \
                 unknown reason; usually another reader uses it"
            );
        }
        Ok(closed)
    }

    /// A session database on a connection that a test provides.
    #[cfg(test)]
    pub(crate) fn from_connection(session_id: SessionId, db: Box<dyn Database>) -> Self {
        Self {
            session_id,
            db: Arc::new(db),
        }
    }

    /// End the connection by dropping it, or return it when another handle still shares it.
    pub(crate) fn drop_last_handle(self) -> Result<(), Self> {
        let Self { session_id, db } = self;
        match Arc::try_unwrap(db) {
            Ok(db) => {
                drop(db);
                Ok(())
            }
            Err(db) => Err(Self { session_id, db }),
        }
    }

    /// Probe whether this session database connection is terminally closed.
    ///
    /// Ownership release uses this to prove a released session no longer holds process-level
    /// locks. A shared connection clone that outlives release would otherwise keep backend file
    /// locks alive after the lease is gone.
    ///
    /// # Errors
    ///
    /// Returns an error when the probe fails for a reason other than a terminal close.
    pub(crate) async fn is_closed(&self) -> SessionDbResult<bool> {
        match self.db.check_connection().await {
            Ok(()) => Ok(false),
            Err(error) if error.is_connection_error() => Ok(true),
            Err(error) => Err(error.into()),
        }
    }

    /// Return the current composer draft, if one is persisted for this session.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails or the row is malformed.
    pub async fn session_composer_draft(&self) -> SessionDbResult<Option<String>> {
        let row = self
            .db
            .select("session_drafts")
            .columns(&["text"])
            .where_eq("session_id", self.session_id.to_string())
            .execute_first(&**self.db)
            .await?;
        row.as_ref()
            .map(|row| required_string(row, "text"))
            .transpose()
    }

    /// Upsert or clear this session's composer draft.
    ///
    /// # Errors
    ///
    /// Returns an error if the write fails.
    pub async fn set_session_composer_draft(
        &self,
        text: &str,
        updated_at_ms: u64,
    ) -> SessionDbResult<()> {
        validate_storage_writer_contract(&**self.db).await?;
        if text.is_empty() {
            self.db
                .delete("session_drafts")
                .where_eq("session_id", self.session_id.to_string())
                .execute(&**self.db)
                .await?;
            return Ok(());
        }
        let existing = self
            .db
            .select("session_drafts")
            .columns(&["session_id"])
            .where_eq("session_id", self.session_id.to_string())
            .execute_first(&**self.db)
            .await?;
        if existing.is_some() {
            self.db
                .update("session_drafts")
                .value("text", text.to_owned())
                .value("updated_at_ms", seq_to_value(updated_at_ms))
                .where_eq("session_id", self.session_id.to_string())
                .execute(&**self.db)
                .await?;
        } else {
            self.db
                .insert("session_drafts")
                .value("session_id", self.session_id.to_string())
                .value("text", text.to_owned())
                .value("updated_at_ms", seq_to_value(updated_at_ms))
                .execute(&**self.db)
                .await?;
        }
        Ok(())
    }

    /// Hold native input until the native agent can take it.
    ///
    /// # Errors
    ///
    /// Returns an error if the write fails or the identity is already queued.
    pub async fn queue_native_input(
        &self,
        input: &bcode_session_models::external_harness::QueuedNativeInput,
    ) -> SessionDbResult<()> {
        validate_storage_writer_contract(&**self.db).await?;
        self.db
            .insert("native_input_queue")
            .value("submission_id", input.submission_id.clone())
            .value("attempt_id", input.attempt_id.clone())
            .value("text", input.text.clone())
            .value("queued_at_ms", seq_to_value(input.queued_at_ms))
            .execute(&**self.db)
            .await?;
        Ok(())
    }

    /// Native input waiting to be sent, oldest first.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails or a row is malformed.
    pub async fn queued_native_input(
        &self,
    ) -> SessionDbResult<Vec<bcode_session_models::external_harness::QueuedNativeInput>> {
        if !self.db.table_exists("native_input_queue").await? {
            return Ok(Vec::new());
        }
        let rows = self
            .db
            .select("native_input_queue")
            .columns(&["submission_id", "attempt_id", "text", "queued_at_ms"])
            .execute(&**self.db)
            .await?;
        let mut queued = rows
            .iter()
            .map(|row| {
                Ok(bcode_session_models::external_harness::QueuedNativeInput {
                    submission_id: required_string(row, "submission_id")?,
                    attempt_id: required_string(row, "attempt_id")?,
                    text: required_string(row, "text")?,
                    queued_at_ms: required_non_negative_u64(row, "queued_at_ms")?,
                })
            })
            .collect::<SessionDbResult<Vec<_>>>()?;
        queued.sort_by(|left, right| {
            (left.queued_at_ms, &left.submission_id)
                .cmp(&(right.queued_at_ms, &right.submission_id))
        });
        Ok(queued)
    }

    /// Give a queued input new identities and keep its place, because the native agent refused it
    /// under the present ones. An input that is not held any more stays away.
    ///
    /// # Errors
    ///
    /// Returns an error if the write fails or the new identity is already queued.
    pub async fn renew_queued_native_input(
        &self,
        submission_id: &str,
        new_submission_id: &str,
        new_attempt_id: &str,
    ) -> SessionDbResult<()> {
        validate_storage_writer_contract(&**self.db).await?;
        self.db
            .update("native_input_queue")
            .value("submission_id", new_submission_id.to_owned())
            .value("attempt_id", new_attempt_id.to_owned())
            .where_eq("submission_id", submission_id.to_owned())
            .execute(&**self.db)
            .await?;
        Ok(())
    }

    /// Hold `input` in the place of the queued input `submission_id`, in one write, so that never both
    /// are held. When that one is not held any more, nothing changes.
    ///
    /// # Errors
    ///
    /// Returns an error if the write fails or the identity of `input` is already queued.
    pub async fn replace_queued_native_input(
        &self,
        submission_id: &str,
        input: &bcode_session_models::external_harness::QueuedNativeInput,
    ) -> SessionDbResult<()> {
        validate_storage_writer_contract(&**self.db).await?;
        self.db
            .update("native_input_queue")
            .value("submission_id", input.submission_id.clone())
            .value("attempt_id", input.attempt_id.clone())
            .value("text", input.text.clone())
            .where_eq("submission_id", submission_id.to_owned())
            .execute(&**self.db)
            .await?;
        Ok(())
    }

    /// Stop holding one queued input: it was sent, or the user withdrew it.
    ///
    /// # Errors
    ///
    /// Returns an error if the write fails.
    pub async fn remove_queued_native_input(&self, submission_id: &str) -> SessionDbResult<()> {
        validate_storage_writer_contract(&**self.db).await?;
        self.db
            .delete("native_input_queue")
            .where_eq("submission_id", submission_id.to_owned())
            .execute(&**self.db)
            .await?;
        Ok(())
    }

    /// Return tool-run projection rows with `running` status.
    ///
    /// # Errors
    ///
    /// Returns an error if the projection query fails or a row is malformed.
    pub async fn active_tool_runs(&self) -> SessionDbResult<Vec<ToolRun>> {
        self.tool_runs_by_status("running").await
    }

    /// Read a bounded active-tool page for explicit recovery.
    ///
    /// # Errors
    /// Returns projection query or decoding errors.
    pub async fn active_tool_runs_bounded(&self, limit: usize) -> SessionDbResult<Vec<ToolRun>> {
        self.tool_runs_by_status_bounded("running", Some(limit))
            .await
    }

    /// Return the tool-run projection row for `tool_call_id`, if any.
    ///
    /// # Errors
    ///
    /// Returns an error if the projection query fails or a row is malformed.
    pub async fn tool_run(&self, tool_call_id: &str) -> SessionDbResult<Option<ToolRun>> {
        let row = self
            .db
            .select("tool_runs")
            .columns(&[
                "tool_call_id",
                "event_seq_start",
                "event_seq_end",
                "status",
                "tool_name",
                "started_at_ms",
                "completed_at_ms",
                "output_bytes",
                "is_error",
            ])
            .where_eq("tool_call_id", tool_call_id.to_owned())
            .execute_first(&**self.db)
            .await?;
        row.as_ref().map(tool_run_from_row).transpose()
    }

    /// Return tool-run projection rows matching `status`.
    ///
    /// # Errors
    ///
    /// Returns an error if the projection query fails or a row is malformed.
    pub async fn tool_runs_by_status(&self, status: &str) -> SessionDbResult<Vec<ToolRun>> {
        self.tool_runs_by_status_bounded(status, None).await
    }

    async fn tool_runs_by_status_bounded(
        &self,
        status: &str,
        limit: Option<usize>,
    ) -> SessionDbResult<Vec<ToolRun>> {
        let mut query = self
            .db
            .select("tool_runs")
            .columns(&[
                "tool_call_id",
                "event_seq_start",
                "event_seq_end",
                "status",
                "tool_name",
                "started_at_ms",
                "completed_at_ms",
                "output_bytes",
                "is_error",
            ])
            .where_eq("status", status)
            .sort("event_seq_start", SortDirection::Asc);
        if let Some(limit) = limit {
            query = query.limit(limit);
        }
        let rows = query.execute(&**self.db).await?;
        rows.iter().map(tool_run_from_row).collect()
    }

    /// Return active runtime-work projection rows.
    ///
    /// # Errors
    ///
    /// Returns an error if the projection query fails or a row is malformed.
    pub async fn active_runtime_work(&self) -> SessionDbResult<Vec<RuntimeWorkProjection>> {
        self.active_runtime_work_bounded(None).await
    }

    /// Read an optionally bounded active-work page without changing its projection.
    ///
    /// # Errors
    /// Returns projection query or decoding errors.
    pub async fn active_runtime_work_bounded(
        &self,
        limit: Option<usize>,
    ) -> SessionDbResult<Vec<RuntimeWorkProjection>> {
        let mut query = self
            .db
            .select("runtime_work")
            .columns(&[
                "work_id",
                "event_seq_start",
                "event_seq_end",
                "kind",
                "label",
                "status",
                "parent_work_id",
                "started_at_ms",
                "finished_at_ms",
                "message",
                "cancellable",
            ])
            .where_in(
                "status",
                [
                    RuntimeWorkStatus::Queued,
                    RuntimeWorkStatus::Running,
                    RuntimeWorkStatus::Cancelling,
                ]
                .map(|status| DatabaseValue::String(runtime_work_status_name(status).to_owned()))
                .to_vec(),
            )
            .sort("event_seq_start", SortDirection::Asc);
        if let Some(limit) = limit {
            query = query.limit(limit);
        }
        let rows = query.execute(&**self.db).await?;
        rows.iter().map(runtime_work_from_row).collect()
    }

    /// Read exact current runtime-work rows for a bounded explicit identity set.
    ///
    /// Variable-width columns are measured with typed metadata queries before fetching rows.
    /// Missing identities and malformed/future projection values fail closed; no repair occurs.
    ///
    /// # Errors
    /// Rejects excessive identities/bytes, missing rows, stale values, or database failures.
    pub async fn runtime_work_by_ids(
        &self,
        ids: &[WorkId],
        max_bytes: usize,
    ) -> SessionDbResult<Vec<RuntimeWorkProjection>> {
        if ids.len() > 200
            || !(1..=262_144).contains(&max_bytes)
            || ids.iter().any(|id| id.0.len() > 512)
            || ids.iter().collect::<std::collections::BTreeSet<_>>().len() != ids.len()
        {
            return Err(std::io::Error::other("invalid runtime work lookup bounds").into());
        }
        let mut remaining = max_bytes;
        let mut result = Vec::with_capacity(ids.len());
        for id in ids {
            let mut metadata = self.db.select("runtime_work");
            for column in [
                "work_id",
                "kind",
                "label",
                "status",
                "parent_work_id",
                "message",
            ] {
                metadata = metadata.project_as(
                    switchy::database::query::byte_length(switchy::database::query::identifier(
                        column,
                    )),
                    column,
                );
            }
            let rows = metadata
                .where_eq("work_id", id.0.clone())
                .limit(1)
                .execute(&**self.db)
                .await?;
            let row = rows
                .first()
                .ok_or_else(|| std::io::Error::other("runtime work identity unavailable"))?;
            let bytes = runtime_work_metadata_bytes(row)?;
            remaining = remaining
                .checked_sub(bytes)
                .ok_or_else(|| std::io::Error::other("runtime work lookup byte budget exceeded"))?;
            let rows = self
                .db
                .select("runtime_work")
                .columns(&[
                    "work_id",
                    "event_seq_start",
                    "event_seq_end",
                    "kind",
                    "label",
                    "status",
                    "parent_work_id",
                    "started_at_ms",
                    "finished_at_ms",
                    "message",
                    "cancellable",
                ])
                .where_eq("work_id", id.0.clone())
                .limit(1)
                .execute(&**self.db)
                .await?;
            let row = rows
                .first()
                .ok_or_else(|| std::io::Error::other("runtime work identity unavailable"))?;
            let work = runtime_work_from_row(row)?;
            // Recheck fetched lengths to fail closed if a concurrent writer changed the row.
            let actual = 128
                + work.work_id.0.len()
                + work.label.len()
                + work.parent_work_id.as_ref().map_or(0, |id| id.0.len())
                + work.message.as_ref().map_or(0, String::len);
            if actual > bytes {
                return Err(
                    std::io::Error::other("runtime work changed during bounded lookup").into(),
                );
            }
            result.push(work);
        }
        Ok(result)
    }

    /// Return latest runtime-work projection rows.
    ///
    /// Returns the newest `limit` rows, oldest first; a zero `limit` returns all rows.
    ///
    /// # Errors
    ///
    /// Returns an error if the projection query fails or a row is malformed.
    pub async fn runtime_work_history(
        &self,
        limit: usize,
    ) -> SessionDbResult<Vec<RuntimeWorkProjection>> {
        let mut query = self
            .db
            .select("runtime_work")
            .columns(&[
                "work_id",
                "event_seq_start",
                "event_seq_end",
                "kind",
                "label",
                "status",
                "parent_work_id",
                "started_at_ms",
                "finished_at_ms",
                "message",
                "cancellable",
            ])
            .sort("event_seq_start", SortDirection::Desc);
        if limit > 0 {
            query = query.limit(limit);
        }
        let mut work = query
            .execute(&**self.db)
            .await?
            .iter()
            .map(runtime_work_from_row)
            .collect::<SessionDbResult<Vec<_>>>()?;
        work.reverse();
        Ok(work)
    }

    /// Return the current projected session state row.
    ///
    /// # Errors
    ///
    /// Returns an error if the state query fails or the row is malformed.
    pub async fn session_state(&self) -> SessionDbResult<Option<SessionDbState>> {
        let Some(row) = self
            .db
            .select("session_state")
            .columns(&[
                "session_id",
                "last_event_seq",
                "current_model",
                "current_provider",
                "working_directory",
                "title",
                "reasoning_effort",
                "reasoning_summary",
                "model_selection_source",
                "external_auth_binding",
                "account_reference",
                "reasoning_by_model",
                "updated_at_ms",
                "visibility",
                "parent_id",
                "execution_provenance",
                "explicit_name",
                "derived_title",
                "automatic_title",
                "automatic_title_source_sequence",
            ])
            .where_eq("session_id", self.session_id.to_string())
            .execute_first(&**self.db)
            .await?
        else {
            return Ok(None);
        };
        let row_session_id = required_string(&row, "session_id")?.parse().map_err(|_| {
            SessionDbError::InvalidRow {
                column: "session_id".to_string(),
            }
        })?;
        let has_user_message = crate::db_user_input_history::has_user_input(&**self.db).await?;
        let latest_compaction_sequence = self.latest_context_compaction_sequence().await?;
        let current_agent = self.latest_agent_selection().await?;
        let execution = optional_string(&row, "execution_provenance")
            .map(|value| serde_json::from_str::<ExecutionSessionProvenance>(&value))
            .transpose()
            .map_err(|_| SessionDbError::InvalidRow {
                column: "execution_provenance".to_string(),
            })?;
        let visibility = session_visibility_from_row(&row)?;
        let (reasoning_by_model, reasoning_by_model_order) =
            optional_string(&row, "reasoning_by_model")
                .as_deref()
                .map_or_else(Default::default, decode_reasoning_by_model);
        let (origin, import) = self.creation_prefix_metadata().await;
        Ok(Some(SessionDbState {
            session_id: row_session_id,
            last_event_seq: required_i64(&row, "last_event_seq").map(i64_to_u64)?,
            title: optional_string(&row, "title"),
            explicit_name: optional_string(&row, "explicit_name"),
            derived_title: optional_string(&row, "derived_title"),
            automatic_title: optional_string(&row, "automatic_title"),
            automatic_title_source_sequence: optional_i64(&row, "automatic_title_source_sequence")
                .map(i64_to_u64),
            working_directory: std::path::PathBuf::from(required_string(
                &row,
                "working_directory",
            )?),
            current_agent,
            current_provider: optional_string(&row, "current_provider"),
            current_model: optional_string(&row, "current_model"),
            reasoning_effort: optional_string(&row, "reasoning_effort"),
            reasoning_summary: optional_string(&row, "reasoning_summary"),
            model_selection_source: optional_string(&row, "model_selection_source")
                .as_deref()
                .and_then(decode_model_selection_source)
                .unwrap_or_default(),
            external_auth_binding: optional_string(&row, "external_auth_binding"),
            account_reference: optional_string(&row, "account_reference"),
            reasoning_by_model,
            reasoning_by_model_order,
            updated_at_ms: row
                .get("updated_at_ms")
                .and_then(|value| value.as_i64())
                .map(i64_to_u64),
            has_user_message,
            latest_compaction_sequence,
            visibility,
            parent_id: optional_string(&row, "parent_id")
                .map(|value| value.parse())
                .transpose()
                .map_err(|_| SessionDbError::InvalidRow {
                    column: "parent_id".into(),
                })?,
            execution,
            origin,
            import,
        }))
    }

    pub(crate) async fn model_revision(&self) -> SessionDbResult<u64> {
        // Sequence zero is SessionCreated. No payload or projection replay is needed.
        Ok(self
            .latest_event_sequence("model_changed")
            .await?
            .unwrap_or_default())
    }

    async fn latest_event_sequence(&self, event_type: &str) -> SessionDbResult<Option<u64>> {
        Self::latest_sequence_in(&**self.db, event_type).await
    }

    async fn latest_sequence_in(
        db: &dyn Database,
        event_type: &str,
    ) -> SessionDbResult<Option<u64>> {
        let locator = db
            .select("events")
            .project_as(
                switchy::database::query::max(switchy::database::query::identifier("event_seq")),
                "event_seq",
            )
            .where_eq("event_type", event_type)
            .execute_first(db)
            .await?
            .ok_or_else(|| SessionDbError::InvalidRow {
                column: "event_seq".into(),
            })?;
        if matches!(locator.get("event_seq"), Some(DatabaseValue::Null)) {
            return Ok(None);
        }
        required_non_negative_u64(&locator, "event_seq").map(Some)
    }

    async fn latest_summary_event_row(
        &self,
        event_type: &str,
    ) -> SessionDbResult<Option<switchy::database::Row>> {
        let Some(sequence) = self.latest_event_sequence(event_type).await? else {
            return Ok(None);
        };
        // Fetch by canonical primary key, retaining the type predicate. A vanished or
        // changed locator is damage/racing state, not evidence that the type is absent.
        let row = self
            .db
            .select("events")
            .columns(&["event_seq", "payload"])
            .where_eq("event_seq", seq_to_value(sequence))
            .where_eq("event_type", event_type)
            .execute_first(&**self.db)
            .await?
            .ok_or_else(|| SessionDbError::InvalidRow {
                column: "event_seq".into(),
            })?;
        Ok(Some(row))
    }

    /// The latest canonical event of `event_type`, located through the event-type index.
    ///
    /// # Errors
    ///
    /// Returns query or strict decoding errors.
    pub(crate) async fn latest_event_of_type(
        &self,
        event_type: &str,
    ) -> SessionDbResult<Option<SessionEvent>> {
        self.latest_summary_event_row(event_type)
            .await?
            .map(|row| strict_event_from_row(&row, self.session_id))
            .transpose()
    }

    async fn latest_agent_selection(&self) -> SessionDbResult<Option<String>> {
        let row = self.latest_summary_event_row("agent_changed").await?;
        let message_row = self.latest_summary_event_row("user_message").await?;
        if let Some(message_row) = message_row {
            let message = strict_event_from_row(&message_row, self.session_id)?;
            let legacy_sequence = row
                .as_ref()
                .map(|row| strict_event_from_row(row, self.session_id))
                .transpose()?
                .map(|event| event.sequence);
            if legacy_sequence.is_none_or(|sequence| message.sequence > sequence)
                && let SessionEventKind::UserMessage { admission, .. } = message.kind
                && let Some(agent_id) = admission.execution.agent_profile
            {
                return Ok(Some(agent_id));
            }
        }
        let Some(row) = row else {
            return Ok(None);
        };
        let event = strict_event_from_row(&row, self.session_id)?;
        Ok(match event.kind {
            SessionEventKind::AgentChanged { agent_id } => Some(agent_id),
            _ => None,
        })
    }

    async fn latest_context_compaction_sequence(&self) -> SessionDbResult<Option<u64>> {
        Ok(self
            .latest_context_compaction_event()
            .await?
            .and_then(|event| match event.kind {
                SessionEventKind::ContextCompacted {
                    compacted_through_sequence,
                    ..
                }
                | SessionEventKind::ProviderContextCompacted {
                    compacted_through_sequence,
                    ..
                } => Some(compacted_through_sequence),
                _ => None,
            }))
    }

    #[cfg(test)]
    pub(crate) async fn compress_history_payload_page(
        &self,
        start: u64,
        level: i32,
    ) -> SessionDbResult<crate::history_compression::HistoryCompressionPage> {
        self.compress_history_payload_page_checked(start, level, None, || Ok(()))
            .await
    }

    #[cfg(test)]
    pub(crate) async fn compress_history_payload_page_checked(
        &self,
        start: u64,
        level: i32,
        cutoff_ms: Option<u64>,
        check_cancelled: impl FnMut() -> std::io::Result<()> + Send,
    ) -> SessionDbResult<crate::history_compression::HistoryCompressionPage> {
        self.compress_history_payload_page_through(start, level, cutoff_ms, None, check_cancelled)
            .await
    }

    pub(crate) async fn compress_history_payload_page_through(
        &self,
        start: u64,
        level: i32,
        cutoff_ms: Option<u64>,
        through_sequence: Option<u64>,
        mut check_cancelled: impl FnMut() -> std::io::Result<()> + Send,
    ) -> SessionDbResult<crate::history_compression::HistoryCompressionPage> {
        check_cancelled()?;
        let tx = self.db.begin_transaction().await?;
        configure_turso_connection(&*tx).await?;
        validate_storage_writer_contract(&*tx).await?;
        let current_tail = last_sequence(&*tx).await?;
        if let Some(requested) = through_sequence
            && current_tail.is_none_or(|current| current < requested)
        {
            return Err(SessionDbError::InvalidRow {
                column: "history_compression.through_sequence".into(),
            });
        }
        let through_sequence = through_sequence.or(current_tail);
        let mut report = crate::history_compression::HistoryCompressionPage {
            through_sequence,
            ..Default::default()
        };
        let Some(tail) = through_sequence.filter(|tail| start <= *tail) else {
            return Ok(report);
        };
        let limit =
            usize::try_from(tail.saturating_sub(start).saturating_add(1).min(16)).unwrap_or(16);
        let rows = read_canonical_payload_page(&*tx, start, limit).await?;
        if rows.is_empty() {
            return Err(SessionDbError::InvalidRow {
                column: "history_compression.missing_page".into(),
            });
        }
        let mut expected_sequence = start;
        for row in rows {
            if row.sequence != expected_sequence {
                return Err(SessionDbError::InvalidCanonicalSequence {
                    expected: expected_sequence,
                    actual: row.sequence,
                });
            }
            expected_sequence =
                expected_sequence
                    .checked_add(1)
                    .ok_or_else(|| SessionDbError::InvalidRow {
                        column: "event_seq".into(),
                    })?;
            if row.sequence > tail {
                break;
            }
            check_cancelled()?;
            let event = decode_session_event(&row.payload)?;
            validate_canonical_event_identity(&event, row.sequence, self.session_id)?;
            report.inspected += 1;
            report.next_sequence = row.sequence.checked_add(1);
            if cutoff_ms.is_some_and(|cutoff| event.timestamp_ms > cutoff) {
                continue;
            }
            let stored = tx
                .select("events")
                .columns(&["payload"])
                .where_eq("event_seq", seq_to_value(row.sequence))
                .execute_first(&*tx)
                .await?
                .ok_or_else(|| SessionDbError::InvalidRow {
                    column: "events.payload".into(),
                })?;
            let stored = required_string(&stored, "payload")?;
            // Oversized historical raw rows remain readable and are skipped, not truncated.
            if row.payload.len() <= crate::event_compression::MAX_COMPRESSED_EVENT_BYTES {
                let candidate =
                    crate::event_compression::compress_event_payload(&row.payload, level)?;
                if candidate.len() < stored.len() {
                    if crate::event_compression::decode_event_payload(&candidate)?.as_ref()
                        != row.payload
                    {
                        return Err(std::io::Error::other(
                            "history compression verification failed",
                        )
                        .into());
                    }
                    tx.update("events")
                        .value("payload", candidate.clone())
                        .where_eq("event_seq", seq_to_value(row.sequence))
                        .execute(&*tx)
                        .await?;
                    report.compressed += 1;
                    report.saved_bytes += (stored.len() - candidate.len()) as u64;
                }
            }
        }
        check_cancelled()?;
        tx.commit().await?;
        Ok(report)
    }

    /// Return the session id owned by this database.
    #[must_use]
    pub const fn session_id(&self) -> SessionId {
        self.session_id
    }

    /// Return the underlying database trait object.
    #[must_use]
    pub fn database(&self) -> &dyn Database {
        &**self.db
    }

    /// Return the first non-current canonical event envelope, if any.
    ///
    /// This bounded scalar query does not decode payloads, replay history, or mutate storage.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails or its row is malformed.
    pub async fn first_non_current_event_envelope(&self) -> SessionDbResult<Option<(u16, String)>> {
        let current = bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION;
        let row = self
            .db
            .select("events")
            .columns(&["schema_version", "event_type"])
            .where_not_eq("schema_version", i64::from(current))
            .sort("event_seq", SortDirection::Asc)
            .limit(1)
            .execute_first(&**self.db)
            .await?;
        row.as_ref()
            .map(|row| {
                Ok((
                    u16::try_from(required_non_negative_u64(row, "schema_version")?).map_err(
                        |_| SessionDbError::InvalidRow {
                            column: "events.schema_version".to_owned(),
                        },
                    )?,
                    required_string(row, "event_type")?,
                ))
            })
            .transpose()
    }

    /// Return a bounded inventory of distinct canonical event envelopes.
    ///
    /// The boolean is true when more distinct envelopes exist than the returned portable bound.
    /// This query does not decode payloads, replay history, or mutate storage.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails or a row is malformed.
    pub async fn event_envelope_inventory(&self) -> SessionDbResult<(Vec<(u16, String)>, bool)> {
        const MAX_ENVELOPES: usize = 256;
        let rows = self
            .db
            .select("events")
            .project(switchy::database::query::identifier("event_type"))
            .project(switchy::database::query::identifier("schema_version"))
            .project_as(
                switchy::database::query::min(switchy::database::query::identifier("event_seq")),
                "first_event_seq",
            )
            .group_by(switchy::database::query::identifier("event_type"))
            .group_by(switchy::database::query::identifier("schema_version"))
            .sort("first_event_seq", SortDirection::Asc)
            .limit(MAX_ENVELOPES + 1)
            .execute(&**self.db)
            .await?;
        let truncated = rows.len() > MAX_ENVELOPES;
        let mut envelopes = Vec::with_capacity(rows.len().min(MAX_ENVELOPES));
        for row in rows.into_iter().take(MAX_ENVELOPES) {
            let event_kind = required_string(&row, "event_type")?;
            let event_schema = u16::try_from(required_non_negative_u64(&row, "schema_version")?)
                .map_err(|_| SessionDbError::InvalidRow {
                    column: "events.schema_version".to_owned(),
                })?;
            envelopes.push((event_schema, event_kind));
        }
        Ok((envelopes, truncated))
    }

    /// Return the first envelope with a newer schema than current among the first 256 events.
    ///
    /// This bounded scalar query does not decode payloads, replay history, or mutate storage.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails or a row is malformed.
    pub async fn first_unknown_event_envelope(&self) -> SessionDbResult<Option<(u16, String)>> {
        let rows = self
            .db
            .select("events")
            .columns(&["event_type", "schema_version"])
            .sort("event_seq", SortDirection::Asc)
            .limit(256)
            .execute(&**self.db)
            .await?;
        for row in rows {
            let event_kind = required_string(&row, "event_type")?;
            let event_schema = u16::try_from(required_non_negative_u64(&row, "schema_version")?)
                .map_err(|_| SessionDbError::InvalidRow {
                    column: "events.schema_version".to_owned(),
                })?;
            if event_schema > bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION {
                return Ok(Some((event_schema, event_kind)));
            }
        }
        Ok(None)
    }

    /// Read at most 256 canonical schema envelopes in primary-key order without payload decoding.
    ///
    /// # Errors
    /// Returns query errors or malformed sequence/schema columns.
    pub async fn event_schema_page(&self, start: u64) -> SessionDbResult<Vec<(u64, u16)>> {
        let start = i64::try_from(start).map_err(|_| SessionDbError::InvalidRow {
            column: "events.event_seq".into(),
        })?;
        let rows = self
            .db
            .select("events")
            .columns(&["event_seq", "schema_version"])
            .where_gte("event_seq", start)
            .sort("event_seq", SortDirection::Asc)
            .limit(256)
            .execute(&**self.db)
            .await?;
        rows.iter()
            .map(|row| {
                Ok((
                    required_non_negative_u64(row, "event_seq")?,
                    u16::try_from(required_i64(row, "schema_version")?).map_err(|_| {
                        SessionDbError::InvalidRow {
                            column: "events.schema_version".into(),
                        }
                    })?,
                ))
            })
            .collect()
    }

    /// Return the oldest non-current canonical event schema, if any.
    ///
    /// This bounded scalar query does not decode payloads, replay history, or mutate storage.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails or its row is malformed.
    pub async fn first_non_current_event_schema(&self) -> SessionDbResult<Option<u16>> {
        let current = bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION;
        let row = self
            .db
            .select("events")
            .columns(&["schema_version"])
            .where_not_eq("schema_version", i64::from(current))
            .sort("schema_version", SortDirection::Asc)
            .limit(1)
            .execute_first(&**self.db)
            .await?;
        row.as_ref()
            .and_then(|row| optional_i64(row, "schema_version"))
            .map(i64_to_u64)
            .map(u16::try_from)
            .transpose()
            .map_err(|_| SessionDbError::InvalidRow {
                column: "events.schema_version".to_owned(),
            })
    }

    /// Return a non-decoding inventory of all canonical event envelopes, as
    /// `(event count, last sequence, counts by schema version, counts by event type)`.
    ///
    /// This diagnosis path reads scalar columns of every event row and never deserializes
    /// payloads, rebuilds projections, or mutates storage.
    ///
    /// # Errors
    ///
    /// Returns an error if the bounded database queries fail or rows are malformed.
    pub async fn canonical_event_inventory(
        &self,
    ) -> SessionDbResult<(u64, Option<u64>, BTreeMap<u16, u64>, BTreeMap<String, u64>)> {
        let rows = self
            .db
            .select("events")
            .columns(&["event_seq", "event_type", "schema_version"])
            .sort("event_seq", SortDirection::Asc)
            .execute(&**self.db)
            .await?;
        let mut schemas = BTreeMap::new();
        let mut kinds = BTreeMap::new();
        let mut tail = None;
        for (index, row) in rows.iter().enumerate() {
            let sequence = required_non_negative_u64(row, "event_seq")?;
            let expected = u64::try_from(index).unwrap_or(u64::MAX);
            if sequence != expected {
                return Err(SessionDbError::InvalidCanonicalSequence {
                    expected,
                    actual: sequence,
                });
            }
            tail = Some(sequence);
            let schema = required_non_negative_u64(row, "schema_version")?;
            let schema = u16::try_from(schema).map_err(|_| SessionDbError::InvalidRow {
                column: "events.schema_version".to_owned(),
            })?;
            let count = schemas.entry(schema).or_insert(0_u64);
            *count = count.saturating_add(1);
            let kind = required_string(row, "event_type")?;
            let count = kinds.entry(kind).or_insert(0_u64);
            *count = count.saturating_add(1);
        }
        Ok((
            u64::try_from(rows.len()).unwrap_or(u64::MAX),
            tail,
            schemas,
            kinds,
        ))
    }

    /// Return a bounded canonical page with logical payload JSON, without interpreting event kinds.
    /// Storage compression is decoded at this boundary so migration policy never receives codec
    /// envelopes as historical event JSON.
    ///
    /// # Errors
    ///
    /// Returns an error when the query fails or a row is malformed. Pages may contain fewer than
    /// `limit` rows to respect the decoded-byte allowance; continue from the last sequence.
    pub async fn canonical_rows_page(
        &self,
        start_sequence: u64,
        limit: usize,
    ) -> SessionDbResult<Vec<bcode_session_migration_target::CanonicalRow>> {
        read_canonical_payload_page(&**self.db, start_sequence, limit).await
    }

    /// Inspect this database's durable storage compatibility without mutating it.
    ///
    /// # Errors
    ///
    /// Returns an error if a query fails or a row is malformed. The facts are not judged here;
    /// see [`Self::storage_compatibility`].
    #[allow(clippy::too_many_lines)]
    pub async fn storage_compatibility_facts(
        &self,
    ) -> SessionDbResult<bcode_session_migration_target::StorageCompatibilityFacts> {
        let current_migration_ids = session_migrations()
            .migrations()
            .await?
            .into_iter()
            .map(|migration| migration.id().to_owned())
            .collect::<Vec<_>>();
        let migration_rows = if self.db.table_exists(SESSION_MIGRATIONS_TABLE).await? {
            self.db
                .select(SESSION_MIGRATIONS_TABLE)
                .columns(&["id", "status"])
                .execute(&**self.db)
                .await?
                .into_iter()
                .map(|row| {
                    Ok(bcode_session_migration_target::MigrationLedgerRow {
                        id: required_string(&row, "id")?,
                        status: required_string(&row, "status")?,
                    })
                })
                .collect::<SessionDbResult<Vec<_>>>()?
        } else {
            Vec::new()
        };
        let contract_table_exists = self.db.table_exists("session_storage_contract").await?;
        let contract = if contract_table_exists {
            self.db
                .select("session_storage_contract")
                .columns(&["schema_version", "writer_epoch"])
                .where_eq("contract_id", SESSION_STORAGE_CONTRACT_ID)
                .execute_first(&**self.db)
                .await?
                .as_ref()
                .map(|row| {
                    Ok::<_, SessionDbError>((
                        required_non_negative_u64(row, "schema_version")?,
                        required_non_negative_u64(row, "writer_epoch")?,
                    ))
                })
                .transpose()?
        } else {
            None
        };
        Ok(bcode_session_migration_target::StorageCompatibilityFacts {
            current_migration_ids,
            migration_rows,
            contract_table_exists,
            contract_schema_version: contract.map(|(schema, _)| schema),
            writer_epoch: contract.map(|(_, writer)| writer),
            expected_contract_schema_version: u64::from(SESSION_STORAGE_CONTRACT_SCHEMA_VERSION),
            legacy_writer_epoch: LEGACY_SESSION_STORAGE_WRITER_EPOCH,
        })
    }

    /// Classify durable storage compatibility through migration-owned policy.
    ///
    /// # Errors
    ///
    /// Returns an error for damaged, unknown, or unsupported storage facts.
    pub async fn storage_compatibility(&self) -> SessionDbResult<SessionStorageCompatibility> {
        match bcode_session_migration_target::classify_storage_facts(
            &self.storage_compatibility_facts().await?,
        ) {
            Ok(bcode_session_migration_target::StorageCompatibility::Current { writer_epoch }) => {
                Ok(SessionStorageCompatibility::Current { writer_epoch })
            }
            Ok(bcode_session_migration_target::StorageCompatibility::MigrationRequired {
                writer_epoch,
            }) => Ok(SessionStorageCompatibility::KnownLegacy { writer_epoch }),
            Err(bcode_session_migration_target::StorageCompatibilityError::WriterEpoch {
                actual,
                expected,
            }) => Err(SessionDbError::WriterIncompatible {
                actual: Some(actual),
                expected,
            }),
            Err(error) => Err(SessionDbError::MigrationHistoryIncompatible {
                reason: error.to_string(),
            }),
        }
    }

    /// Return the durable storage writer epoch recorded by this session database, or the legacy
    /// epoch when none is recorded. This does not check compatibility.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails or the row is malformed.
    pub async fn storage_writer_epoch(&self) -> SessionDbResult<u64> {
        storage_writer_epoch_for(&**self.db).await
    }

    /// Return the canonical event at `sequence`, after validating write readiness.
    ///
    /// # Errors
    ///
    /// Returns an error if readiness validation, the query, or event decoding fails.
    pub(crate) async fn accepted_turn_event(
        &self,
        sequence: u64,
    ) -> SessionDbResult<Option<SessionEvent>> {
        self.validate_write_readiness().await?;
        self.db
            .select("events")
            .columns(&["event_seq", "event_type", "schema_version", "payload"])
            .where_eq("event_seq", seq_to_value(sequence))
            .execute_first(&**self.db)
            .await?
            .as_ref()
            .map(|row| strict_event_from_row(row, self.session_id))
            .transpose()
    }

    /// Look up a producer's stable independent turn receipt.
    /// # Errors
    /// Returns storage errors.
    pub async fn turn_receipt(
        &self,
        producer: &str,
        idempotency_key: &str,
    ) -> SessionDbResult<Option<bcode_session_models::TurnReceipt>> {
        let row = self
            .db
            .select("turn_receipts")
            .columns(&["accepted_event_seq", "turn_id", "work_id"])
            .where_eq("producer", producer.to_owned())
            .where_eq("idempotency_key", idempotency_key.to_owned())
            .execute_first(&**self.db)
            .await?;
        row.as_ref()
            .map(|row| {
                Ok(bcode_session_models::TurnReceipt {
                    accepted_event_sequence: i64_to_u64(required_i64(row, "accepted_event_seq")?),
                    turn_id: bcode_session_models::TurnId(required_string(row, "turn_id")?),
                    work_id: WorkId::new(required_string(row, "work_id")?),
                })
            })
            .transpose()
    }

    /// Atomically verify a bounded frozen source and publish its marker plus retirement.
    ///
    /// # Errors
    /// Returns an error for stale source/checkpoint identities or incompatible storage.
    pub(crate) async fn commit_compaction_checkpoint(
        &self,
        request: &crate::CompactionCheckpointCommit,
        marker: &SessionEvent,
        retirement: &SessionEvent,
    ) -> SessionDbResult<()> {
        use crate::MAX_COMPACTION_COMMIT_SOURCE_EVENTS;
        use bcode_session_models::CompactionSynthesisCheckpoint;
        let invalid = || {
            SessionDbError::InvalidData(
                "compaction publication precondition changed or invalid".into(),
            )
        };
        CompactionSynthesisCheckpoint::validate_key(&request.operation_key)
            .map_err(SessionDbError::InvalidData)?;
        if request.source.is_empty() || request.source.len() > MAX_COMPACTION_COMMIT_SOURCE_EVENTS {
            return Err(invalid());
        }
        let boundary = match &marker.kind {
            SessionEventKind::ContextCompacted {
                compacted_through_sequence,
                ..
            }
            | SessionEventKind::ProviderContextCompacted {
                compacted_through_sequence,
                ..
            } => *compacted_through_sequence,
            _ => return Err(invalid()),
        };
        if request
            .source
            .last()
            .is_none_or(|item| item.sequence != boundary)
        {
            return Err(invalid());
        }
        let diagnostic = request
            .diagnostic_event(marker)
            .map_err(SessionDbError::InvalidData)?;
        let tx = self.db.begin_transaction().await?;
        configure_turso_connection(&*tx).await?;
        validate_storage_writer_contract(&*tx).await?;
        validate_append_preconditions_without_writer(&*tx, marker).await?;
        self.validate_compaction_prior_marker(&*tx, request).await?;
        self.validate_compaction_source(&*tx, request, marker, boundary)
            .await?;
        self.validate_compaction_retirement(&*tx, request, retirement)
            .await?;
        for event in [Some(marker), Some(retirement), diagnostic.as_ref()]
            .into_iter()
            .flatten()
        {
            validate_append_preconditions_without_writer(&*tx, event).await?;
            append_event_projections(&*tx, event, Some(event.timestamp_ms)).await?;
            validate_append_postconditions(&*tx, event).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Atomically validate and supersede one unpublished operation. No generic transaction escape.
    pub(crate) async fn restart_compaction_checkpoint(
        &self,
        request: &crate::CompactionCheckpointRestart,
        events: &[SessionEvent; 4],
    ) -> SessionDbResult<SessionEvent> {
        use crate::compaction_event_identity;
        let invalid = || SessionDbError::InvalidData(crate::CompactionCheckpointRestart::invalid());
        request.validate().map_err(|_| invalid())?;
        request
            .validate_retry_events(events)
            .map_err(|_| invalid())?;
        let tx = self.db.begin_transaction().await?;
        configure_turso_connection(&*tx).await?;
        validate_storage_writer_contract(&*tx).await?;
        if let Some(tail) = last_sequence(&*tx).await? {
            let snapshot = projection_checkpoint_snapshot(&*tx).await?;
            validate_projection_checkpoint_snapshot(&snapshot, tail)?;
        }
        if let Some(receipt) = self
            .restart_checkpoint_at_key(&*tx, &request.receipt_key())
            .await?
        {
            let replacement_sequence = request.retry_sequence(&receipt).map_err(|_| invalid())?;
            let mut persisted = Vec::with_capacity(4);
            for offset in 0..4 {
                let sequence = receipt.sequence.checked_add(offset).ok_or_else(invalid)?;
                persisted.push(self.restart_event_at(&*tx, sequence).await?);
            }
            let persisted: [SessionEvent; 4] = persisted.try_into().map_err(|_| invalid())?;
            request
                .validate_retry_events(&persisted)
                .map_err(|_| invalid())?;
            if persisted[2].sequence != replacement_sequence {
                return Err(invalid());
            }
            tx.commit().await?;
            return Ok(persisted[2].clone());
        }
        // Canonical generation, projection tail, marker, source and checkpoint are all
        // checked in this same transaction, before any receipt or retirement is appended.
        if events[0].sequence.checked_sub(1) != Some(request.fence()) {
            return Err(invalid());
        }
        validate_append_preconditions_without_writer(&*tx, &events[0]).await?;
        let comparison = request.comparison();
        self.validate_compaction_prior_marker(&*tx, &comparison)
            .await?;
        let boundary = request.source.last().ok_or_else(invalid)?.sequence;
        self.validate_compaction_source(&*tx, &comparison, &events[0], boundary)
            .await?;
        self.validate_compaction_retirement(&*tx, &comparison, &events[1])
            .await?;
        let tail = self.restart_event_at(&*tx, request.fence()).await?;
        if compaction_event_identity(&tail).map_err(|_| invalid())? != *request.tail_identity() {
            return Err(invalid());
        }
        let rejection = self
            .restart_event_at(&*tx, request.rejection.sequence)
            .await?;
        if compaction_event_identity(&rejection).map_err(|_| invalid())? != request.rejection
            || self
                .restart_checkpoint_at_key(&*tx, &request.replacement_key)
                .await?
                .is_some()
        {
            return Err(invalid());
        }
        // Validate the existing pointer's current-format evidence if it is present.
        self.restart_checkpoint_at_key(&*tx, &request.pointer_key)
            .await?;
        for event in events {
            validate_append_preconditions_without_writer(&*tx, event).await?;
            append_event_projections(&*tx, event, Some(event.timestamp_ms)).await?;
            validate_append_postconditions(&*tx, event).await?;
        }
        tx.commit().await?;
        Ok(events[2].clone())
    }

    async fn restart_event_at(
        &self,
        db: &dyn Database,
        sequence: u64,
    ) -> SessionDbResult<SessionEvent> {
        let rows = db
            .select("events")
            .columns(&["event_seq", "payload"])
            .where_eq("event_seq", seq_to_value(sequence))
            .limit(1)
            .execute(db)
            .await?;
        let invalid = || SessionDbError::InvalidData(crate::CompactionCheckpointRestart::invalid());
        strict_event_from_row(rows.first().ok_or_else(invalid)?, self.session_id)
    }

    async fn restart_checkpoint_at_key(
        &self,
        db: &dyn Database,
        key: &str,
    ) -> SessionDbResult<Option<SessionEvent>> {
        let invalid = || SessionDbError::InvalidData(crate::CompactionCheckpointRestart::invalid());
        let indexes = db
            .select("sqlite_master")
            .columns(&["name"])
            .where_eq("type", "index")
            .where_eq("name", "idx_turn_evidence_sequence")
            .limit(1)
            .execute(db)
            .await?;
        if indexes.is_empty() {
            return Err(invalid());
        }
        let rows = db
            .select("turn_evidence")
            .columns(&["event_seq"])
            .where_eq("turn_id", key.to_owned())
            .where_eq("evidence_kind", "compaction")
            .sort("event_seq", SortDirection::Desc)
            .limit(1)
            .execute(db)
            .await?;
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        let event = self
            .restart_event_at(db, required_non_negative_u64(row, "event_seq")?)
            .await?;
        let checkpoint = bcode_session_models::CompactionSynthesisCheckpoint::from_event(&event)
            .map_err(|_| invalid())?
            .ok_or_else(invalid)?;
        if checkpoint.operation_key != key {
            return Err(invalid());
        }
        Ok(Some(event))
    }

    async fn validate_compaction_prior_marker(
        &self,
        db: &dyn Database,
        request: &crate::CompactionCheckpointCommit,
    ) -> SessionDbResult<()> {
        use crate::compaction_event_identity;
        let invalid = || {
            SessionDbError::InvalidData(
                "compaction publication precondition changed or invalid".into(),
            )
        };
        let mut latest: Option<SessionEvent> = None;
        for kind in ["context_compacted", "provider_context_compacted"] {
            let rows = db
                .select("events")
                .columns(&["event_seq", "payload"])
                .where_eq("event_type", kind)
                .sort("event_seq", SortDirection::Desc)
                .limit(1)
                .execute(db)
                .await?;
            if let Some(row) = rows.first() {
                let event = strict_event_from_row(row, self.session_id)?;
                if latest
                    .as_ref()
                    .is_none_or(|prior| prior.sequence < event.sequence)
                {
                    latest = Some(event);
                }
            }
        }
        let prior = latest
            .as_ref()
            .map(compaction_event_identity)
            .transpose()
            .map_err(SessionDbError::InvalidData)?;
        if prior != request.expected_prior_marker {
            return Err(invalid());
        }
        Ok(())
    }

    async fn validate_compaction_source(
        &self,
        db: &dyn Database,
        request: &crate::CompactionCheckpointCommit,
        marker: &SessionEvent,
        boundary: u64,
    ) -> SessionDbResult<()> {
        use crate::{MAX_COMPACTION_COMMIT_SOURCE_EVENTS, compaction_event_identity};
        let invalid = || {
            SessionDbError::InvalidData(
                "compaction publication precondition changed or invalid".into(),
            )
        };
        let state = db
            .select("model_context_projection_state")
            .columns(&["schema_version", "last_event_seq"])
            .where_eq("projection_id", MODEL_CONTEXT_PROJECTION_ID)
            .limit(1)
            .execute(db)
            .await?;
        let state = state.first().ok_or_else(invalid)?;
        if required_i64(state, "schema_version")?
            != i64::from(MODEL_CONTEXT_PROJECTION_SCHEMA_VERSION)
            || required_i64(state, "last_event_seq").map(i64_to_u64)?
                != marker.sequence.saturating_sub(1)
        {
            return Err(invalid());
        }
        let rows = db
            .select("model_context_entries")
            .columns(&["event_seq", "payload"])
            .where_lte("event_seq", seq_to_value(boundary))
            .sort("event_seq", SortDirection::Asc)
            .limit(MAX_COMPACTION_COMMIT_SOURCE_EVENTS + 2)
            .execute(db)
            .await?;
        let mut identities = Vec::new();
        for row in rows {
            let sequence = required_i64(&row, "event_seq")?;
            let canonical = db
                .select("events")
                .columns(&["event_seq", "payload"])
                .where_eq("event_seq", DatabaseValue::Int64(sequence))
                .limit(1)
                .execute(db)
                .await?;
            let event =
                strict_event_from_row(canonical.first().ok_or_else(invalid)?, self.session_id)?;
            if encode_session_event(&event)? != required_string(&row, "payload")? {
                return Err(invalid());
            }
            if matches!(
                event.kind,
                SessionEventKind::ContextCompacted { .. }
                    | SessionEventKind::ProviderContextCompacted { .. }
            ) {
                continue;
            }
            if matches!(
                context_history_role(&event.kind),
                ContextHistoryRole::Excluded
            ) {
                return Err(invalid());
            }
            identities
                .push(compaction_event_identity(&event).map_err(SessionDbError::InvalidData)?);
        }
        if identities != request.source {
            return Err(invalid());
        }
        Ok(())
    }

    async fn validate_compaction_retirement(
        &self,
        db: &dyn Database,
        request: &crate::CompactionCheckpointCommit,
        retirement: &SessionEvent,
    ) -> SessionDbResult<()> {
        use bcode_session_models::CompactionSynthesisCheckpoint;
        let invalid = || {
            SessionDbError::InvalidData(
                "compaction publication precondition changed or invalid".into(),
            )
        };
        let indexes = db
            .select("sqlite_master")
            .columns(&["name"])
            .where_eq("type", "index")
            .where_eq("name", "idx_turn_evidence_sequence")
            .limit(1)
            .execute(db)
            .await?;
        if indexes.is_empty() {
            return Err(invalid());
        }
        let rows = db
            .select("turn_evidence")
            .columns(&["event_seq"])
            .where_eq("turn_id", request.operation_key.clone())
            .where_eq("evidence_kind", "compaction")
            .sort("event_seq", SortDirection::Desc)
            .limit(1)
            .execute(db)
            .await?;
        if rows
            .first()
            .map(|row| required_i64(row, "event_seq").map(i64_to_u64))
            .transpose()?
            != Some(request.expected_checkpoint_sequence)
        {
            return Err(invalid());
        }
        let rows = db
            .select("events")
            .columns(&["event_seq", "payload"])
            .where_eq(
                "event_seq",
                seq_to_value(request.expected_checkpoint_sequence),
            )
            .limit(1)
            .execute(db)
            .await?;
        let checkpoint_event =
            strict_event_from_row(rows.first().ok_or_else(invalid)?, self.session_id)?;
        let checkpoint = CompactionSynthesisCheckpoint::from_event(&checkpoint_event)
            .map_err(SessionDbError::InvalidData)?
            .ok_or_else(invalid)?;
        if checkpoint.operation_key != request.operation_key || checkpoint.host_payload.is_none() {
            return Err(invalid());
        }
        let retired = CompactionSynthesisCheckpoint::from_event(retirement)
            .map_err(SessionDbError::InvalidData)?
            .ok_or_else(invalid)?;
        if retired.operation_key != request.operation_key || retired.host_payload.is_some() {
            return Err(invalid());
        }
        Ok(())
    }

    /// Append an event and update first-class projections in one transaction.
    ///
    /// # Errors
    ///
    /// Returns an error if event serialization, event insertion, projection updates, or commit
    /// fail.
    pub async fn append_event(&self, event: &SessionEvent) -> SessionDbResult<()> {
        self.append_event_with_activity_timestamp(event, None).await
    }

    /// Append one bounded contiguous event batch and update all projections atomically.
    ///
    /// The entire batch uses one database transaction. Every event is validated against canonical
    /// and projection state produced by the preceding event in the same transaction. An empty
    /// batch is a no-op.
    ///
    /// # Errors
    ///
    /// Returns an error if writer compatibility, event ordering, serialization, projection
    /// updates, postconditions, or commit fail. Any error rolls back the complete batch.
    pub(crate) async fn append_event_batch(
        &self,
        events: &[(SessionEvent, Option<u64>)],
    ) -> SessionDbResult<()> {
        self.append_event_batch_checked(events, |_| Ok(())).await
    }

    pub(crate) async fn append_interaction_continuation_batch(
        &self,
        events: &[(SessionEvent, Option<u64>)],
        guard: &dyn crate::DurableInteractionCommitGuard,
    ) -> Result<(), crate::SessionError> {
        guard.validate()?;
        if events.len() != 4 {
            return Err(SessionDbError::InvalidData("invalid combined completion".into()).into());
        }
        validate_durable_interaction_batch(&events[..3])?;
        let SessionEventKind::TurnContinuationCommitted { operation } = &events[3].0.kind else {
            return Err(SessionDbError::InvalidData("missing selected attachment".into()).into());
        };
        let bcode_session_models::TurnContinuationTransition::AttachSelectedResult {
            invocation_id,
            result_ref,
        } = &operation.transition
        else {
            return Err(SessionDbError::InvalidData("invalid selected attachment".into()).into());
        };
        let SessionEventKind::DurableInteractionCommitted {
            operation: interaction,
        } = &events[0].0.kind
        else {
            unreachable!()
        };
        let first_event_session = events[0].0.session_id;
        if operation.key.session_id != first_event_session
            || operation.key.turn_id != interaction.key.turn_id
            || invocation_id != &interaction.key.invocation_id
            || events[3].0.sequence
                != events[2]
                    .0
                    .sequence
                    .checked_add(1)
                    .ok_or_else(|| SessionDbError::InvalidData("sequence overflow".into()))?
            || *result_ref != crate::turn_continuation::turn_continuation_source_ref(&events[2].0)?
        {
            return Err(
                SessionDbError::InvalidData("conflicting combined attachment".into()).into(),
            );
        }
        self.append_event_batch_checked_inner(events, |_| Ok(()), Some(guard))
            .await
            .map_err(Into::into)
    }

    pub(crate) async fn append_turn_continuation_batch(
        &self,
        events: &[(SessionEvent, Option<u64>)],
        guard: &dyn crate::DurableInteractionCommitGuard,
    ) -> Result<(), crate::SessionError> {
        guard.validate()?;
        let Some((first, _)) = events.first() else {
            return Err(SessionDbError::InvalidData("empty continuation batch".into()).into());
        };
        let SessionEventKind::TurnContinuationCommitted { operation } = &first.kind else {
            return Err(SessionDbError::InvalidData("invalid continuation batch".into()).into());
        };
        if matches!(
            operation.transition,
            bcode_session_models::TurnContinuationTransition::AttachSelectedResult { .. }
        ) {
            return Err(SessionDbError::InvalidData(
                "selected settlement requires combined completion".into(),
            )
            .into());
        }
        let expected = crate::turn_continuation::result_event(operation, first)?;
        if events.len() != 1 + usize::from(expected.is_some())
            || expected
                .as_ref()
                .is_some_and(|expected| events.get(1).is_none_or(|(actual, _)| actual != expected))
        {
            return Err(
                SessionDbError::InvalidData("non-atomic continuation result".into()).into(),
            );
        }
        self.append_event_batch_checked_inner(events, |_| Ok(()), Some(guard))
            .await
            .map_err(Into::into)
    }

    pub(crate) async fn turn_continuation_record(
        &self,
        key: &bcode_session_models::TurnContinuationKey,
    ) -> SessionDbResult<Option<bcode_session_models::TurnContinuationRecord>> {
        self.validate_write_readiness().await?;
        let tx = self.db.begin_transaction().await?;
        let generation = last_sequence(&*tx).await?.unwrap_or(0);
        crate::turn_continuation::checkpoint(&*tx, generation).await?;
        let result = crate::turn_continuation::verified_lookup(&*tx, key).await?;
        tx.commit().await?;
        Ok(result)
    }
    /// Exact bounded continuation read with revision fencing, never history replay.
    /// # Errors
    /// Rejects incompatible/stale storage, missing records and stale expected revisions.
    pub async fn read_turn_continuation(
        &self,
        key: &bcode_session_models::TurnContinuationKey,
        revision: u64,
    ) -> SessionDbResult<bcode_session_models::TurnContinuationRecord> {
        let record = self
            .turn_continuation_record(key)
            .await?
            .ok_or_else(|| SessionDbError::InvalidData("missing continuation".into()))?;
        if record.receipt.revision != revision {
            return Err(SessionDbError::InvalidData(
                "stale continuation revision".into(),
            ));
        }
        Ok(record)
    }
    pub(crate) async fn turn_continuation_retry(
        &self,
        operation: &bcode_session_models::TurnContinuationOperation,
    ) -> SessionDbResult<Option<bcode_session_models::TurnContinuationReceipt>> {
        self.validate_write_readiness().await?;
        let tx = self.db.begin_transaction().await?;
        let generation = last_sequence(&*tx).await?.unwrap_or(0);
        crate::turn_continuation::checkpoint(&*tx, generation).await?;
        let receipt = crate::turn_continuation::retry(&*tx, operation).await?;
        tx.commit().await?;
        Ok(receipt)
    }

    /// Read one exact retained continuation operation/receipt after restart.
    /// # Errors
    /// Rejects malformed identity, stale projections or corrupt receipt evidence.
    pub async fn turn_continuation_operation(
        &self,
        key: &bcode_session_models::TurnContinuationKey,
        operation_id: &str,
    ) -> SessionDbResult<Option<bcode_session_models::TurnContinuationOperationRecord>> {
        self.validate_write_readiness().await?;
        let tx = self.db.begin_transaction().await?;
        let generation = last_sequence(&*tx).await?.unwrap_or(0);
        crate::turn_continuation::checkpoint(&*tx, generation).await?;
        let result = crate::turn_continuation::operation(&*tx, key, operation_id).await?;
        tx.commit().await?;
        Ok(result)
    }

    pub(crate) async fn append_durable_interaction_batch(
        &self,
        events: &[(SessionEvent, Option<u64>)],
        guard: &dyn crate::DurableInteractionCommitGuard,
    ) -> Result<(), crate::SessionError> {
        guard.validate()?;
        validate_durable_interaction_batch(events)?;
        if let Some((
            SessionEvent {
                kind: SessionEventKind::DurableInteractionCommitted { operation },
                ..
            },
            _,
        )) = events.first()
            && matches!(
                operation.transition,
                bcode_session_models::DurableInteractionTransition::Complete { .. }
            )
            && self
                .db
                .table_exists("turn_continuation_members")
                .await
                .map_err(SessionDbError::from)?
            && self
                .db
                .select("turn_continuation_members")
                .columns(&["continuation_key"])
                .where_eq("invocation_id", operation.key.invocation_id.clone())
                .execute_first(&**self.db)
                .await
                .map_err(SessionDbError::from)?
                .is_some()
        {
            return Err(SessionDbError::InvalidData(
                "bound completion requires atomic continuation attachment".into(),
            )
            .into());
        }
        self.append_event_batch_checked_inner(events, |_| Ok(()), Some(guard))
            .await
            .map_err(Into::into)
    }

    pub(crate) async fn durable_interaction_retry(
        &self,
        operation: &bcode_session_models::DurableInteractionOperation,
    ) -> SessionDbResult<Option<bcode_session_models::DurableInteractionReceipt>> {
        self.validate_write_readiness().await?;
        let generation = last_sequence(&**self.db).await?.unwrap_or(0);
        crate::durable_interaction::validate_checkpoint(&**self.db, generation).await?;
        crate::durable_interaction::retry(&**self.db, operation).await
    }

    /// Exact invocation/exchange evidence in one current-compatible read snapshot.
    /// # Errors
    /// Rejects missing, mismatched, oversized, incompatible or projection-stale source records.
    pub async fn durable_interaction_facts(
        &self,
        invocation_sequence: u64,
        exchange_sequence: u64,
    ) -> SessionDbResult<crate::DurableInteractionFacts> {
        self.validate_write_readiness().await?;
        let tx = self.db.begin_transaction().await?;
        let generation = last_sequence(&*tx)
            .await?
            .ok_or_else(|| SessionDbError::InvalidData("missing durable source".into()))?;
        validate_storage_writer_contract(&*tx).await?;
        let probe = SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: generation
                .checked_add(1)
                .ok_or_else(|| SessionDbError::InvalidData("generation overflow".into()))?,
            timestamp_ms: 0,
            session_id: self.session_id,
            provenance: None,
            kind: SessionEventKind::SessionRenamed { name: None },
        };
        validate_append_preconditions_without_writer(&*tx, &probe).await?;
        let result = crate::durable_interaction::facts(
            &*tx,
            self.session_id,
            invocation_sequence,
            exchange_sequence,
            generation,
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    /// Exact invocation/exchange evidence in one current-compatible read snapshot.
    /// # Errors
    /// Rejects missing, mismatched, oversized, incompatible or projection-stale source records.
    pub async fn durable_interaction_exchange_facts(
        &self,
        invocation_sequence: u64,
        exchange_id: &str,
    ) -> SessionDbResult<crate::DurableInteractionFacts> {
        self.validate_write_readiness().await?;
        let tx = self.db.begin_transaction().await?;
        let generation = last_sequence(&*tx)
            .await?
            .ok_or_else(|| SessionDbError::InvalidData("missing durable source".into()))?;
        validate_storage_writer_contract(&*tx).await?;
        let probe = SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: generation
                .checked_add(1)
                .ok_or_else(|| SessionDbError::InvalidData("generation overflow".into()))?,
            timestamp_ms: 0,
            session_id: self.session_id,
            provenance: None,
            kind: SessionEventKind::SessionRenamed { name: None },
        };
        validate_append_preconditions_without_writer(&*tx, &probe).await?;
        let result = crate::durable_interaction::exchange_facts(
            &*tx,
            self.session_id,
            invocation_sequence,
            exchange_id,
            generation,
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    /// Exact invocation/exchange evidence in one current-compatible read snapshot.
    /// # Errors
    /// Rejects missing, mismatched, oversized, incompatible or projection-stale source records.
    pub async fn durable_interaction_source(
        &self,
        invocation_id: &str,
        exchange_id: &str,
    ) -> SessionDbResult<crate::DurableInteractionFacts> {
        crate::durable_interaction::validate_source_ids(invocation_id, exchange_id)?;
        self.validate_write_readiness().await?;
        let tx = self.db.begin_transaction().await?;
        let generation = last_sequence(&*tx)
            .await?
            .ok_or_else(|| SessionDbError::InvalidData("missing durable source".into()))?;
        validate_storage_writer_contract(&*tx).await?;
        let probe = SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: generation
                .checked_add(1)
                .ok_or_else(|| SessionDbError::InvalidData("generation overflow".into()))?,
            timestamp_ms: 0,
            session_id: self.session_id,
            provenance: None,
            kind: SessionEventKind::SessionRenamed { name: None },
        };
        validate_append_preconditions_without_writer(&*tx, &probe).await?;
        let result = crate::durable_interaction::source(
            &*tx,
            self.session_id,
            invocation_id,
            exchange_id,
            generation,
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    /// Read an exact retained operation and receipt, including the original input digest.
    /// # Errors
    /// Rejects stale projections, invalid identities or conflicting canonical/receipt evidence.
    pub async fn durable_interaction_operation(
        &self,
        key: &bcode_session_models::DurableInteractionKey,
        operation_id: &str,
    ) -> SessionDbResult<Option<crate::DurableInteractionOperationRecord>> {
        self.validate_write_readiness().await?;
        let tx = self.db.begin_transaction().await?;
        let generation = last_sequence(&*tx)
            .await?
            .ok_or_else(|| SessionDbError::InvalidData("missing durable source".into()))?;
        crate::durable_interaction::validate_checkpoint(&*tx, generation).await?;
        validate_storage_writer_contract(&*tx).await?;
        let probe = SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: generation
                .checked_add(1)
                .ok_or_else(|| SessionDbError::InvalidData("generation overflow".into()))?,
            timestamp_ms: 0,
            session_id: self.session_id,
            provenance: None,
            kind: SessionEventKind::SessionRenamed { name: None },
        };
        validate_append_preconditions_without_writer(&*tx, &probe).await?;
        let result = crate::durable_interaction::retained_operation(
            &*tx,
            self.session_id,
            key,
            operation_id,
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    /// Read one bounded checkpoint without replay or repair.
    /// # Errors
    /// Rejects disabled compatibility, stale projections and storage damage.
    pub async fn durable_interaction(
        &self,
        key: &bcode_session_models::DurableInteractionKey,
    ) -> SessionDbResult<Option<bcode_session_models::DurableInteractionRecord>> {
        self.validate_write_readiness().await?;
        let tx = self.db.begin_transaction().await?;
        let generation = last_sequence(&*tx).await?.unwrap_or(0);
        crate::durable_interaction::validate_checkpoint(&*tx, generation).await?;
        let record = crate::durable_interaction::lookup(&*tx, key).await?;
        tx.commit().await?;
        Ok(record)
    }

    /// Look up a durable wait by canonical invocation, without scanning history.
    /// # Errors
    /// Rejects disabled compatibility, stale projections and ambiguous/corrupt bindings.
    pub async fn durable_interaction_for_invocation(
        &self,
        invocation_id: &str,
    ) -> SessionDbResult<Option<bcode_session_models::DurableInteractionRecord>> {
        if invocation_id.trim().is_empty()
            || invocation_id.len() > bcode_session_models::MAX_DURABLE_INTERACTION_ID_BYTES
        {
            return Err(SessionDbError::InvalidData(
                "invalid durable invocation identity".into(),
            ));
        }
        self.validate_write_readiness().await?;
        let tx = self.db.begin_transaction().await?;
        let generation = last_sequence(&*tx).await?.unwrap_or(0);
        crate::durable_interaction::validate_checkpoint(&*tx, generation).await?;
        let rows = tx
            .select("durable_interactions")
            .columns(&["interaction_key"])
            .where_eq("invocation_id", invocation_id.to_owned())
            .limit(2)
            .execute(&*tx)
            .await?;
        if rows.len() > 1 {
            return Err(SessionDbError::InvalidData(
                "ambiguous durable invocation".into(),
            ));
        }
        let record = if let Some(row) = rows.first() {
            let text = required_string(row, "interaction_key")?;
            if text.len() > 4096 {
                return Err(SessionDbError::InvalidData(
                    "invalid durable interaction key".into(),
                ));
            }
            let key: bcode_session_models::DurableInteractionKey = serde_json::from_str(&text)?;
            if key.invocation_id != invocation_id {
                return Err(SessionDbError::InvalidData(
                    "inconsistent durable invocation".into(),
                ));
            }
            crate::durable_interaction::lookup(&*tx, &key).await?
        } else {
            None
        };
        tx.commit().await?;
        Ok(record)
    }

    /// Read metadata-only recovery locators pinned to a canonical tail.
    /// # Errors
    /// Rejects invalid bounds, stale generations/projections and storage damage.
    pub async fn durable_interaction_page(
        &self,
        query: &bcode_session_models::DurableInteractionQuery,
    ) -> SessionDbResult<bcode_session_models::DurableInteractionPage> {
        self.validate_write_readiness().await?;
        let tx = self.db.begin_transaction().await?;
        let generation = last_sequence(&*tx).await?.unwrap_or(0);
        let page = crate::durable_interaction::page(&*tx, query, generation).await?;
        tx.commit().await?;
        Ok(page)
    }

    #[cfg(test)]
    pub(crate) async fn append_guarded_test_batch(
        &self,
        events: &[(SessionEvent, Option<u64>)],
        guard: &dyn crate::DurableInteractionCommitGuard,
    ) -> SessionDbResult<()> {
        self.append_event_batch_checked_inner(events, |_| Ok(()), Some(guard))
            .await
    }

    async fn append_event_batch_checked(
        &self,
        events: &[(SessionEvent, Option<u64>)],
        check: impl FnMut(usize) -> SessionDbResult<()> + Send,
    ) -> SessionDbResult<()> {
        self.append_event_batch_checked_inner(events, check, None)
            .await
    }

    async fn append_event_batch_checked_inner(
        &self,
        events: &[(SessionEvent, Option<u64>)],
        mut check: impl FnMut(usize) -> SessionDbResult<()> + Send,
        guard: Option<&dyn crate::DurableInteractionCommitGuard>,
    ) -> SessionDbResult<()> {
        if events.is_empty() {
            return Ok(());
        }
        validate_interaction_guard(guard)?;
        let tx = self.db.begin_transaction().await?;
        validate_interaction_guard(guard)?;
        configure_turso_connection(&*tx).await?;
        validate_storage_writer_contract(&*tx).await?;
        // Validate bound Complete against the entire proposed transaction while the same
        // write transaction owns the membership read. No independent completion can leave
        // a committed result without its continuation attachment.
        crate::turn_continuation::validate_atomic_attachments(&*tx, events).await?;
        for (index, (event, activity_timestamp_ms)) in events.iter().enumerate() {
            if matches!(
                event.kind,
                SessionEventKind::DurableInteractionCommitted { .. }
                    | SessionEventKind::TurnContinuationCommitted { .. }
            ) && guard.is_none()
            {
                return Err(SessionDbError::InvalidData(
                    "durable interaction requires typed atomic append".into(),
                ));
            }
            validate_interaction_guard(guard)?;
            let verified_tail = index
                .checked_sub(1)
                .map(|previous| events[previous].0.sequence);
            validate_append_preconditions_inner(&*tx, event, verified_tail).await?;
            append_event_projections(&*tx, event, *activity_timestamp_ms).await?;
            validate_append_postconditions(&*tx, event).await?;
            check(index + 1)?;
            validate_interaction_guard(guard)?;
        }
        validate_interaction_guard(guard)?;
        tx.commit().await?;
        Ok(())
    }

    /// Append an event with the manager-assigned activity timestamp.
    ///
    /// # Errors
    ///
    /// Returns an error if event serialization, event insertion, projection updates, or commit
    /// fail.
    async fn append_event_for_writer_epoch(
        &self,
        event: &SessionEvent,
        activity_timestamp_ms: Option<u64>,
        writer_epoch: u32,
    ) -> SessionDbResult<()> {
        let tx = self.db.begin_transaction().await?;
        configure_turso_connection(&*tx).await?;
        validate_storage_writer_contract_for_epoch(&*tx, writer_epoch).await?;
        validate_append_preconditions_without_writer(&*tx, event).await?;
        append_event_projections(&*tx, event, activity_timestamp_ms).await?;
        validate_append_postconditions(&*tx, event).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Append an event with the manager-assigned activity timestamp.
    ///
    /// # Errors
    ///
    /// Returns an error if writer compatibility, event insertion, projection updates, or commit
    /// fail.
    pub async fn append_event_with_activity_timestamp(
        &self,
        event: &SessionEvent,
        activity_timestamp_ms: Option<u64>,
    ) -> SessionDbResult<()> {
        self.append_event_for_writer_epoch(
            event,
            activity_timestamp_ms,
            CURRENT_SESSION_STORAGE_WRITER_EPOCH,
        )
        .await
    }
    /// Append usage facts and its disposable cost in the same transaction.
    ///
    /// # Errors
    ///
    /// Returns an error on writer incompatibility, invalid facts, or transaction failure.
    pub async fn append_event_with_cost(
        &self,
        event: &SessionEvent,
        cost: Option<&bcode_session_models::SessionCostEstimate>,
        activity_timestamp_ms: Option<u64>,
    ) -> SessionDbResult<()> {
        if let (SessionEventKind::ModelUsage { usage, .. }, Some(cost)) = (&event.kind, cost) {
            let mut validation = usage.clone();
            validation.cost = Some(cost.clone());
            validation
                .validate()
                .map_err(|column| SessionDbError::InvalidRow { column })?;
        }
        let tx = self.db.begin_transaction().await?;
        configure_turso_connection(&*tx).await?;
        validate_storage_writer_contract(&*tx).await?;
        validate_append_preconditions_without_writer(&*tx, event).await?;
        append_event_projections(&*tx, event, activity_timestamp_ms).await?;
        if let Some(cost) = cost {
            set_projected_request_cost(&*tx, event, cost).await?;
        }
        validate_append_postconditions(&*tx, event).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Append a canonical usage event with private billing evidence.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid evidence, writer ownership, or atomic commit failure.
    pub async fn append_event_with_original(
        &self,
        event: &SessionEvent,
        cost: Option<&bcode_session_models::SessionCostEstimate>,
        original: Option<&bcode_session_models::OriginalUsage>,
        activity_timestamp_ms: Option<u64>,
    ) -> SessionDbResult<()> {
        if original.is_none() {
            return self
                .append_event_with_cost(event, cost, activity_timestamp_ms)
                .await;
        }
        if let SessionEventKind::ModelUsage { usage, .. } = &event.kind {
            let mut validation = usage.clone();
            if let Some(cost) = cost {
                validation.cost = Some(cost.clone());
            }
            validation
                .validate()
                .map_err(|column| SessionDbError::InvalidRow { column })?;
        }
        // Evidence is retained only in this canonical private envelope. Public event projections
        // deliberately exclude it, including `latest_usage` and ordinary export/history.
        let payload = crate::persisted::encode_session_event_with_original(event, original)
            .map_err(|column| SessionDbError::InvalidRow { column })?;
        let tx = self.db.begin_transaction().await?;
        configure_turso_connection(&*tx).await?;
        validate_storage_writer_contract(&*tx).await?;
        validate_append_preconditions_without_writer(&*tx, event).await?;
        if matches!(event.kind, SessionEventKind::ModelUsage { .. }) {
            validate_original_usage_duplicate(&*tx, event, original).await?;
        }
        crate::db_event_store::insert_event_payload(&*tx, event, activity_timestamp_ms, payload)
            .await?;
        project_appended_event(&*tx, event).await?;
        if let Some(cost) = cost {
            set_projected_request_cost(&*tx, event, cost).await?;
        }
        if let Some(original) = original {
            let mut summary = read_session_usage_summary(&*tx).await?;
            summary.original_usage_capture_issue = original.capture_issue;
            tx.update("session_usage_projection")
                .value("summary_json", serde_json::to_string(&summary)?)
                .where_eq("projection_id", 1)
                .execute(&*tx)
                .await?;
        }
        validate_append_postconditions(&*tx, event).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Bring the session up to the schema steps and extension projections this build maintains.
    ///
    /// Runs while this build owns the session for writing, before it is used. It never records a
    /// storage feature, so it does not narrow which builds can use the session.
    ///
    /// # Errors
    /// Features this build lacks for writing, a non-additive schema step, a damaged extension
    /// checkpoint, or database failures.
    pub async fn upgrade_storage_on_load(&self) -> SessionDbResult<()> {
        crate::db_storage_features::validate_storage_feature_access(&**self.db, true).await?;
        crate::storage_upgrade::apply_schema_steps(
            &**self.db,
            crate::storage_upgrade::SCHEMA_STEPS,
        )
        .await?;
        crate::storage_upgrade::catch_up_extension_projections(
            &**self.db,
            self.session_id,
            crate::storage_upgrade::EXTENSION_PROJECTIONS,
            crate::storage_upgrade::CATCH_UP_PAGE_EVENTS,
        )
        .await?;
        Ok(())
    }

    /// Validate that the next canonical append can begin without mutating the database.
    ///
    /// # Errors
    ///
    /// Returns a typed writer/projection error when append preconditions are not satisfied.
    pub async fn validate_write_readiness(&self) -> SessionDbResult<()> {
        validate_storage_writer_contract(&**self.db).await?;
        crate::db_storage_features::validate_storage_feature_access(&**self.db, true).await?;
        let next_sequence = self
            .last_event_sequence()
            .await?
            .map_or(0, |sequence| sequence.saturating_add(1));
        let probe = SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: next_sequence,
            timestamp_ms: 0,
            session_id: self.session_id,
            provenance: None,
            kind: SessionEventKind::SessionRenamed { name: None },
        };
        validate_append_preconditions_without_writer(&**self.db, &probe).await
    }

    /// Verify current read compatibility and projection readiness in one read snapshot.
    ///
    /// This does not acquire writer ownership, repair projections, or replay history.
    /// # Errors
    /// Rejects unsupported storage, inconsistent projections and database failures.
    pub async fn validate_read_readiness(&self) -> SessionDbResult<()> {
        let transaction = self.db.begin_transaction().await?;
        let result = async {
            validate_storage_writer_contract(&*transaction).await?;
            crate::db_storage_features::validate_storage_feature_access(&*transaction, false)
                .await?;
            let next_sequence = last_sequence(&*transaction)
                .await?
                .map_or(0, |sequence| sequence.saturating_add(1));
            let probe = SessionEvent {
                schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
                sequence: next_sequence,
                timestamp_ms: 0,
                session_id: self.session_id,
                provenance: None,
                kind: SessionEventKind::SessionRenamed { name: None },
            };
            validate_append_preconditions_without_writer(&*transaction, &probe).await
        }
        .await;
        let release = transaction.rollback().await;
        result?;
        release?;
        Ok(())
    }

    /// Validate bounded current-open readiness for a database already classified current.
    ///
    /// # Errors
    ///
    /// Returns an error if the current writer contract or append projections are not ready.
    pub async fn current_open_readiness_known_current(&self) -> SessionDbResult<()> {
        self.validate_write_readiness().await
    }

    /// Return a materialized projection's stored schema version, if present.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails or its row is invalid.
    pub async fn materialized_projection_schema_version(
        &self,
        projection: MaterializedProjection,
    ) -> SessionDbResult<Option<u64>> {
        let row = self
            .db
            .select("projection_checkpoints")
            .columns(&["projection_version"])
            .where_eq("projection_name", projection.as_str())
            .execute_first(&**self.db)
            .await?;
        row.as_ref()
            .map(|row| required_i64(row, "projection_version").map(i64_to_u64))
            .transpose()
    }

    /// Return the last event sequence processed by a materialized projection, if known.
    ///
    /// # Errors
    ///
    /// Returns an error if the checkpoint query fails or returns an invalid row.
    pub async fn materialized_projection_checkpoint(
        &self,
        projection: MaterializedProjection,
    ) -> SessionDbResult<Option<u64>> {
        self.projection_checkpoint(projection.as_str()).await
    }

    async fn projection_checkpoint(&self, projection_name: &str) -> SessionDbResult<Option<u64>> {
        let row = self
            .db
            .select("projection_checkpoints")
            .columns(&["last_event_seq"])
            .where_eq("projection_name", projection_name)
            .execute_first(&**self.db)
            .await?;

        row.as_ref()
            .map(|row| required_i64(row, "last_event_seq").map(i64_to_u64))
            .transpose()
    }

    /// Read a bounded page of normalized request contributions without replay or repricing.
    ///
    /// The primary-key scan is bounded before applying the time filter. Callers must follow
    /// continuation keys even for empty pages and restart if the accounting generation changes.
    ///
    /// # Errors
    /// Returns an error for invalid queries, stale projections, changed generations, or corrupt rows.
    pub async fn usage_page(
        &self,
        query: &bcode_session_models::SessionUsageQuery,
    ) -> SessionDbResult<bcode_session_models::SessionUsagePage> {
        use bcode_session_models::{SessionUsageEntry, SessionUsageGeneration, SessionUsagePage};

        let invalid = |column| SessionDbError::InvalidRow { column };
        query.validate().map_err(invalid)?;
        let before = self.session_usage_summary().await?;
        let generation = SessionUsageGeneration {
            through_sequence: before.through_sequence,
            cost_revision: before.cost_revision,
        };
        if query
            .generation
            .is_some_and(|expected| expected != generation)
        {
            return Err(invalid(
                "usage accounting generation changed; restart query".into(),
            ));
        }
        let rows = self
            .db
            .select("session_usage_requests")
            .columns(&[
                "request_key",
                "event_seq",
                "first_observed_at_ms",
                "usage_json",
                "cost_json",
            ])
            .where_gt("request_key", query.after.clone().unwrap_or_default())
            .sort("request_key", SortDirection::Asc)
            .limit(query.limit as usize)
            .execute(&**self.db)
            .await?;
        let scanned =
            u32::try_from(rows.len()).map_err(|_| invalid("usage page overflow".into()))?;
        let mut entries = Vec::new();
        let mut last_key = None;
        for row in rows {
            let key = required_string(&row, "request_key")?;
            let first_observed_at_ms = u64::try_from(required_i64(&row, "first_observed_at_ms")?)
                .map_err(|_| invalid("negative request timestamp".into()))?;
            last_key = Some(key.clone());
            if !query.range.contains(first_observed_at_ms) {
                continue;
            }
            let mut usage: SessionTokenUsage =
                serde_json::from_str(&required_string(&row, "usage_json")?)?;
            // Never fall back to a historical estimate embedded in normalized facts.
            usage.cost = optional_string(&row, "cost_json")
                .map(|json| serde_json::from_str(&json))
                .transpose()?;
            usage.validate().map_err(invalid)?;
            let canonical = self
                .db
                .select("events")
                .columns(&["payload"])
                .where_eq("event_seq", required_i64(&row, "event_seq")?)
                .execute_first(&**self.db)
                .await?
                .ok_or_else(|| invalid("missing canonical usage evidence".into()))?;
            let evidence =
                crate::persisted::original_usage(&required_string(&canonical, "payload")?)
                    .map_err(invalid)?
                    .map(|original| bcode_session_models::SessionUsageEvidence {
                        complete: original.complete,
                        report_count: original.reports.len(),
                        capture_issue: original.capture_issue,
                    });
            entries.push(SessionUsageEntry {
                key,
                first_observed_at_ms,
                usage,
                evidence,
            });
        }
        let after = self.session_usage_summary().await?;
        if before.through_sequence != after.through_sequence
            || before.cost_revision != after.cost_revision
        {
            return Err(invalid(
                "usage accounting generation changed; restart query".into(),
            ));
        }
        Ok(SessionUsagePage {
            generation,
            entries,
            scanned,
            next_after: if scanned == query.limit {
                last_key
            } else {
                None
            },
        })
    }

    /// Return compact cumulative usage from the checkpointed accounting projection.
    ///
    /// # Errors
    ///
    /// Returns an error when the projection is stale, missing, or malformed.
    pub async fn session_usage_summary(&self) -> SessionDbResult<SessionUsageSummary> {
        let expected = self.last_event_sequence().await?.unwrap_or_default();
        let checkpoint = self
            .materialized_projection_checkpoint(MaterializedProjection::SessionUsage)
            .await?;
        if checkpoint != Some(expected) {
            return Err(SessionDbError::ProjectionStale {
                projection: MaterializedProjection::SessionUsage.as_str(),
                checkpoint,
                expected,
            });
        }
        let mut summary = read_session_usage_summary(&**self.db).await?;
        summary.through_sequence = Some(expected);
        Ok(summary)
    }

    /// Reprice a timestamp interval using an explicit, caller-owned valuation function.
    /// The transaction pages request rows and never rewrites canonical events.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid ranges, stale projections, arithmetic damage, or commit failure.
    pub async fn reprice_usage(
        &self,
        range: bcode_session_models::SessionCostRange,
        price: &(
             dyn Fn(&SessionTokenUsage) -> bcode_session_models::SessionCostEstimate + Send + Sync
         ),
    ) -> SessionDbResult<(u64, SessionUsageSummary)> {
        range
            .validate()
            .map_err(|column| SessionDbError::InvalidRow { column })?;
        self.session_usage_summary().await?;
        let tx = self.db.begin_transaction().await?;
        configure_turso_connection(&*tx).await?;
        validate_storage_writer_contract(&*tx).await?;
        let mut summary = read_session_usage_summary(&*tx).await?;
        let latest_usage = summary.latest_usage.clone();
        let mut cursor = String::new();
        let mut count = 0_u64;
        loop {
            let rows = tx
                .select("session_usage_requests")
                .columns(&["request_key", "usage_json", "cost_json"])
                .where_gte(
                    "first_observed_at_ms",
                    seq_to_value(range.from_timestamp_ms),
                )
                .where_lt("first_observed_at_ms", seq_to_value(range.to_timestamp_ms))
                .where_gt("request_key", cursor.clone())
                .sort("request_key", SortDirection::Asc)
                .limit(128)
                .execute(&*tx)
                .await?;
            if rows.is_empty() {
                break;
            }
            for row in rows {
                cursor = required_string(&row, "request_key")?;
                // Vendor-reported native harness costs are authoritative facts, not valuations.
                if bcode_session_models::is_native_harness_usage_key(&cursor) {
                    continue;
                }
                let mut previous: SessionTokenUsage =
                    serde_json::from_str(&required_string(&row, "usage_json")?)?;
                previous.cost = optional_string(&row, "cost_json")
                    .map(|json| serde_json::from_str(&json))
                    .transpose()?;
                let mut facts = previous.clone();
                facts.cost = None;
                let cost = price(&facts);
                let mut next = previous.clone();
                next.cost = Some(cost.clone());
                next.validate()
                    .map_err(|column| SessionDbError::InvalidRow { column })?;
                crate::usage::replace(&mut summary, Some(&previous), &next)
                    .map_err(|column| SessionDbError::InvalidRow { column })?;
                tx.update("session_usage_requests")
                    .value("cost_json", serde_json::to_string(&cost)?)
                    .where_eq("request_key", cursor.clone())
                    .execute(&*tx)
                    .await?;
                count += 1;
            }
        }
        summary.latest_usage = latest_usage;
        summary.cost_revision =
            summary
                .cost_revision
                .checked_add(1)
                .ok_or_else(|| SessionDbError::InvalidRow {
                    column: "cost_revision overflow".to_owned(),
                })?;
        tx.upsert("session_usage_projection")
            .unique(&["projection_id"])
            .value("projection_id", DatabaseValue::Int32(1))
            .value("summary_json", serde_json::to_string(&summary)?)
            .execute(&*tx)
            .await?;
        tx.commit().await?;
        summary.through_sequence = self.last_event_sequence().await?;
        Ok((count, summary))
    }

    /// Stage revised normalization outside a write transaction, then atomically publish it.
    ///
    /// # Errors
    ///
    /// Returns an error if normalization fails, ownership changes, or usage changes before commit.
    pub async fn renormalize_usage(
        &self,
        range: bcode_session_models::SessionCostRange,
        normalize: crate::actor::UsageNormalizer,
    ) -> SessionDbResult<(u64, SessionUsageSummary)> {
        range
            .validate()
            .map_err(|column| SessionDbError::InvalidRow { column })?;
        let initial = self.session_usage_summary().await?;
        self.clear_usage_staging().await?;
        let mut cursor = String::new();
        let mut count = 0;
        loop {
            let rows = self
                .db
                .select("session_usage_requests")
                .columns(&["request_key", "usage_json", "event_seq"])
                .where_gte(
                    "first_observed_at_ms",
                    seq_to_value(range.from_timestamp_ms),
                )
                .where_lt("first_observed_at_ms", seq_to_value(range.to_timestamp_ms))
                .where_gt("request_key", cursor.clone())
                .sort("request_key", SortDirection::Asc)
                .limit(128)
                .execute(&**self.db)
                .await?;
            if rows.is_empty() {
                break;
            }
            for row in rows {
                cursor = required_string(&row, "request_key")?;
                // Native harness usage has no provider billing evidence to renormalize.
                if bcode_session_models::is_native_harness_usage_key(&cursor) {
                    continue;
                }
                let sequence = required_i64(&row, "event_seq")?.cast_unsigned();
                let usage: SessionTokenUsage =
                    serde_json::from_str(&required_string(&row, "usage_json")?)?;
                let canonical = self
                    .db
                    .select("events")
                    .columns(&["payload"])
                    .where_eq("event_seq", seq_to_value(sequence))
                    .execute_first(&**self.db)
                    .await?
                    .ok_or_else(|| SessionDbError::InvalidRow {
                        column: "missing usage event".into(),
                    })?;
                let original =
                    crate::persisted::original_usage(&required_string(&canonical, "payload")?)
                        .map_err(|column| SessionDbError::InvalidRow { column })?;
                let valuation = normalize(bcode_session_models::SessionUsageSource {
                    sequence,
                    usage: usage.clone(),
                    original,
                })
                .await
                .map_err(|column| SessionDbError::InvalidRow { column })?;
                validate_renormalized_usage(&usage, &valuation)?;
                self.db
                    .insert("usage_valuation_staging")
                    .value("request_key", cursor.clone())
                    .value("usage_json", serde_json::to_string(&valuation.usage)?)
                    .value("cost_json", serde_json::to_string(&valuation.cost)?)
                    .execute(&**self.db)
                    .await?;
                count += 1;
            }
        }
        self.publish_staged_usage(initial, count).await
    }

    /// Explicitly discard incomplete staging after an unsuccessful normalization pass.
    ///
    /// # Errors
    ///
    /// Returns an error if the disposable staging table cannot be cleared.
    pub async fn clear_usage_staging(&self) -> SessionDbResult<()> {
        self.db
            .delete("usage_valuation_staging")
            .execute(&**self.db)
            .await?;
        Ok(())
    }

    async fn publish_staged_usage(
        &self,
        initial: SessionUsageSummary,
        count: u64,
    ) -> SessionDbResult<(u64, SessionUsageSummary)> {
        let tx = self.db.begin_transaction().await?;
        configure_turso_connection(&*tx).await?;
        validate_storage_writer_contract(&*tx).await?;
        let mut summary = read_session_usage_summary(&*tx).await?;
        if last_sequence(&*tx).await? != initial.through_sequence
            || summary.cost_revision != initial.cost_revision
        {
            return Err(SessionDbError::InvalidRow {
                column: "usage changed during repricing".into(),
            });
        }
        let latest_request = summary
            .latest_usage
            .as_ref()
            .and_then(|usage| usage.request_id.clone());
        let mut cursor = String::new();
        loop {
            let rows = tx
                .select("usage_valuation_staging")
                .columns(&["request_key", "usage_json", "cost_json"])
                .where_gt("request_key", cursor.clone())
                .sort("request_key", SortDirection::Asc)
                .limit(128)
                .execute(&*tx)
                .await?;
            if rows.is_empty() {
                break;
            }
            for row in rows {
                cursor = required_string(&row, "request_key")?;
                let current = tx
                    .select("session_usage_requests")
                    .columns(&["usage_json", "cost_json"])
                    .where_eq("request_key", cursor.clone())
                    .execute_first(&*tx)
                    .await?
                    .ok_or_else(|| SessionDbError::InvalidRow {
                        column: "request missing during repricing".into(),
                    })?;
                let mut previous: SessionTokenUsage =
                    serde_json::from_str(&required_string(&current, "usage_json")?)?;
                previous.cost = serde_json::from_str(&required_string(&current, "cost_json")?)?;
                let mut next: SessionTokenUsage =
                    serde_json::from_str(&required_string(&row, "usage_json")?)?;
                next.cost = Some(serde_json::from_str(&required_string(&row, "cost_json")?)?);
                let latest = summary.latest_usage.clone();
                crate::usage::replace(&mut summary, Some(&previous), &next)
                    .map_err(|column| SessionDbError::InvalidRow { column })?;
                if next.request_id != latest_request {
                    summary.latest_usage = latest;
                }
                tx.update("session_usage_requests")
                    .value("usage_json", required_string(&row, "usage_json")?)
                    .value("cost_json", required_string(&row, "cost_json")?)
                    .where_eq("request_key", cursor.clone())
                    .execute(&*tx)
                    .await?;
            }
        }
        summary.cost_revision =
            summary
                .cost_revision
                .checked_add(1)
                .ok_or_else(|| SessionDbError::InvalidRow {
                    column: "cost revision overflow".into(),
                })?;
        tx.update("session_usage_projection")
            .value("summary_json", serde_json::to_string(&summary)?)
            .where_eq("projection_id", 1)
            .execute(&*tx)
            .await?;
        tx.delete("usage_valuation_staging").execute(&*tx).await?;
        tx.commit().await?;
        summary.through_sequence = initial.through_sequence;
        Ok((count, summary))
    }

    /// Return the skills active at the canonical tail, without replaying history.
    ///
    /// # Errors
    ///
    /// Returns an error if the projection is ahead of history, or rows cannot be read.
    pub async fn active_skills(
        &self,
    ) -> SessionDbResult<std::collections::BTreeSet<bcode_skill_models::SkillId>> {
        Ok(self.active_skill_activations().await?.into_keys().collect())
    }

    /// Return the skills active at the canonical tail, each with the sequence of the event that
    /// activated it last, without replaying history.
    ///
    /// # Errors
    ///
    /// Returns an error if the projection is ahead of history, or rows cannot be read.
    pub async fn active_skill_activations(
        &self,
    ) -> SessionDbResult<BTreeMap<bcode_skill_models::SkillId, u64>> {
        crate::db_active_skills::active_skills(&**self.db, self.session_id).await
    }

    /// Return the last model change that no skill made, without replaying history.
    ///
    /// # Errors
    ///
    /// Returns an error if the projection is ahead of history, or rows cannot be read.
    pub async fn last_model_choice(&self) -> SessionDbResult<Option<SessionEvent>> {
        crate::db_model_choice::last_model_choice(&**self.db, self.session_id).await
    }

    /// The active skills for a session's loaded state, or `None` when they cannot be read.
    ///
    /// The session stays usable without them; only asking for its active skills fails.
    pub(crate) async fn loadable_active_skills(
        &self,
    ) -> Option<BTreeMap<bcode_skill_models::SkillId, u64>> {
        self.active_skill_activations()
            .await
            .inspect_err(|error| {
                tracing::warn!(session_id = %self.session_id, %error, "active skills are unreadable");
            })
            .ok()
    }

    /// Return the user's own inputs, oldest first, from the input-history projections.
    ///
    /// Producer submissions (those whose admission carries a turn origin) are left out wherever
    /// the user-input projection has classified them.
    ///
    /// # Errors
    ///
    /// Returns an error if the projection query fails.
    pub async fn input_history(&self) -> SessionDbResult<Vec<SessionInputHistoryEntry>> {
        crate::db_user_input_history::input_history(&**self.db).await
    }

    /// Return one bounded newest-first page of the user's own inputs.
    ///
    /// # Errors
    ///
    /// Returns an error if the bounded projection query fails.
    pub async fn input_history_page(
        &self,
        before_sequence: Option<u64>,
        limit: usize,
    ) -> SessionDbResult<Vec<SessionInputHistoryEntry>> {
        crate::db_user_input_history::input_history_page(&**self.db, before_sequence, limit).await
    }

    /// Return the newest of the user's own inputs before `before` that `limits` allows.
    pub(crate) async fn input_history_window(
        &self,
        before: Option<u64>,
        limits: InputHistoryLimits,
    ) -> SessionDbResult<SessionInputHistoryPage> {
        crate::db_user_input_history::input_history_window(&**self.db, before, limits).await
    }

    /// Return `(created_at_ms, updated_at_ms)` from stored event activity timestamps.
    ///
    /// # Errors
    ///
    /// Returns an error if bounded event timestamp queries fail or rows are malformed.
    pub async fn activity_bounds(&self) -> SessionDbResult<Option<(u64, u64)>> {
        let first = self
            .db
            .select("events")
            .columns(&["created_at_ms"])
            .sort("event_seq", SortDirection::Asc)
            .limit(1)
            .execute_first(&**self.db)
            .await?
            .and_then(|row| row.get("created_at_ms").and_then(|value| value.as_i64()))
            .map(i64_to_u64);
        let last = self
            .db
            .select("events")
            .columns(&["created_at_ms"])
            .sort("event_seq", SortDirection::Desc)
            .limit(1)
            .execute_first(&**self.db)
            .await?
            .and_then(|row| row.get("created_at_ms").and_then(|value| value.as_i64()))
            .map(i64_to_u64);
        Ok(first.zip(last))
    }

    /// Return all canonical events in sequence order, verifying each row's sequence and session
    /// identity.
    ///
    /// Events of unknown kinds that list an unknown storage feature this build may read past are
    /// preserved as inert history.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails, an event cannot be decoded, or a row's sequence or
    /// session identity does not match.
    pub async fn all_events(&self) -> SessionDbResult<Vec<SessionEvent>> {
        let rows = self
            .db
            .select("events")
            .columns(&["event_seq", "payload"])
            .sort("event_seq", SortDirection::Asc)
            .execute(&**self.db)
            .await?;

        rows.iter()
            .map(|row| strict_event_from_row(row, self.session_id))
            .collect()
    }

    /// Return all canonical events in sequence order using strict persisted DTO
    /// decoding.
    ///
    /// Events are decoded as by [`Self::all_events`], but row sequences and session identities
    /// are not checked against the decoded events.
    ///
    /// # Errors
    ///
    /// Returns an error if the query or event deserialization fails.
    pub async fn all_events_strict(&self) -> SessionDbResult<Vec<SessionEvent>> {
        strict_events(&**self.db).await
    }

    /// Read an initial observation page with aggregate decode admission.
    /// Ordinary history reads retain their existing API and policy.
    /// # Errors
    /// Resource admission is distinct from canonical row, sequence and version failures.
    pub async fn history_page_with_decode_budget(
        &self,
        query: SessionHistoryQuery,
        budget: &mut crate::persisted::EventDecodeBudget,
    ) -> Result<SessionHistoryPage, crate::db_event_store::BudgetedEventRowError> {
        let limit = query.limit.max(1);
        if limit > MAX_SESSION_HISTORY_READ_EVENTS {
            return Err(SessionDbError::HistoryReadLimitExceeded {
                requested: limit,
                maximum: MAX_SESSION_HISTORY_READ_EVENTS,
            }
            .into());
        }
        let mut select = self
            .db
            .select("events")
            .columns(&["event_seq", "payload"])
            .limit(limit.saturating_add(1));
        select = match query.direction {
            SessionHistoryDirection::Forward => {
                let select = if let Some(cursor) = query.cursor {
                    select.where_gte("event_seq", seq_to_value(cursor.sequence))
                } else {
                    select
                };
                select.sort("event_seq", SortDirection::Asc)
            }
            SessionHistoryDirection::Backward => {
                let select = if let Some(cursor) = query.cursor {
                    select.where_lte("event_seq", seq_to_value(cursor.sequence))
                } else {
                    select
                };
                select.sort("event_seq", SortDirection::Desc)
            }
        };
        let rows = select
            .execute(&**self.db)
            .await
            .map_err(SessionDbError::from)?;
        let has_more = rows.len() > limit;
        let next_cursor = rows
            .get(limit)
            .map(|row| -> SessionDbResult<SessionHistoryCursor> {
                Ok(SessionHistoryCursor {
                    sequence: required_non_negative_u64(row, "event_seq")?,
                })
            })
            .transpose()?;
        let mut events = Vec::new();
        for row in rows.iter().take(limit) {
            events.push(crate::db_event_store::strict_event_from_row_with_budget(
                row,
                self.session_id,
                budget,
            )?);
        }
        if matches!(query.direction, SessionHistoryDirection::Backward) {
            events.reverse();
        }
        Ok(SessionHistoryPage {
            session_id: self.session_id,
            events,
            compatibility_issues: Vec::new(),
            next_cursor,
            has_more,
        })
    }

    /// Return a bounded canonical history page without repair or migration.
    ///
    /// # Errors
    /// Returns an error when the requested limit is excessive, the database query fails,
    /// or canonical event rows, sequence numbers, or session identities are invalid.
    pub async fn history_page(
        &self,
        query: SessionHistoryQuery,
    ) -> SessionDbResult<SessionHistoryPage> {
        let limit = query.limit.max(1);
        if limit > MAX_SESSION_HISTORY_READ_EVENTS {
            return Err(SessionDbError::HistoryReadLimitExceeded {
                requested: limit,
                maximum: MAX_SESSION_HISTORY_READ_EVENTS,
            });
        }
        let fetch_limit = limit.saturating_add(1);
        let mut select = self
            .db
            .select("events")
            .columns(&["event_seq", "payload"])
            .limit(fetch_limit);
        select = match query.direction {
            SessionHistoryDirection::Forward => {
                let select = if let Some(cursor) = query.cursor {
                    select.where_gte("event_seq", seq_to_value(cursor.sequence))
                } else {
                    select
                };
                select.sort("event_seq", SortDirection::Asc)
            }
            SessionHistoryDirection::Backward => {
                let select = if let Some(cursor) = query.cursor {
                    select.where_lte("event_seq", seq_to_value(cursor.sequence))
                } else {
                    select
                };
                select.sort("event_seq", SortDirection::Desc)
            }
        };

        let rows = select.execute(&**self.db).await?;
        let has_more = rows.len() > limit;
        let next_cursor = rows
            .get(limit)
            .map(|row| -> SessionDbResult<SessionHistoryCursor> {
                Ok(SessionHistoryCursor {
                    sequence: required_non_negative_u64(row, "event_seq")?,
                })
            })
            .transpose()?;
        let decoded = rows
            .iter()
            .take(limit)
            .map(|row| strict_event_from_row(row, self.session_id))
            .collect::<SessionDbResult<Vec<_>>>()?;
        let compatibility_issues = Vec::new();
        let events = decoded;
        let events = if matches!(query.direction, SessionHistoryDirection::Backward) {
            events.into_iter().rev().collect()
        } else {
            events
        };
        Ok(SessionHistoryPage {
            session_id: self.session_id,
            events,
            compatibility_issues,
            next_cursor,
            has_more,
        })
    }

    /// Return a bounded canonical history window around one sequence.
    ///
    /// # Errors
    ///
    /// Returns an error if the requested window is too large or canonical events cannot be read.
    pub async fn history_around(
        &self,
        query: SessionHistoryAroundQuery,
    ) -> SessionDbResult<SessionHistoryWindow> {
        let limit = query.event_limit();
        if limit > MAX_SESSION_HISTORY_READ_EVENTS {
            return Err(SessionDbError::HistoryReadLimitExceeded {
                requested: limit,
                maximum: MAX_SESSION_HISTORY_READ_EVENTS,
            });
        }
        let start_sequence = query
            .sequence
            .saturating_sub(u64::try_from(query.before).unwrap_or(u64::MAX));
        let end_sequence = query
            .sequence
            .saturating_add(u64::try_from(query.after).unwrap_or(u64::MAX));
        let events = self
            .events_range(start_sequence, end_sequence, limit)
            .await?;
        Ok(SessionHistoryWindow {
            session_id: self.session_id,
            requested_sequence: query.sequence,
            anchor_present: events.iter().any(|event| event.sequence == query.sequence),
            events,
            first_available_sequence: self.first_event_sequence().await?,
            last_available_sequence: self.last_event_sequence().await?,
            compatibility_issues: Vec::new(),
        })
    }

    /// Read the latest exact-key operational compaction evidence, including retirement.
    ///
    /// Reads one indexed locator and one canonical event, independent of turn history.
    /// Missing or stale derived state fails closed without repair.
    ///
    /// # Errors
    /// Returns an error for invalid keys, incompatible envelopes, or damaged storage.
    pub async fn compaction_checkpoint(&self, key: &str) -> SessionDbResult<Option<SessionEvent>> {
        use bcode_session_models::CompactionSynthesisCheckpoint;
        CompactionSynthesisCheckpoint::validate_key(key).map_err(SessionDbError::InvalidData)?;
        if let Some(tail) = self.last_event_sequence().await? {
            let snapshot = projection_checkpoint_snapshot(&**self.db).await?;
            validate_projection_checkpoint_snapshot(&snapshot, tail)?;
        }
        let indexes = self
            .db
            .select("sqlite_master")
            .columns(&["name"])
            .where_eq("type", "index")
            .where_eq("name", "idx_turn_evidence_sequence")
            .limit(1)
            .execute(&**self.db)
            .await?;
        if indexes.is_empty() {
            return Err(SessionDbError::InvalidData(
                "compaction evidence index missing; explicit maintenance required".into(),
            ));
        }
        let rows = self
            .db
            .select("turn_evidence")
            .columns(&["event_seq"])
            .where_eq("turn_id", key.to_owned())
            .where_eq("evidence_kind", "compaction")
            .sort("event_seq", SortDirection::Desc)
            .limit(1)
            .execute(&**self.db)
            .await?;
        let Some(locator) = rows.first() else {
            return Ok(None);
        };
        let sequence = required_i64(locator, "event_seq")?;
        let rows = self
            .db
            .select("events")
            .columns(&["event_seq", "payload"])
            .where_eq("event_seq", DatabaseValue::Int64(sequence))
            .limit(1)
            .execute(&**self.db)
            .await?;
        let row = rows.first().ok_or_else(|| {
            SessionDbError::InvalidData(
                "compaction evidence references a missing canonical event".into(),
            )
        })?;
        let event = strict_event_from_row(row, self.session_id)?;
        let checkpoint = CompactionSynthesisCheckpoint::from_event(&event)
            .map_err(SessionDbError::InvalidData)?;
        if checkpoint
            .as_ref()
            .is_none_or(|record| record.operation_key != key)
        {
            return Err(SessionDbError::InvalidData(
                "compaction evidence disagrees with canonical event".into(),
            ));
        }
        Ok(Some(event))
    }

    /// Return exact canonical terminal evidence, the final correlated response and the latest
    /// provider retry checkpoint for a turn.
    ///
    /// Reads at most three indexed locators and three canonical events. Missing or stale
    /// projections fail closed; this read never rebuilds derived state.
    ///
    /// # Errors
    ///
    /// Returns an error for unavailable, incompatible, stale, or inconsistent storage.
    pub async fn turn_evidence(&self, turn_id: &str) -> SessionDbResult<Vec<SessionEvent>> {
        if let Some(tail) = self.last_event_sequence().await? {
            let snapshot = projection_checkpoint_snapshot(&**self.db).await?;
            validate_projection_checkpoint_snapshot(&snapshot, tail)?;
        }
        let indexes = self
            .db
            .select("sqlite_master")
            .columns(&["name"])
            .where_eq("type", "index")
            .where_eq("name", "idx_turn_evidence_sequence")
            .limit(1)
            .execute(&**self.db)
            .await?;
        if indexes.is_empty() {
            return Err(SessionDbError::InvalidData(
                "turn evidence index missing; explicit maintenance required".into(),
            ));
        }
        let mut events = Vec::new();
        for kind in ["terminal", "output", "retry"] {
            let mut query = self
                .db
                .select("turn_evidence")
                .columns(&["event_seq"])
                .where_eq("turn_id", turn_id.to_owned())
                .where_eq("evidence_kind", kind)
                .limit(1);
            if kind == "output" {
                query = query.sort("segment_order", SortDirection::Desc);
                if let Some(terminal) = events.first() {
                    let terminal: &SessionEvent = terminal;
                    query = query.where_lte("event_seq", seq_to_value(terminal.sequence));
                }
            }
            let rows = query
                .sort(
                    "event_seq",
                    if kind == "terminal" {
                        SortDirection::Asc
                    } else {
                        SortDirection::Desc
                    },
                )
                .execute(&**self.db)
                .await?;
            let Some(locator) = rows.first() else {
                continue;
            };
            let sequence = required_i64(locator, "event_seq")?;
            let rows = self
                .db
                .select("events")
                .columns(&["event_seq", "payload"])
                .where_eq("event_seq", DatabaseValue::Int64(sequence))
                .limit(1)
                .execute(&**self.db)
                .await?;
            let row = rows.first().ok_or_else(|| {
                SessionDbError::InvalidData(
                    "turn evidence references a missing canonical event".into(),
                )
            })?;
            let event = strict_event_from_row(row, self.session_id)?;
            let matches = match &event.kind {
                SessionEventKind::TraceEvent { trace } => {
                    kind == "retry"
                        && trace.turn_id.as_deref() == Some(turn_id)
                        && matches!(&trace.payload, bcode_session_models::SessionTracePayload::ProviderEvent { event_type, .. } if event_type == bcode_session_models::PROVIDER_RETRY_CHECKPOINT_EVENT)
                }
                SessionEventKind::ModelTurnFinished { turn_id: id, .. } => {
                    kind == "terminal" && id == turn_id
                }
                SessionEventKind::AssistantResponseSegment { turn_id: id, .. }
                | SessionEventKind::PositionedAssistantResponseSegment { turn_id: id, .. } => {
                    kind == "output" && id == turn_id
                }
                _ => false,
            };
            if !matches {
                return Err(SessionDbError::InvalidData(
                    "turn evidence disagrees with canonical event".into(),
                ));
            }
            events.push(event);
        }
        events.sort_by_key(|event| event.sequence);
        Ok(events)
    }

    /// Return one bounded structured investigation page from canonical events.
    ///
    /// # Errors
    /// Returns an error if the limit is too large or canonical candidates cannot be decoded.
    pub async fn inspection_page(
        &self,
        query: SessionInspectionQuery,
    ) -> SessionDbResult<SessionInspectionPage> {
        let limit = query.limit.max(1);
        if limit > MAX_SESSION_INSPECTION_EVENTS {
            return Err(SessionDbError::HistoryReadLimitExceeded {
                requested: limit,
                maximum: MAX_SESSION_INSPECTION_EVENTS,
            });
        }
        let candidate_limit = MAX_SESSION_HISTORY_READ_EVENTS.saturating_add(1);
        let event_types = inspection_event_types(query.category)
            .iter()
            .map(|event_type| DatabaseValue::String((*event_type).to_owned()))
            .collect::<Vec<_>>();
        let mut select = self
            .db
            .select("events")
            .columns(&["event_seq", "payload"])
            .where_in("event_type", event_types)
            .limit(candidate_limit);
        select = match query.direction {
            SessionHistoryDirection::Forward => {
                let select = if let Some(cursor) = query.cursor {
                    select.where_gte("event_seq", seq_to_value(cursor.sequence))
                } else {
                    select
                };
                select.sort("event_seq", SortDirection::Asc)
            }
            SessionHistoryDirection::Backward => {
                let select = if let Some(cursor) = query.cursor {
                    select.where_lte("event_seq", seq_to_value(cursor.sequence))
                } else {
                    select
                };
                select.sort("event_seq", SortDirection::Desc)
            }
        };
        let rows = select.execute(&**self.db).await?;
        let scan_limit = rows.len().min(MAX_SESSION_HISTORY_READ_EVENTS);
        let mut events = Vec::new();
        let mut scanned_events = 0;
        let mut continuation_index = None;
        for (index, row) in rows.iter().take(scan_limit).enumerate() {
            scanned_events += 1;
            let event = strict_event_from_row(row, self.session_id)?;
            if inspection_event_matches(query.category, &event.kind) {
                events.push(event);
                if events.len() == limit {
                    continuation_index = Some(index.saturating_add(1));
                    break;
                }
            }
        }
        if continuation_index.is_none() && rows.len() > scan_limit {
            continuation_index = Some(scan_limit);
        }
        let next_cursor = continuation_index
            .and_then(|index| rows.get(index))
            .map(|row| -> SessionDbResult<SessionHistoryCursor> {
                Ok(SessionHistoryCursor {
                    sequence: required_non_negative_u64(row, "event_seq")?,
                })
            })
            .transpose()?;
        if matches!(query.direction, SessionHistoryDirection::Backward) {
            events.reverse();
        }
        Ok(SessionInspectionPage {
            session_id: self.session_id,
            category: query.category,
            events,
            scanned_events,
            compatibility_issues: Vec::new(),
            next_cursor,
            has_more: next_cursor.is_some(),
        })
    }

    /// Return canonical plugin status-note events for one stable note identity.
    ///
    /// # Errors
    ///
    /// Returns an error if event queries or deserialization fail.
    pub async fn plugin_status_note_events(
        &self,
        plugin_id: &str,
        note_id: &str,
    ) -> SessionDbResult<Vec<SessionEvent>> {
        let rows = self
            .db
            .select("events")
            .columns(&["event_seq", "payload"])
            .where_eq(
                "event_type",
                DatabaseValue::String("plugin_status_note".to_owned()),
            )
            .sort("event_seq", SortDirection::Asc)
            .execute(&**self.db)
            .await?;
        let mut events = Vec::new();
        for row in rows {
            let event = strict_event_from_row(&row, self.session_id)?;
            if matches!(
                &event.kind,
                SessionEventKind::PluginStatusNote {
                    plugin_id: event_plugin_id,
                    note_id: event_note_id,
                    ..
                } if event_plugin_id == plugin_id && event_note_id == note_id
            ) {
                events.push(event);
            }
        }
        Ok(events)
    }

    /// Return the next queue-visible submission: the earliest accepted one that is no longer
    /// pending, else the earliest accepted pending one.
    ///
    /// # Errors
    ///
    /// Returns an error if write readiness validation, the query, or record decoding fails.
    pub(crate) async fn submission_queue_head(
        &self,
    ) -> SessionDbResult<Option<bcode_session_models::SubmissionRecord>> {
        self.validate_write_readiness().await?;
        // Input the dispatcher passed over can be older than the activated input it ran next,
        // and an unresolved activation always comes first.
        let mut head = None;
        for pending in [0_i64, 1] {
            if let Some(row) = self
                .db
                .select("submissions")
                .columns(&["record"])
                .where_eq("queue_visible", 1_i64)
                .where_eq("pending", pending)
                .sort("accepted_seq", SortDirection::Asc)
                .limit(1)
                .execute_first(&**self.db)
                .await?
            {
                let record: bcode_session_models::SubmissionRecord =
                    serde_json::from_str(&required_string(&row, "record")?)?;
                if pending == 0 {
                    return Ok(Some(record));
                }
                head = Some(record);
            }
        }
        let work = crate::db_work_submissions::pending(&**self.db, None, None, 1).await?;
        Ok(head
            .into_iter()
            .chain(work)
            .min_by_key(|record| record.receipt.accepted_event_sequence))
    }

    /// Read a bounded page of activated and cancelled submissions, latest acceptance first.
    ///
    /// # Errors
    /// Fails closed on stale projections or invalid storage.
    pub(crate) async fn resolved_submissions(
        &self,
        before: Option<u64>,
        limit: usize,
    ) -> SessionDbResult<Vec<bcode_session_models::SubmissionRecord>> {
        self.validate_write_readiness().await?;
        let mut query = self
            .db
            .select("submissions")
            .columns(&["record"])
            .where_eq("pending", 0_i64)
            .sort("accepted_seq", SortDirection::Desc)
            .limit(limit.min(256));
        if let Some(before) = before {
            query = query.where_lt("accepted_seq", seq_to_value(before));
        }
        query
            .execute(&**self.db)
            .await?
            .iter()
            .map(|row| Ok(serde_json::from_str(&required_string(row, "record")?)?))
            .collect()
    }

    pub(crate) async fn submission_recovery_operation(
        &self,
        operation_id: &str,
    ) -> SessionDbResult<Option<(SessionEventKind, bcode_session_models::SubmissionRecord)>> {
        self.validate_write_readiness().await?;
        if let Some(operation) =
            crate::db_work_submissions::recovery_operation(&**self.db, operation_id).await?
        {
            return Ok(Some(operation));
        }
        crate::submission::recovery_operation(&**self.db, operation_id).await
    }

    /// Read the current projected submission without replay or repair.
    ///
    /// # Errors
    /// Returns an error for invalid storage, stale projections, or malformed records.
    pub async fn submission(
        &self,
        id: &bcode_session_models::SubmissionId,
    ) -> SessionDbResult<Option<bcode_session_models::SubmissionRecord>> {
        self.validate_write_readiness().await?;
        if let Some(record) = crate::submission::lookup(&**self.db, id).await? {
            return Ok(Some(record));
        }
        Ok(crate::db_work_submissions::lookup(&**self.db, id)
            .await?
            .map(|(record, _)| record))
    }

    /// Read the work that was started and is not recorded as over, in acceptance order.
    ///
    /// # Errors
    /// Returns an error for invalid storage, stale projections, or malformed records.
    pub async fn started_work_submissions(
        &self,
    ) -> SessionDbResult<Vec<bcode_session_models::SubmissionRecord>> {
        self.validate_write_readiness().await?;
        crate::db_work_submissions::started(&**self.db).await
    }

    /// Read an acceptance-ordered pending page of at most 256 records, without replay or repair.
    /// # Errors
    /// Fails closed on stale projections or invalid storage.
    pub async fn pending_submissions(
        &self,
        after: Option<u64>,
        limit: usize,
    ) -> SessionDbResult<Vec<bcode_session_models::SubmissionRecord>> {
        self.validate_write_readiness().await?;
        let mut query = self
            .db
            .select("submissions")
            .columns(&["record"])
            .where_eq("pending", 1_i64)
            .sort("accepted_seq", SortDirection::Asc)
            .limit(limit.min(256));
        if let Some(after) = after {
            query = query.where_gt("accepted_seq", seq_to_value(after));
        }
        let records = query
            .execute(&**self.db)
            .await?
            .iter()
            .map(|row| Ok(serde_json::from_str(&required_string(row, "record")?)?))
            .collect::<SessionDbResult<Vec<bcode_session_models::SubmissionRecord>>>()?;
        let work = crate::db_work_submissions::pending(&**self.db, None, after, limit).await?;
        Ok(merge_queued_work(records, work, limit))
    }

    /// Read an indexed pending page of at most 256 records for one exact resolved target.
    /// # Errors
    /// Returns stale projection or storage errors without replay or repair.
    pub async fn pending_submissions_for_turn(
        &self,
        turn_id: &bcode_session_models::TurnId,
        after: Option<u64>,
        limit: usize,
    ) -> SessionDbResult<Vec<bcode_session_models::SubmissionRecord>> {
        self.validate_write_readiness().await?;
        let mut query = self
            .db
            .select("submissions")
            .columns(&["record"])
            .where_eq("target_turn_id", turn_id.0.clone())
            .where_eq("pending", 1_i64)
            .sort("accepted_seq", SortDirection::Asc)
            .limit(limit.min(256));
        if let Some(after) = after {
            query = query.where_gt("accepted_seq", seq_to_value(after));
        }
        let records = query
            .execute(&**self.db)
            .await?
            .iter()
            .map(|row| Ok(serde_json::from_str(&required_string(row, "record")?)?))
            .collect::<SessionDbResult<Vec<bcode_session_models::SubmissionRecord>>>()?;
        let work =
            crate::db_work_submissions::pending(&**self.db, Some(turn_id), after, limit).await?;
        Ok(merge_queued_work(records, work, limit))
    }

    /// Read the current activated conversation; pending submissions are excluded.
    /// # Errors
    /// Returns projection or storage errors without repairing history.
    pub async fn activated_conversation_snapshot(
        &self,
    ) -> SessionDbResult<bcode_session_models::ActivatedConversationSnapshot> {
        let through_sequence = self.last_event_sequence().await?.unwrap_or_default();
        let events = self.model_context_events().await?;
        if self.last_event_sequence().await?.unwrap_or_default() != through_sequence {
            return Err(SessionDbError::InvalidData(
                "conversation changed during snapshot; retry".into(),
            ));
        }
        Ok(bcode_session_models::ActivatedConversationSnapshot {
            through_sequence,
            events,
        })
    }

    /// Read current activated conversation without repairing stale projections.
    /// # Errors
    /// Returns storage or projection errors.
    pub async fn model_context_events(&self) -> SessionDbResult<Vec<SessionEvent>> {
        if let Some(events) = self.projected_model_context_events().await? {
            return Ok(events);
        }
        Err(SessionDbError::ProjectionStale {
            projection: "model_context",
            checkpoint: None,
            expected: self.last_event_sequence().await?.unwrap_or_default(),
        })
    }

    /// Inspect model-context projection freshness without rebuilding or mutating it.
    ///
    /// # Errors
    ///
    /// Returns an error if projection state or canonical sequence queries fail.
    pub async fn model_context_projection_status(
        &self,
    ) -> SessionDbResult<ModelContextProjectionStatus> {
        let Some(state) = self
            .db
            .select("model_context_projection_state")
            .columns(&["schema_version", "last_event_seq"])
            .where_eq("projection_id", MODEL_CONTEXT_PROJECTION_ID)
            .execute_first(&**self.db)
            .await?
        else {
            return Ok(ModelContextProjectionStatus::Missing);
        };
        let schema_version = required_i64(&state, "schema_version").map(i64_to_u64)?;
        if schema_version != u64::from(MODEL_CONTEXT_PROJECTION_SCHEMA_VERSION) {
            return Ok(ModelContextProjectionStatus::Incompatible {
                actual: schema_version,
                expected: u64::from(MODEL_CONTEXT_PROJECTION_SCHEMA_VERSION),
            });
        }
        let checkpoint = required_i64(&state, "last_event_seq").map(i64_to_u64)?;
        let expected = self.last_event_sequence().await?.unwrap_or_default();
        if checkpoint == expected {
            Ok(ModelContextProjectionStatus::Fresh { checkpoint })
        } else {
            Ok(ModelContextProjectionStatus::Stale {
                checkpoint,
                expected,
            })
        }
    }

    /// Explicitly rebuild model-context, transcript, submission, queued work and harness model
    /// projections from strict canonical history.
    ///
    /// This maintenance operation is never called by normal read or append paths.
    ///
    /// # Errors
    ///
    /// Returns an error if canonical history is invalid or projection replacement fails.
    pub async fn reindex_session_projections(
        &self,
        _maintenance: &crate::lease::SessionMaintenanceGuard,
        _write: &crate::lease::SessionWriteGuard,
    ) -> SessionDbResult<usize> {
        let tx = self.db.begin_transaction().await?;
        configure_turso_connection(&*tx).await?;
        let events = strict_events(&*tx).await?;
        validate_contiguous_canonical_events(&events)?;
        rebuild_model_context_projection_from_events(&*tx, &events).await?;
        rebuild_transcript_projection_from_events(&*tx, &events).await?;
        harness_operation::reindex_models(&*tx, &events).await?;
        tx.delete("submissions").execute(&*tx).await?;
        tx.delete("submission_recovery_operations")
            .execute(&*tx)
            .await?;
        for event in &events {
            crate::submission::project(&*tx, event).await?;
        }
        if let Some(tail) = events.last() {
            update_projection_checkpoint(&*tx, MaterializedProjection::Submissions, tail).await?;
        }
        crate::storage_upgrade::rebuild_extension_projection_within(
            &*tx,
            &crate::db_work_submissions::SCHEMA_STEPS,
            &crate::db_work_submissions::WorkSubmissions,
            &events,
        )
        .await?;
        tx.commit().await?;
        Ok(events.len())
    }

    /// Explicitly rebuild the model-context projection from strict canonical history.
    ///
    /// This maintenance operation is never called by normal read or append paths.
    ///
    /// # Errors
    ///
    /// Returns an error if canonical history is invalid or projection replacement fails.
    pub async fn reindex_model_context(
        &self,
        _maintenance: &crate::lease::SessionMaintenanceGuard,
        _write: &crate::lease::SessionWriteGuard,
    ) -> SessionDbResult<usize> {
        let tx = self.db.begin_transaction().await?;
        configure_turso_connection(&*tx).await?;
        let event_count = rebuild_model_context_projection(&*tx).await?;
        tx.commit().await?;
        Ok(event_count)
    }

    async fn projected_model_context_events(&self) -> SessionDbResult<Option<Vec<SessionEvent>>> {
        let Some(state) = self
            .db
            .select("model_context_projection_state")
            .columns(&["schema_version", "last_event_seq"])
            .where_eq("projection_id", MODEL_CONTEXT_PROJECTION_ID)
            .execute_first(&**self.db)
            .await?
        else {
            return Ok(None);
        };
        let schema_version = required_i64(&state, "schema_version").map(i64_to_u64)?;
        if schema_version != u64::from(MODEL_CONTEXT_PROJECTION_SCHEMA_VERSION) {
            return Err(SessionDbError::ModelContextProjectionVersion {
                actual: schema_version,
                expected: u64::from(MODEL_CONTEXT_PROJECTION_SCHEMA_VERSION),
            });
        }
        let checkpoint = required_i64(&state, "last_event_seq").map(i64_to_u64)?;
        let expected = self.last_event_sequence().await?.unwrap_or_default();
        if checkpoint != expected {
            return Err(SessionDbError::ModelContextProjectionStale {
                checkpoint,
                expected,
            });
        }
        let rows = self
            .db
            .select("model_context_entries")
            .columns(&["event_seq", "event_type", "payload"])
            .sort("event_seq", SortDirection::Asc)
            .execute(&**self.db)
            .await?;
        let mut events = Vec::with_capacity(rows.len());
        for row in rows {
            let event_seq = required_i64(&row, "event_seq").map(i64_to_u64)?;
            let event_type = required_string(&row, "event_type")?;
            let payload = required_string(&row, "payload")?;
            let event = decode_session_event(&payload)?;
            if event.sequence != event_seq
                || model_context_event_kind_name(&event.kind) != event_type
                || !is_model_context_event_type(&event_type)
            {
                return Err(SessionDbError::InvalidRow {
                    column: "model_context_entries".to_string(),
                });
            }
            events.push(event);
        }
        Ok(Some(canonical_model_context_from_events(events)))
    }

    /// Return the authoritative current context generation.
    ///
    /// # Errors
    ///
    /// Returns an error when the projection row is incompatible or malformed. A missing row is
    /// generation `0`.
    pub async fn current_context_epoch(&self) -> SessionDbResult<u64> {
        let row = self
            .db
            .select("context_occupancy_projection")
            .columns(&["schema_version", "context_epoch"])
            .where_eq("projection_id", CONTEXT_OCCUPANCY_PROJECTION_ID)
            .execute_first(&**self.db)
            .await?;
        let Some(row) = row.as_ref() else {
            return Ok(0);
        };
        let schema_version = required_i64(row, "schema_version").map(i64_to_u64)?;
        if schema_version != u64::from(CONTEXT_OCCUPANCY_PROJECTION_SCHEMA_VERSION) {
            return Err(SessionDbError::ProjectionIncompatible {
                projection: MaterializedProjection::RequestContextOccupancy.as_str(),
                actual: schema_version,
                expected: u64::from(CONTEXT_OCCUPANCY_PROJECTION_SCHEMA_VERSION),
            });
        }
        required_i64(row, "context_epoch").map(i64_to_u64)
    }

    /// Return the authoritative current context occupancy.
    ///
    /// # Errors
    ///
    /// Returns an error when the projection is stale, incompatible, or malformed.
    pub async fn current_context_occupancy(
        &self,
    ) -> SessionDbResult<Option<bcode_session_models::RequestContextOccupancy>> {
        let expected = self.last_event_sequence().await?.unwrap_or_default();
        let checkpoint = self
            .materialized_projection_checkpoint(MaterializedProjection::RequestContextOccupancy)
            .await?;
        if checkpoint != Some(expected) {
            return Err(SessionDbError::ProjectionStale {
                projection: MaterializedProjection::RequestContextOccupancy.as_str(),
                checkpoint,
                expected,
            });
        }
        let row = self
            .db
            .select("context_occupancy_projection")
            .columns(&["schema_version", "occupancy_json"])
            .where_eq("projection_id", CONTEXT_OCCUPANCY_PROJECTION_ID)
            .execute_first(&**self.db)
            .await?;
        let Some(row) = row.as_ref() else {
            return Ok(None);
        };
        let schema_version = required_i64(row, "schema_version").map(i64_to_u64)?;
        if schema_version != u64::from(CONTEXT_OCCUPANCY_PROJECTION_SCHEMA_VERSION) {
            return Err(SessionDbError::ProjectionIncompatible {
                projection: MaterializedProjection::RequestContextOccupancy.as_str(),
                actual: schema_version,
                expected: u64::from(CONTEXT_OCCUPANCY_PROJECTION_SCHEMA_VERSION),
            });
        }
        optional_string(row, "occupancy_json")
            .map(|json| serde_json::from_str(&json).map_err(SessionDbError::from))
            .transpose()
    }

    async fn latest_context_compaction_event(&self) -> SessionDbResult<Option<SessionEvent>> {
        let mut latest = None;
        for event_type in ["context_compacted", "provider_context_compacted"] {
            let row = self.latest_summary_event_row(event_type).await?;
            let Some(row) = row.as_ref() else {
                continue;
            };
            let payload = required_string(row, "payload")?;
            let event = decode_session_event(&payload)?;
            let boundary = match (&event.kind, event_type) {
                (
                    SessionEventKind::ContextCompacted {
                        compacted_through_sequence,
                        ..
                    },
                    "context_compacted",
                )
                | (
                    SessionEventKind::ProviderContextCompacted {
                        compacted_through_sequence,
                        ..
                    },
                    "provider_context_compacted",
                ) => *compacted_through_sequence,
                _ => {
                    return Err(SessionDbError::InvalidCompactionMarker {
                        sequence: event.sequence,
                        message: format!(
                            "event_type {event_type:?} does not match the persisted event kind"
                        ),
                    });
                }
            };
            if boundary > event.sequence {
                return Err(SessionDbError::InvalidCompactionMarker {
                    sequence: event.sequence,
                    message: format!("compacted boundary #{boundary} is later than its marker"),
                });
            }
            if latest
                .as_ref()
                .is_none_or(|current: &SessionEvent| event.sequence > current.sequence)
            {
                latest = Some(event);
            }
        }
        Ok(latest)
    }

    /// Return events from the canonical event table for the inclusive sequence range, at most
    /// `max_events` of them from the start of the range.
    ///
    /// # Errors
    ///
    /// Returns an error if the query or event deserialization fails.
    pub async fn events_range(
        &self,
        start_sequence: u64,
        end_sequence: u64,
        max_events: usize,
    ) -> SessionDbResult<Vec<SessionEvent>> {
        let rows = self
            .db
            .select("events")
            .columns(&["event_seq", "payload"])
            .where_gte("event_seq", seq_to_value(start_sequence))
            .where_lte("event_seq", seq_to_value(end_sequence))
            .sort("event_seq", SortDirection::Asc)
            .limit(max_events)
            .execute(&**self.db)
            .await?;

        rows.iter()
            .map(|row| strict_event_from_row(row, self.session_id))
            .collect()
    }

    /// Return latest transcript projection items in chronological order.
    ///
    /// # Errors
    ///
    /// Returns an error if the projection query fails or a row is malformed.
    pub async fn latest_transcript_items(
        &self,
        limit: usize,
    ) -> SessionDbResult<Vec<TranscriptItem>> {
        self.transcript_items_for_latest_window(limit, limit, usize::MAX)
            .await
    }

    /// Return enough latest transcript projection items to satisfy bounded window targets.
    ///
    /// # Errors
    ///
    /// Returns an error if the projection query fails or a row is malformed.
    pub async fn transcript_items_for_latest_window(
        &self,
        min_items: usize,
        max_items: usize,
        max_bytes: usize,
    ) -> SessionDbResult<Vec<TranscriptItem>> {
        let fetch_limit = max_items.max(min_items).max(1);
        let rows = self
            .latest_transcript_rows(fetch_limit)
            .await?
            .into_iter()
            .map(|row| transcript_item_from_row(&row))
            .collect::<SessionDbResult<Vec<_>>>()?;
        let mut items = Vec::new();
        let mut bytes = 0usize;
        for item in rows {
            let item_bytes = item.content.as_ref().map_or(0, String::len);
            if items.len() >= min_items
                && (items.len() >= max_items || bytes.saturating_add(item_bytes) > max_bytes)
            {
                break;
            }
            bytes = bytes.saturating_add(item_bytes);
            items.push(item);
            if items.len() >= max_items {
                break;
            }
        }
        items.sort_by_key(|item| item.transcript_seq);
        Ok(items)
    }

    /// Return the origin and import provenance recorded in the session's creation prefix.
    ///
    /// Creation records are written before any other event, so this reads at most the first
    /// three canonical events. It never replays history, and rows that are missing or cannot be
    /// decoded yield `None` rather than an error.
    pub async fn creation_prefix_metadata(
        &self,
    ) -> (
        Option<bcode_session_models::SessionOrigin>,
        Option<bcode_session_models::SessionImportSummary>,
    ) {
        let Ok(rows) = self
            .db
            .select("events")
            .columns(&["event_seq", "payload"])
            .sort("event_seq", SortDirection::Asc)
            .limit(3)
            .execute(&**self.db)
            .await
        else {
            return (None, None);
        };
        let mut origin = None;
        let mut import = None;
        for event in rows
            .iter()
            .filter_map(|row| strict_event_from_row(row, self.session_id).ok())
        {
            match event.kind {
                SessionEventKind::SessionCreated {
                    origin: Some(recorded),
                    ..
                } => origin = Some(*recorded),
                SessionEventKind::SessionImported {
                    source_id,
                    source_display_name,
                    external_session_id,
                    imported_at_ms,
                    content_digest,
                } => {
                    import = Some(bcode_session_models::SessionImportSummary {
                        source_id,
                        source_display_name,
                        external_session_id,
                        imported_at_ms,
                        content_digest,
                    });
                }
                _ => {}
            }
        }
        (origin, import)
    }

    /// Return the first canonical event sequence, if any.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails or the row is malformed.
    pub async fn first_event_sequence(&self) -> SessionDbResult<Option<u64>> {
        let row = self
            .db
            .select("events")
            .columns(&["event_seq"])
            .sort("event_seq", SortDirection::Asc)
            .limit(1)
            .execute_first(&**self.db)
            .await?;
        row.as_ref()
            .map(|row| required_i64(row, "event_seq").map(i64_to_u64))
            .transpose()
    }

    /// Return the last canonical event sequence, if any.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails or the row is malformed.
    pub async fn last_event_sequence(&self) -> SessionDbResult<Option<u64>> {
        let row = self
            .db
            .select("events")
            .columns(&["event_seq"])
            .sort("event_seq", SortDirection::Desc)
            .limit(1)
            .execute_first(&**self.db)
            .await?;
        row.as_ref()
            .and_then(|row| optional_i64(row, "event_seq"))
            .map(i64_to_u64)
            .map_or(Ok(None), |value| Ok(Some(value)))
    }

    /// Discover at most sixteen finalized reference identities after an exclusive key cursor.
    ///
    /// # Errors
    /// Rejects unsupported storage, stale projections, malformed rows or query failures.
    pub async fn artifact_maintenance_page(
        &self,
        after: Option<(&str, &str)>,
    ) -> SessionDbResult<Vec<(String, String)>> {
        self.artifact_maintenance_page_through(after, i64::MAX as u64)
            .await
    }

    /// Read candidates finalized no later than a captured sweep tail.
    ///
    /// # Errors
    /// Returns compatibility, projection, query or row-validation failures.
    pub async fn artifact_maintenance_page_through(
        &self,
        after: Option<(&str, &str)>,
        through_sequence: u64,
    ) -> SessionDbResult<Vec<(String, String)>> {
        validate_storage_writer_contract(&**self.db).await?;
        let expected = self.last_event_sequence().await?.unwrap_or_default();
        if self
            .materialized_projection_checkpoint(MaterializedProjection::ArtifactReferences)
            .await?
            != Some(expected)
        {
            return Err(SessionDbError::ProjectionStale {
                projection: "artifact_references",
                checkpoint: None,
                expected,
            });
        }
        let mut result = Vec::new();
        if let Some((artifact, reference)) = after {
            let rows = self
                .db
                .select("artifact_references")
                .columns(&["artifact_id", "reference_key"])
                .where_eq("artifact_id", artifact)
                .where_gt("reference_key", reference)
                .where_lte("finalized_event_seq", seq_to_value(through_sequence))
                .where_eq("complete", true)
                .where_eq("availability", "complete")
                .sort("reference_key", SortDirection::Asc)
                .limit(16)
                .execute(&**self.db)
                .await?;
            for row in rows {
                result.push((
                    required_string(&row, "artifact_id")?,
                    required_string(&row, "reference_key")?,
                ));
            }
        }
        if result.len() < 16 {
            let mut query = self
                .db
                .select("artifact_references")
                .columns(&["artifact_id", "reference_key"])
                .where_lte("finalized_event_seq", seq_to_value(through_sequence))
                .where_eq("complete", true)
                .where_eq("availability", "complete")
                .sort("artifact_id", SortDirection::Asc)
                .sort("reference_key", SortDirection::Asc)
                .limit(16 - result.len());
            if let Some((artifact, _)) = after {
                query = query.where_gt("artifact_id", artifact);
            }
            for row in query.execute(&**self.db).await? {
                result.push((
                    required_string(&row, "artifact_id")?,
                    required_string(&row, "reference_key")?,
                ));
            }
        }
        Ok(result)
    }

    /// Return a bounded finalization timestamp from canonical event metadata.
    ///
    /// # Errors
    /// Rejects missing or malformed canonical timestamp evidence and database failures.
    pub async fn artifact_finalized_at_ms(&self, sequence: u64) -> SessionDbResult<u64> {
        let row = self
            .db
            .select("events")
            .columns(&["created_at_ms"])
            .where_eq("event_seq", seq_to_value(sequence))
            .execute_first(&**self.db)
            .await?
            .ok_or_else(|| SessionDbError::InvalidRow {
                column: "artifact.finalized_event_seq".to_owned(),
            })?;
        required_non_negative_u64(&row, "created_at_ms")
    }

    /// Resolve one finalized artifact reference from the bounded materialized projection.
    ///
    /// # Errors
    ///
    /// Returns an error if the storage contract is missing or unsupported, the projection query
    /// fails, projection rows are malformed, or the artifact projection does not match the tail.
    pub async fn finalized_artifact_reference(
        &self,
        artifact_id: &str,
        reference_key: &str,
    ) -> SessionDbResult<Option<FinalizedArtifactReference>> {
        validate_storage_writer_contract(&**self.db).await?;
        let expected = self.last_event_sequence().await?.unwrap_or_default();
        let checkpoint = self
            .materialized_projection_checkpoint(MaterializedProjection::ArtifactReferences)
            .await?;
        if checkpoint != Some(expected) {
            return Err(SessionDbError::ProjectionStale {
                projection: MaterializedProjection::ArtifactReferences.as_str(),
                checkpoint,
                expected,
            });
        }
        let row = self
            .db
            .select("artifact_references")
            .columns(&[
                "artifact_id",
                "reference_key",
                "producer_plugin_id",
                "schema",
                "schema_version",
                "storage_uri",
                "content_type",
                "byte_len",
                "availability",
                "complete",
                "checksum_sha256",
                "finalized_event_seq",
            ])
            .where_eq("artifact_id", artifact_id)
            .where_eq("reference_key", reference_key)
            .execute_first(&**self.db)
            .await?;
        let mut reference = row
            .as_ref()
            .map(finalized_artifact_reference_from_row)
            .transpose()?;
        if let Some(reference) = &mut reference {
            // Old projections stored plugin-defined checksums without scope. Resolve the explicit
            // whole-content contract from exactly one canonical event, without repairing indexes.
            let events = self
                .events_range(
                    reference.finalized_event_seq,
                    reference.finalized_event_seq,
                    1,
                )
                .await?;
            reference.checksum_sha256 = crate::db_artifact::whole_content_checksum(
                events.first(),
                artifact_id,
                reference_key,
            )?;
        }
        Ok(reference)
    }

    /// Return the latest transcript projection rows, newest first, as generic database rows for
    /// callers that need a lightweight window before typed projection models are finalized.
    ///
    /// # Errors
    ///
    /// Returns an error if the projection query fails.
    pub async fn latest_transcript_rows(
        &self,
        limit: usize,
    ) -> Result<Vec<switchy::database::Row>, DatabaseError> {
        self.db
            .select("transcript_items")
            .columns(&[
                "transcript_seq",
                "event_seq_start",
                "event_seq_end",
                "role",
                "kind",
                "status",
                "content",
            ])
            .sort("transcript_seq", SortDirection::Desc)
            .limit(limit)
            .execute(&**self.db)
            .await
    }
}

async fn storage_writer_epoch_for(db: &dyn Database) -> SessionDbResult<u64> {
    if !db.table_exists("session_storage_contract").await? {
        return Ok(u64::from(LEGACY_SESSION_STORAGE_WRITER_EPOCH));
    }
    let row = db
        .select("session_storage_contract")
        .columns(&["writer_epoch"])
        .where_eq("contract_id", SESSION_STORAGE_CONTRACT_ID)
        .execute_first(db)
        .await?;
    row.as_ref().map_or_else(
        || Ok(u64::from(LEGACY_SESSION_STORAGE_WRITER_EPOCH)),
        |row| required_non_negative_u64(row, "writer_epoch"),
    )
}

/// Run the pending migrations of the catalog in one transaction, so that an interruption leaves it
/// as it was. A catalog without any is not written.
async fn run_global_migrations(db: &dyn Database) -> Result<(), MigrationError> {
    let runner = global_migration_runner();
    if runner.plan(db).await?.is_empty() {
        return Ok(());
    }
    let tx = db.begin_transaction().await?;
    if let Err(error) = runner.run(&*tx).await {
        let _ = tx.rollback().await;
        return Err(error);
    }
    Ok(tx.commit().await?)
}

fn global_migration_runner() -> MigrationRunner<'static> {
    MigrationRunner::new(Box::new(global_migrations()))
        .with_table_name(GLOBAL_MIGRATIONS_TABLE.to_string())
}

/// Run the pending migrations of a session in `db`, which has to be a transaction: the runner makes
/// every change in it and leaves the commit to the caller.
async fn run_session_migrations(db: &dyn Database) -> Result<(), MigrationError> {
    let runner = MigrationRunner::new(Box::new(session_migrations()))
        .with_table_name(SESSION_MIGRATIONS_TABLE.to_string());
    runner.run(db).await
}

const CANONICAL_PAGE_DECODED_BYTES: usize = 32 * 1024 * 1024;

async fn canonical_payload_fetch_limit(
    db: &dyn Database,
    start: u64,
    limit: usize,
) -> SessionDbResult<usize> {
    // A bounded metadata query avoids materializing every selected payload just to discover
    // that its aggregate physical size exceeds the page allowance.
    let rows = db
        .select("events")
        .project_as(
            switchy::database::query::byte_length(switchy::database::query::identifier("payload")),
            "payload_bytes",
        )
        .where_gte("event_seq", seq_to_value(start))
        .sort("event_seq", SortDirection::Asc)
        .limit(limit.min(MIGRATION_EVENT_PAGE_SIZE))
        .execute(db)
        .await?;
    let mut remaining = CANONICAL_PAGE_DECODED_BYTES as u64;
    let mut count = 0;
    for row in rows {
        let bytes = required_non_negative_u64(&row, "payload_bytes")?;
        if bytes > remaining {
            if count == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::OutOfMemory,
                    "canonical row exceeds physical page budget",
                )
                .into());
            }
            break;
        }
        remaining -= bytes;
        count += 1;
    }
    Ok(count)
}

pub(super) async fn read_canonical_payload_page(
    db: &dyn Database,
    start_sequence: u64,
    limit: usize,
) -> SessionDbResult<Vec<bcode_session_migration_target::CanonicalRow>> {
    if limit == 0 || start_sequence > i64::MAX as u64 {
        return Ok(Vec::new());
    }
    let mut remaining = CANONICAL_PAGE_DECODED_BYTES;
    let mut result = Vec::new();
    let fetch_limit = canonical_payload_fetch_limit(db, start_sequence, limit).await?;
    if fetch_limit == 0 {
        return Ok(Vec::new());
    }
    let rows = db
        .select("events")
        .columns(&["event_seq", "event_type", "schema_version", "payload"])
        .where_gte("event_seq", seq_to_value(start_sequence))
        .sort("event_seq", SortDirection::Asc)
        .limit(fetch_limit)
        .execute(db)
        .await?;
    for row in rows {
        let stored = required_string(&row, "payload")?;
        let payload =
            match crate::event_compression::decode_event_payload_with_limit(&stored, remaining) {
                Ok(payload) => payload.into_owned(),
                Err(error)
                    if error.kind() == std::io::ErrorKind::OutOfMemory && !result.is_empty() =>
                {
                    break;
                }
                Err(error) => return Err(error.into()),
            };
        remaining -= payload.len();
        result.push(bcode_session_migration_target::CanonicalRow {
            sequence: required_non_negative_u64(&row, "event_seq")?,
            event_kind: required_string(&row, "event_type")?,
            schema_version: u16::try_from(required_non_negative_u64(&row, "schema_version")?)
                .map_err(|_| SessionDbError::InvalidRow {
                    column: "events.schema_version".to_owned(),
                })?,
            payload,
        });
    }
    Ok(result)
}

async fn build_target_migration_receipt(
    db: &dyn Database,
    session_id: SessionId,
    source_writer_epoch: u64,
    operation_id: Option<bcode_session_models::SessionOpenOperationId>,
    migration_outcome: &MigrationReplayOutcome,
    builder: &bcode_session_migration_target::MigrationReceiptBuilder,
) -> SessionDbResult<bcode_session_migration_target::MigrationReceipt> {
    let (event_count, event_tail, target_payload_digest_sha256) =
        migration_payload_digest(db).await?;
    builder(bcode_session_migration_target::MigrationReceiptFacts {
        operation_id: operation_id.map(|id| id.to_string()),
        session_id,
        source_writer_epoch,
        event_count,
        event_tail,
        target_payload_digest_sha256,
        replay: migration_outcome.evidence.clone(),
        completed_at_ms: bcode_session_models::current_unix_timestamp_ms(),
    })
    .map_err(|reason| SessionDbError::MigrationHistoryIncompatible { reason })
}

// Receipt identity covers logical JSON, not its physical compression envelope. Page the explicit
// maintenance traversal so receipt construction does not materialize the full canonical history.
async fn migration_payload_digest(
    db: &dyn Database,
) -> SessionDbResult<(u64, Option<u64>, String)> {
    let mut event_count = 0_u64;
    let mut event_tail = None;
    let mut digest = Sha256::new();
    loop {
        let mut query = db
            .select("events")
            .columns(&["event_seq", "payload"])
            .sort("event_seq", SortDirection::Asc)
            .limit(MIGRATION_EVENT_PAGE_SIZE);
        if let Some(tail) = event_tail {
            query = query.where_gt("event_seq", seq_to_value(tail));
        }
        let rows = query.execute(db).await?;
        if rows.is_empty() {
            break;
        }
        for row in rows {
            let sequence = required_non_negative_u64(&row, "event_seq")?;
            if sequence != event_count {
                return Err(SessionDbError::InvalidCanonicalSequence {
                    expected: event_count,
                    actual: sequence,
                });
            }
            let stored = required_string(&row, "payload")?;
            let payload = crate::event_compression::decode_event_payload(&stored)?;
            digest.update(
                u64::try_from(payload.len())
                    .unwrap_or(u64::MAX)
                    .to_le_bytes(),
            );
            digest.update(payload.as_bytes());
            event_count += 1;
            event_tail = Some(sequence);
        }
    }
    Ok((event_count, event_tail, hex::encode(digest.finalize())))
}

async fn set_storage_writer_contract(db: &dyn Database, writer_epoch: u32) -> SessionDbResult<()> {
    db.upsert("session_storage_contract")
        .value("contract_id", SESSION_STORAGE_CONTRACT_ID)
        .value(
            "schema_version",
            DatabaseValue::Int64(i64::from(SESSION_STORAGE_CONTRACT_SCHEMA_VERSION)),
        )
        .value(
            "writer_epoch",
            DatabaseValue::Int64(i64::from(writer_epoch)),
        )
        .value(
            "updated_by_build",
            option_env!("BCODE_BUILD_FINGERPRINT").map(str::to_owned),
        )
        .execute(db)
        .await?;
    Ok(())
}

async fn initialize_current_storage_contract(db: &dyn Database) -> SessionDbResult<()> {
    let tx = db.begin_transaction().await?;
    set_storage_writer_contract(&*tx, CURRENT_SESSION_STORAGE_WRITER_EPOCH).await?;
    tx.commit().await?;
    Ok(())
}

async fn validate_all_projection_checkpoints_at_tail(
    db: &dyn Database,
    expected: Option<u64>,
) -> SessionDbResult<()> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let snapshot = projection_checkpoint_snapshot(db).await?;
    validate_projection_checkpoint_snapshot(&snapshot, expected)
}

async fn migrate_session_storage(
    target: &mut SessionMigrationTarget<'_>,
    session_id: SessionId,
    metrics: &MetricsRegistry,
    progress: Option<&SessionMigrationProgressCallback>,
    normalizer: &bcode_session_migration_target::CanonicalNormalizer,
    fault: MigrationFaultPhase,
) -> SessionDbResult<MigrationReplayOutcome> {
    let event_total = last_sequence(target.db)
        .await?
        .map_or(0, |tail| tail.saturating_add(1));
    report_migration_progress(
        progress,
        bcode_session_models::SessionMigrationStage::ReadingCanonicalHistory,
        0,
        event_total,
        "Reading canonical session history",
    );
    metrics.add_counter("session.migration.canonical_events_total", event_total);
    let replay = rebuild_migration_projections(
        target,
        event_total,
        session_id,
        metrics,
        progress,
        normalizer,
        fault,
    )
    .await?;
    inject_migration_fault(fault, MigrationFaultPhase::FinalValidation)?;
    #[cfg(test)]
    abort_at_migration_crash_boundary("final_validation");
    validate_migrated_storage(target, replay.tail.as_ref(), metrics, progress).await?;
    Ok(replay)
}

struct MigrationReplayOutcome {
    tail: Option<SessionEvent>,
    evidence: bcode_session_migration_target::ReplayEvidence,
}

#[allow(clippy::too_many_lines)]
async fn rebuild_migration_projections(
    target: &mut SessionMigrationTarget<'_>,
    event_total: u64,
    session_id: SessionId,
    metrics: &MetricsRegistry,
    progress: Option<&SessionMigrationProgressCallback>,
    normalizer: &bcode_session_migration_target::CanonicalNormalizer,
    fault: MigrationFaultPhase,
) -> SessionDbResult<MigrationReplayOutcome> {
    let replay_timer = metrics.timer();
    let mut state = MigrationProjectionState::new();
    let mut source_digest = Sha256::new();
    let mut converted_events = BTreeMap::new();
    let mut retired_known_events = BTreeMap::new();
    let mut tail = None;
    let mut completed = 0_u64;
    while completed < event_total {
        let page = target
            .canonical_page(completed, MIGRATION_EVENT_PAGE_SIZE)
            .await?;
        if page.is_empty() {
            return Err(SessionDbError::InvalidCanonicalSequence {
                expected: completed,
                actual: event_total,
            });
        }
        for row in page {
            let event_seq = row.sequence;
            if event_seq != completed {
                return Err(SessionDbError::InvalidCanonicalSequence {
                    expected: completed,
                    actual: event_seq,
                });
            }
            let payload = row.payload;
            let payload_length = u64::try_from(payload.len()).unwrap_or(u64::MAX);
            source_digest.update(payload_length.to_le_bytes());
            source_digest.update(payload.as_bytes());
            let decode_timer = metrics.timer();
            inject_migration_fault(fault, MigrationFaultPhase::CanonicalDecode)?;
            #[cfg(test)]
            abort_at_migration_crash_boundary("normalization");
            let current_row = normalizer(&bcode_session_migration_target::CanonicalRow {
                sequence: event_seq,
                event_kind: row.event_kind,
                schema_version: row.schema_version,
                payload: payload.clone(),
            })
            .map_err(|reason| SessionDbError::MigrationHistoryIncompatible { reason })?;
            metrics.record_histogram(
                "session.migration.canonical_decode_duration_ms",
                decode_timer.elapsed_ms(),
            );
            if let Some(source) = current_row.historical_source.as_ref() {
                let counts = if current_row.retired_known {
                    &mut retired_known_events
                } else {
                    &mut converted_events
                };
                *counts.entry(source.clone()).or_insert(0_u64) += 1;
            }
            if let Some(counter) = current_row.metric_counter.as_deref() {
                metrics.increment_counter(counter);
            }
            validate_canonical_event_identity(&current_row.event, event_seq, session_id)?;
            let mut event = current_row.event;
            // Preparation is current-format target behavior over the already-ingested prefix.
            // Persist the prepared event, not the stateless normalization intermediate.
            target.prepare_current_event(&mut event).await?;
            let original = crate::persisted::original_usage(&payload)
                .map_err(|column| SessionDbError::InvalidRow { column })?;
            let current_payload =
                crate::persisted::encode_session_event_with_original(&event, original.as_ref())
                    .map_err(|column| SessionDbError::InvalidRow { column })?;
            target
                .replace_canonical_row(bcode_session_migration_target::CanonicalRow {
                    sequence: event_seq,
                    event_kind: event_kind_name(&event.kind).to_owned(),
                    schema_version: event.schema_version,
                    payload: current_payload,
                })
                .await?;
            inject_migration_fault(fault, MigrationFaultPhase::Projection)?;
            #[cfg(test)]
            abort_at_migration_crash_boundary("projection_rebuild");
            target.ingest_projectors(&event).await?;
            state.authoritative.ingest(&event);
            completed = completed.saturating_add(1);
            if completed == event_total || completed.is_multiple_of(100) {
                report_migration_progress(
                    progress,
                    bcode_session_models::SessionMigrationStage::ReadingCanonicalHistory,
                    completed,
                    event_total,
                    "Reading canonical history and rebuilding session indexes",
                );
            }
            tail = Some(event);
        }
    }
    target
        .write_authoritative_state(
            state.authoritative.context_epoch,
            state
                .authoritative
                .context_occupancy
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?,
        )
        .await?;
    report_migration_progress(
        progress,
        bcode_session_models::SessionMigrationStage::RebuildingProjections,
        event_total,
        event_total,
        "Rebuilt session indexes",
    );
    metrics.record_histogram(
        "session.migration.projection_rebuild_duration_ms",
        replay_timer.elapsed_ms(),
    );
    metrics.add_counter("session.migration.projected_events_total", event_total);
    Ok(MigrationReplayOutcome {
        tail,
        evidence: bcode_session_migration_target::ReplayEvidence {
            source_payload_digest_sha256: hex::encode(source_digest.finalize()),
            converted_events,
            retired_known_events,
        },
    })
}

async fn migration_target_validation_facts(
    db: &dyn Database,
    canonical_tail: Option<u64>,
) -> SessionDbResult<bcode_session_migration_target::StrictValidation> {
    if canonical_tail.is_none() {
        return Ok(bcode_session_migration_target::StrictValidation {
            canonical_tail,
            projections: Vec::new(),
            model_context_schema_version: None,
            expected_model_context_schema_version: u64::from(
                MODEL_CONTEXT_PROJECTION_SCHEMA_VERSION,
            ),
            model_context_checkpoint: None,
        });
    }

    let snapshot = projection_checkpoint_snapshot(db).await?;
    let projections = MaterializedProjection::all()
        .iter()
        .map(|projection| {
            let state = snapshot.get(projection.as_str());
            bcode_session_migration_target::ProjectionValidation {
                projection: projection.as_str().to_owned(),
                actual_schema_version: state.map(|state| state.version),
                expected_schema_version: u64::from(projection.schema_version()),
                checkpoint: state.map(|state| state.checkpoint),
            }
        })
        .collect();
    let model_state = db
        .select("model_context_projection_state")
        .columns(&["schema_version", "last_event_seq"])
        .where_eq("projection_id", MODEL_CONTEXT_PROJECTION_ID)
        .execute_first(db)
        .await?;
    let model_context_schema_version = model_state
        .as_ref()
        .map(|row| required_non_negative_u64(row, "schema_version"))
        .transpose()?;
    let model_context_checkpoint = model_state
        .as_ref()
        .map(|row| required_non_negative_u64(row, "last_event_seq"))
        .transpose()?;
    Ok(bcode_session_migration_target::StrictValidation {
        canonical_tail,
        projections,
        model_context_schema_version,
        expected_model_context_schema_version: u64::from(MODEL_CONTEXT_PROJECTION_SCHEMA_VERSION),
        model_context_checkpoint,
    })
}

fn validate_strict_target_facts(
    facts: &bcode_session_migration_target::StrictValidation,
) -> SessionDbResult<()> {
    if facts.canonical_tail.is_none() {
        return Ok(());
    }
    for projection in &facts.projections {
        if projection.actual_schema_version != Some(projection.expected_schema_version) {
            return Err(SessionDbError::MigrationHistoryIncompatible {
                reason: format!(
                    "projection {} has incompatible schema",
                    projection.projection
                ),
            });
        }
        if projection.checkpoint != facts.canonical_tail {
            return Err(SessionDbError::MigrationHistoryIncompatible {
                reason: format!("projection {} is stale", projection.projection),
            });
        }
    }
    if facts.model_context_schema_version != Some(facts.expected_model_context_schema_version) {
        return Err(SessionDbError::MigrationHistoryIncompatible {
            reason: "model-context projection has incompatible schema".to_owned(),
        });
    }
    if facts.model_context_checkpoint != facts.canonical_tail {
        return Err(SessionDbError::MigrationHistoryIncompatible {
            reason: "model-context projection is stale".to_owned(),
        });
    }
    Ok(())
}

async fn validate_migrated_storage(
    target: &mut SessionMigrationTarget<'_>,
    tail: Option<&SessionEvent>,
    metrics: &MetricsRegistry,
    progress: Option<&SessionMigrationProgressCallback>,
) -> SessionDbResult<()> {
    let validation_timer = metrics.timer();
    report_migration_stage(
        progress,
        bcode_session_models::SessionMigrationStage::ValidatingProjections,
        "Validating rebuilt session indexes",
    );
    let canonical_tail = tail.map(|event| event.sequence);
    target.finalize_projectors(canonical_tail).await?;
    let validation = target.validate_strict_current().await?;
    validate_strict_target_facts(&validation)?;
    metrics.record_histogram(
        "session.migration.validation_duration_ms",
        validation_timer.elapsed_ms(),
    );
    Ok(())
}

struct CurrentAuthoritativeProjectionState {
    context_epoch: u64,
    context_occupancy: Option<bcode_session_models::RequestContextOccupancy>,
}

impl CurrentAuthoritativeProjectionState {
    fn ingest(&mut self, event: &SessionEvent) {
        use bcode_session_models::{RequestContextOccupancy, SessionEventKind};
        match &event.kind {
            SessionEventKind::ModelChanged { .. }
            | SessionEventKind::ContextCompacted { .. }
            | SessionEventKind::ProviderContextCompacted { .. } => {
                self.context_epoch = event.sequence;
                self.context_occupancy = None;
            }
            SessionEventKind::RequestContextObserved { observation } => {
                self.context_occupancy = RequestContextOccupancy::reconcile(
                    self.context_occupancy.as_ref(),
                    self.context_epoch,
                    event.sequence,
                    observation.clone(),
                );
            }
            _ => {}
        }
    }
}

struct MigrationProjectionState {
    model_context_checkpoint: Option<u64>,
    authoritative: CurrentAuthoritativeProjectionState,
}

impl MigrationProjectionState {
    const fn new() -> Self {
        Self {
            model_context_checkpoint: None,
            authoritative: CurrentAuthoritativeProjectionState {
                context_epoch: 0,
                context_occupancy: None,
            },
        }
    }
}

async fn project_migration_event(
    db: &dyn Database,
    event: &SessionEvent,
    metrics: &MetricsRegistry,
    state: &mut MigrationProjectionState,
) -> SessionDbResult<()> {
    let timer = metrics.timer();
    project_materialized_event_without_checkpoints(db, event).await?;
    metrics.record_histogram(
        "session.migration.projector.materialized_duration_ms",
        timer.elapsed_ms(),
    );
    crate::storage_upgrade::project_extension_projections(
        db,
        crate::storage_upgrade::EXTENSION_PROJECTIONS,
        event,
    )
    .await?;
    let timer = metrics.timer();
    project_migration_model_context_event(db, event, state).await?;
    metrics.record_histogram(
        "session.migration.projector.model_context_duration_ms",
        timer.elapsed_ms(),
    );
    let timer = metrics.timer();
    state.authoritative.ingest(event);
    metrics.record_histogram(
        "session.migration.projector.context_occupancy_duration_ms",
        timer.elapsed_ms(),
    );
    let timer = metrics.timer();
    project_turn_receipt(db, event).await?;
    metrics.record_histogram(
        "session.migration.projector.turn_receipt_duration_ms",
        timer.elapsed_ms(),
    );
    Ok(())
}

/// Current session implementation of the policy-free migration-target API.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct SessionMigrationTarget<'a> {
    db: &'a dyn Database,
    metrics: &'a MetricsRegistry,
    projection_state: MigrationProjectionState,
    pending_tail: Option<SessionEvent>,
}

impl<'a> SessionMigrationTarget<'a> {
    /// Prepare one normalized current event against the already-ingested canonical prefix.
    /// Call before inserting this event, then ingest it before preparing the next event.
    /// This computes commitments only; it grants no migration ownership or append authority.
    /// Existing nonempty commitments must match exactly. Projection repeats the comparison.
    pub(crate) async fn prepare_current_event(
        &self,
        event: &mut SessionEvent,
    ) -> SessionDbResult<()> {
        if let SessionEventKind::ExternalHarnessOperation { operation } = &mut event.kind {
            harness_operation::prepare_current_inventory_operation(
                self.db,
                operation,
                event.sequence,
            )
            .await?;
        }
        Ok(())
    }

    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) const fn new(db: &'a dyn Database, metrics: &'a MetricsRegistry) -> Self {
        Self {
            db,
            metrics,
            projection_state: MigrationProjectionState::new(),
            pending_tail: None,
        }
    }
}

#[async_trait]
impl bcode_session_migration_target::MigrationTarget for SessionMigrationTarget<'_> {
    type Error = SessionDbError;

    async fn materialize_current_schema(&mut self) -> Result<(), Self::Error> {
        run_session_migrations(self.db).await?;
        for table in [
            "turn_evidence",
            "turn_receipts",
            "submissions",
            "submission_recovery_operations",
            "session_children",
            "milestone_evaluations",
            "milestone_scheduling",
            "milestone_turns",
            "session_milestones",
            "session_children_checkpoint",
            "model_context_entries",
            "model_context_projection_state",
            "context_occupancy_projection",
            "session_usage_requests",
            "session_usage_projection",
            "projection_checkpoints",
            "artifact_references",
            "runtime_work",
            "managed_tool_claims",
            "tool_runs",
            "transcript_items",
            "input_messages",
            "session_state",
        ] {
            self.db.delete(table).execute(self.db).await?;
        }
        // The replay below projects every event into the extension projections too.
        crate::storage_upgrade::reset_extension_projections_within(
            self.db,
            crate::storage_upgrade::SCHEMA_STEPS,
            crate::storage_upgrade::EXTENSION_PROJECTIONS,
        )
        .await?;
        // Exclusive migration target only. Old materialized roots cannot be used
        // while preparing the new chronological prefix. Canonical commitments
        // are handled by migration-owned normalization, never by current reindex.
        for (start, end) in [
            ("execution_v3:", "execution_v3;"),
            ("harness_inventory_node_v1:", "harness_inventory_node_v1;"),
        ] {
            self.db
                .delete("snapshots")
                .where_gte("snapshot_name", start)
                .where_lt("snapshot_name", end)
                .execute(self.db)
                .await?;
        }
        Ok(())
    }

    async fn canonical_page(
        &mut self,
        start_sequence: u64,
        limit: usize,
    ) -> Result<Vec<bcode_session_migration_target::CanonicalRow>, Self::Error> {
        read_canonical_payload_page(self.db, start_sequence, limit).await
    }

    async fn replace_canonical_row(
        &mut self,
        row: bcode_session_migration_target::CanonicalRow,
    ) -> Result<(), Self::Error> {
        self.db
            .update("events")
            .value("event_type", row.event_kind)
            .value(
                "schema_version",
                DatabaseValue::Int32(i32::from(row.schema_version)),
            )
            .value(
                "managed_tool_key",
                crate::db_managed_tool::canonical_key(&crate::persisted::decode_session_event(
                    &row.payload,
                )?)?,
            )
            .value("payload", row.payload)
            .where_eq("event_seq", seq_to_value(row.sequence))
            .execute(self.db)
            .await?;
        Ok(())
    }

    async fn write_authoritative_state(
        &mut self,
        context_epoch: u64,
        context_occupancy_json: Option<String>,
    ) -> Result<(), Self::Error> {
        self.projection_state.authoritative.context_epoch = context_epoch;
        self.projection_state.authoritative.context_occupancy = context_occupancy_json
            .map(|json| serde_json::from_str(&json))
            .transpose()?;
        Ok(())
    }

    async fn ingest_projectors(&mut self, event: &SessionEvent) -> Result<(), Self::Error> {
        project_migration_event(self.db, event, self.metrics, &mut self.projection_state).await?;
        self.pending_tail = Some(event.clone());
        Ok(())
    }

    async fn finalize_projectors(
        &mut self,
        canonical_tail: Option<u64>,
    ) -> Result<(), Self::Error> {
        match (canonical_tail, self.pending_tail.as_ref()) {
            (None, None) => Ok(()),
            (Some(expected), Some(tail)) if tail.sequence == expected => {
                finalize_migration_session_state(self.db, tail).await?;
                finalize_migration_model_context(self.db, tail).await?;
                finalize_migration_context_occupancy(self.db, tail, &self.projection_state).await?;
                project_migration_materialized_checkpoints_at_tail(self.db, tail).await?;
                Ok(())
            }
            _ => Err(SessionDbError::MigrationHistoryIncompatible {
                reason: "migration target canonical tail does not match projector ingestion"
                    .to_owned(),
            }),
        }
    }

    async fn validate_strict_current(
        &mut self,
    ) -> Result<bcode_session_migration_target::StrictValidation, Self::Error> {
        let canonical_tail = last_sequence(self.db).await?;
        harness_operation::validate_migration_keys(self.db).await?;
        crate::db_managed_tool::validate_migration_keys(self.db).await?;
        let facts = migration_target_validation_facts(self.db, canonical_tail).await?;
        Ok(facts)
    }

    async fn persist_migration_receipt(
        &mut self,
        receipt: &bcode_session_migration_target::MigrationReceipt,
    ) -> Result<(), Self::Error> {
        harness_operation::validate_migration_keys(self.db).await?;
        self.db
            .insert("session_migration_receipts")
            .value("operation_id", receipt.operation_id.clone())
            .value("session_id", receipt.session_id.to_string())
            .value(
                "source_writer_epoch",
                DatabaseValue::Int64(i64::from(receipt.source_writer_epoch)),
            )
            .value(
                "target_writer_epoch",
                DatabaseValue::Int64(i64::from(receipt.target_writer_epoch)),
            )
            .value("receipt", serde_json::to_string(receipt)?)
            .value("completed_at_ms", seq_to_value(receipt.completed_at_ms))
            .execute(self.db)
            .await?;
        Ok(())
    }

    async fn finalize_writer_contract(&mut self) -> Result<(), Self::Error> {
        harness_operation::validate_migration_keys(self.db).await?;
        // Cross-session completeness is not established by a per-session historical replay.
        self.db
            .update("session_children_checkpoint")
            .value("coverage", 0_i64)
            .where_eq("singleton", 1_i64)
            .execute(self.db)
            .await?;
        set_storage_writer_contract(self.db, CURRENT_SESSION_STORAGE_WRITER_EPOCH).await
    }
}

fn report_migration_stage(
    progress: Option<&SessionMigrationProgressCallback>,
    stage: bcode_session_models::SessionMigrationStage,
    message: &str,
) {
    if let Some(progress) = progress {
        progress(bcode_session_models::SessionMigrationProgress {
            stage,
            completed_units: None,
            total_units: None,
            unit: None,
            message: message.to_owned(),
        });
    }
}

fn report_migration_progress(
    progress: Option<&SessionMigrationProgressCallback>,
    stage: bcode_session_models::SessionMigrationStage,
    completed: u64,
    total: u64,
    message: &str,
) {
    if let Some(progress) = progress {
        progress(bcode_session_models::SessionMigrationProgress {
            stage,
            completed_units: Some(completed),
            total_units: Some(total),
            unit: Some(bcode_session_models::SessionMigrationProgressUnit::Events),
            message: message.to_owned(),
        });
    }
}

async fn rebuild_model_context_projection(db: &dyn Database) -> SessionDbResult<usize> {
    let events = strict_events(db).await?;
    validate_contiguous_canonical_events(&events)?;
    rebuild_model_context_projection_from_events(db, &events).await?;
    Ok(events.len())
}

fn validate_contiguous_canonical_events(events: &[SessionEvent]) -> SessionDbResult<()> {
    for (index, event) in events.iter().enumerate() {
        let expected = u64::try_from(index).unwrap_or(u64::MAX);
        if event.sequence != expected {
            return Err(SessionDbError::InvalidCanonicalSequence {
                expected,
                actual: event.sequence,
            });
        }
    }
    Ok(())
}

async fn rebuild_model_context_projection_from_events(
    db: &dyn Database,
    events: &[SessionEvent],
) -> SessionDbResult<()> {
    db.delete("model_context_entries").execute(db).await?;
    db.delete("model_context_projection_state")
        .execute(db)
        .await?;
    for event in events {
        project_model_context_event(db, event).await?;
    }
    Ok(())
}

async fn rebuild_transcript_projection_from_events(
    db: &dyn Database,
    events: &[SessionEvent],
) -> SessionDbResult<()> {
    db.delete("transcript_items").execute(db).await?;
    // Reindex only transcript geometry; replaying the general projector would also
    // insert duplicate input, rewrite session state and re-admit milestone work.
    for event in events {
        rebuild_transcript_event(db, event).await?;
    }
    if let Some(tail) = events.last() {
        update_projection_checkpoint(db, MaterializedProjection::Transcript, tail).await?;
    }
    Ok(())
}

async fn rebuild_transcript_event(db: &dyn Database, event: &SessionEvent) -> SessionDbResult<()> {
    match &event.kind {
        SessionEventKind::UserMessage { text, .. }
        | SessionEventKind::SubmissionAccepted {
            submission: bcode_session_models::PromptSubmission { text, .. },
        } => {
            insert_transcript_item(db, event, "user", "message", "complete", Some(text.clone()))
                .await?;
        }
        SessionEventKind::AssistantMessage { text }
        | SessionEventKind::AssistantResponseSegment { text, .. }
        | SessionEventKind::PositionedAssistantResponseSegment { text, .. } => {
            insert_transcript_item(
                db,
                event,
                "assistant",
                "message",
                "complete",
                Some(text.clone()),
            )
            .await?;
        }
        SessionEventKind::PluginStatusNote { text, .. } => {
            insert_transcript_item(
                db,
                event,
                "system",
                "plugin_status_note",
                "complete",
                Some(text.clone()),
            )
            .await?;
        }
        SessionEventKind::ToolCallRequested { .. }
        | SessionEventKind::PositionedToolCallRequested { .. } => {
            insert_transcript_item(db, event, "tool", "invocation", "running", None).await?;
        }
        SessionEventKind::ToolInvocationResultRecorded { record } => {
            finalize_tool_transcript_item(
                db,
                &record.invocation_id,
                event.sequence,
                record.is_error,
            )
            .await?;
        }
        SessionEventKind::ToolInvocationLifecycle { event: lifecycle } => {
            use bcode_session_models::ToolInvocationLifecycleStage as S;
            if matches!(lifecycle.stage, S::Completed | S::Cancelled | S::Failed) {
                finalize_tool_transcript_item(
                    db,
                    &lifecycle.invocation_id,
                    event.sequence,
                    matches!(lifecycle.stage, S::Cancelled | S::Failed),
                )
                .await?;
            }
        }
        SessionEventKind::ToolExchangeRequested { request } => {
            insert_transcript_item(
                db,
                event,
                "runtime",
                "tool_exchange_requested",
                "running",
                Some(serde_json::to_string(request)?),
            )
            .await?;
        }
        SessionEventKind::ToolExchangeResolved { event: resolution } => {
            insert_transcript_item(
                db,
                event,
                "runtime",
                "tool_exchange_resolved",
                "complete",
                Some(serde_json::to_string(resolution)?),
            )
            .await?;
        }
        SessionEventKind::ToolContribution {
            event: contribution,
        } => {
            insert_transcript_item(
                db,
                event,
                "runtime",
                "tool_contribution",
                "complete",
                Some(serde_json::to_string(contribution)?),
            )
            .await?;
        }
        _ => {}
    }
    Ok(())
}

async fn validate_storage_writer_contract_for_epoch(
    db: &dyn Database,
    expected_writer_epoch: u32,
) -> SessionDbResult<()> {
    crate::db_contract::validate_writer_contract(
        db,
        expected_writer_epoch,
        SESSION_STORAGE_CONTRACT_SCHEMA_VERSION,
        LEGACY_SESSION_STORAGE_WRITER_EPOCH,
        SESSION_STORAGE_CONTRACT_ID,
    )
    .await
}

async fn validate_storage_writer_contract(db: &dyn Database) -> SessionDbResult<()> {
    validate_storage_writer_contract_for_epoch(db, CURRENT_SESSION_STORAGE_WRITER_EPOCH).await
}

/// Apply per-connection Turso settings to a freshly opened append transaction.
///
/// Turso opens a new connection for every transaction. On the default `temp_store`, every
/// `INSERT ... RETURNING` and `UPSERT` materializes its result buffer in an ephemeral table backed
/// by a brand-new temporary *directory* (`mkdir`, `open`, `fcntl` lock, `unlink`, `rmdir`) per
/// statement, which profiled as the single largest cost of a canonical append. The ephemeral
/// buffers here hold at most a handful of rows, so memory-backed temp storage is strictly cheaper
/// and has no durability implications: temp objects never outlive the statement.
async fn configure_turso_connection(db: &dyn Database) -> SessionDbResult<()> {
    db.sqlite_temp_store_memory().await?;
    Ok(())
}

fn validate_interaction_guard(
    guard: Option<&dyn crate::DurableInteractionCommitGuard>,
) -> SessionDbResult<()> {
    if let Some(guard) = guard {
        guard.validate().map_err(|_| {
            SessionDbError::InvalidData("durable interaction execution authority lost".into())
        })?;
    }
    Ok(())
}

pub(crate) fn validate_durable_interaction_batch(
    events: &[(SessionEvent, Option<u64>)],
) -> SessionDbResult<()> {
    let invalid = || SessionDbError::InvalidData("invalid durable interaction atomic batch".into());
    let Some((first, _)) = events.first() else {
        return Err(invalid());
    };
    let SessionEventKind::DurableInteractionCommitted { operation } = &first.kind else {
        return Err(invalid());
    };
    match &operation.transition {
        bcode_session_models::DurableInteractionTransition::Complete {
            result,
            exchange_resolution,
            ..
        } => {
            if events.len() != 3
                || events[1].0.session_id != first.session_id
                || first.sequence.checked_add(1) != Some(events[1].0.sequence)
                || events[2].0.session_id != first.session_id
                || first.sequence.checked_add(2) != Some(events[2].0.sequence)
                || !matches!(&events[1].0.kind, SessionEventKind::ToolExchangeResolved { event } if event == exchange_resolution)
                || !matches!(&events[2].0.kind, SessionEventKind::ToolInvocationResultRecorded { record } if record == result.as_ref())
            {
                return Err(invalid());
            }
        }
        bcode_session_models::DurableInteractionTransition::Settle {
            exchange_resolution,
            ..
        } => {
            if events.len() != 2
                || events[1].0.session_id != first.session_id
                || first.sequence.checked_add(1) != Some(events[1].0.sequence)
                || !matches!(&events[1].0.kind, SessionEventKind::ToolExchangeResolved { event } if event == exchange_resolution)
            {
                return Err(invalid());
            }
        }
        _ if events.len() != 1 => return Err(invalid()),
        _ => {}
    }
    Ok(())
}

async fn validate_append_preconditions_without_writer(
    db: &dyn Database,
    event: &SessionEvent,
) -> SessionDbResult<()> {
    if matches!(
        event.kind,
        SessionEventKind::DurableInteractionCommitted { .. }
            | SessionEventKind::TurnContinuationCommitted { .. }
    ) {
        return Err(SessionDbError::InvalidData(
            "durable interaction requires typed atomic append".into(),
        ));
    }
    validate_append_preconditions_inner(db, event, None).await
}

/// `verified_tail` is the sequence of the event this transaction just appended, when its
/// [`validate_append_postconditions`] passed and nothing was written since: the tail and the
/// projection state are then known, and reading them again would only repeat those checks.
async fn validate_append_preconditions_inner(
    db: &dyn Database,
    event: &SessionEvent,
    verified_tail: Option<u64>,
) -> SessionDbResult<()> {
    bcode_session_models::CompactionSynthesisCheckpoint::from_event(event)
        .map_err(SessionDbError::InvalidData)?;
    validate_external_backend_append(db, event).await?;
    harness_operation::validate(db, event).await?;
    let canonical_tail = match verified_tail {
        Some(tail) => Some(tail),
        None => last_sequence(db).await?,
    };
    validate_append_identity(event, canonical_tail)?;
    Box::pin(crate::turn_continuation::validate_member_result(db, event)).await?;
    Box::pin(crate::turn_continuation::validate_append(db, event)).await?;
    crate::durable_interaction::validate_append(db, event).await?;
    crate::submission::validate_activation(db, event).await?;
    if verified_tail.is_some() {
        return Ok(());
    }
    validate_model_context_precondition(
        db,
        event,
        MODEL_CONTEXT_PROJECTION_ID,
        MODEL_CONTEXT_PROJECTION_SCHEMA_VERSION,
    )
    .await?;
    validate_context_occupancy_precondition(
        db,
        event,
        CONTEXT_OCCUPANCY_PROJECTION_ID,
        CONTEXT_OCCUPANCY_PROJECTION_SCHEMA_VERSION,
    )
    .await?;
    if let Some(expected) = canonical_tail {
        let snapshot = projection_checkpoint_snapshot(db).await?;
        validate_projection_checkpoint_snapshot(&snapshot, expected)?;
    }
    Ok(())
}

async fn validate_append_postconditions(
    db: &dyn Database,
    event: &SessionEvent,
) -> SessionDbResult<()> {
    let canonical_tail = last_sequence(db).await?;
    validate_append_tail(canonical_tail, event)?;
    let snapshot = projection_checkpoint_snapshot(db).await?;
    validate_projection_checkpoint_snapshot(&snapshot, event.sequence)?;
    validate_model_context_postcondition(
        db,
        event,
        MODEL_CONTEXT_PROJECTION_ID,
        MODEL_CONTEXT_PROJECTION_SCHEMA_VERSION,
    )
    .await?;
    validate_context_occupancy_precondition(
        db,
        event,
        CONTEXT_OCCUPANCY_PROJECTION_ID,
        CONTEXT_OCCUPANCY_PROJECTION_SCHEMA_VERSION,
    )
    .await
}

async fn project_migration_model_context_event(
    db: &dyn Database,
    event: &SessionEvent,
    state: &mut MigrationProjectionState,
) -> SessionDbResult<()> {
    if let Some(checkpoint) = state.model_context_checkpoint {
        let expected = event.sequence.saturating_sub(1);
        if event.sequence == 0 || checkpoint != expected {
            return Err(SessionDbError::ModelContextProjectionStale {
                checkpoint,
                expected,
            });
        }
    } else if event.sequence != 0 {
        return Err(SessionDbError::ProjectionStale {
            projection: "model_context",
            checkpoint: None,
            expected: event.sequence.saturating_sub(1),
        });
    }
    let event_type = model_context_event_kind_name(&event.kind);
    if !matches!(
        context_history_role(&event.kind),
        ContextHistoryRole::Excluded
    ) {
        if let Some(boundary) = compaction_boundary(event)? {
            db.delete("model_context_entries")
                .where_lte("event_seq", seq_to_value(boundary))
                .execute(db)
                .await?;
            db.delete("model_context_entries")
                .where_in(
                    "event_type",
                    vec![
                        DatabaseValue::String("context_compacted".to_owned()),
                        DatabaseValue::String("provider_context_compacted".to_owned()),
                    ],
                )
                .execute(db)
                .await?;
        }
        db.insert("model_context_entries")
            .value("event_seq", seq_to_value(event.sequence))
            .value("event_type", event_type)
            .value("payload", encode_session_event(event)?)
            .execute(db)
            .await?;
    }
    state.model_context_checkpoint = Some(event.sequence);
    Ok(())
}

async fn finalize_migration_model_context(
    db: &dyn Database,
    tail: &SessionEvent,
) -> SessionDbResult<()> {
    db.insert("model_context_projection_state")
        .value("projection_id", MODEL_CONTEXT_PROJECTION_ID)
        .value(
            "schema_version",
            DatabaseValue::Int64(i64::from(MODEL_CONTEXT_PROJECTION_SCHEMA_VERSION)),
        )
        .value("last_event_seq", seq_to_value(tail.sequence))
        .execute(db)
        .await?;
    Ok(())
}

async fn project_model_context_event(
    db: &dyn Database,
    event: &SessionEvent,
) -> SessionDbResult<()> {
    let state = db
        .select("model_context_projection_state")
        .columns(&["schema_version", "last_event_seq"])
        .where_eq("projection_id", MODEL_CONTEXT_PROJECTION_ID)
        .execute_first(db)
        .await?;
    match state.as_ref() {
        None if event.sequence == 0 => {}
        None => {
            return Err(SessionDbError::ProjectionStale {
                projection: "model_context",
                checkpoint: None,
                expected: event.sequence.saturating_sub(1),
            });
        }
        Some(row) => {
            let schema_version = required_i64(row, "schema_version").map(i64_to_u64)?;
            if schema_version != u64::from(MODEL_CONTEXT_PROJECTION_SCHEMA_VERSION) {
                return Err(SessionDbError::ModelContextProjectionVersion {
                    actual: schema_version,
                    expected: u64::from(MODEL_CONTEXT_PROJECTION_SCHEMA_VERSION),
                });
            }
            let checkpoint = required_i64(row, "last_event_seq").map(i64_to_u64)?;
            let expected = event.sequence.saturating_sub(1);
            if event.sequence == 0 || checkpoint != expected {
                return Err(SessionDbError::ModelContextProjectionStale {
                    checkpoint,
                    expected,
                });
            }
        }
    }

    let event_type = model_context_event_kind_name(&event.kind);
    if !matches!(
        context_history_role(&event.kind),
        ContextHistoryRole::Excluded
    ) {
        if let Some(boundary) = compaction_boundary(event)? {
            db.delete("model_context_entries")
                .where_lte("event_seq", seq_to_value(boundary))
                .execute(db)
                .await?;
            db.delete("model_context_entries")
                .where_in(
                    "event_type",
                    vec![
                        DatabaseValue::String("context_compacted".to_string()),
                        DatabaseValue::String("provider_context_compacted".to_string()),
                    ],
                )
                .execute(db)
                .await?;
        }
        db.insert("model_context_entries")
            .value("event_seq", seq_to_value(event.sequence))
            .value("event_type", event_type)
            .value("payload", encode_session_event(event)?)
            .execute(db)
            .await?;
    }

    db.upsert("model_context_projection_state")
        .value("projection_id", MODEL_CONTEXT_PROJECTION_ID)
        .value(
            "schema_version",
            DatabaseValue::Int64(i64::from(MODEL_CONTEXT_PROJECTION_SCHEMA_VERSION)),
        )
        .value("last_event_seq", seq_to_value(event.sequence))
        .execute(db)
        .await?;
    Ok(())
}

async fn finalize_migration_context_occupancy(
    db: &dyn Database,
    tail: &SessionEvent,
    state: &MigrationProjectionState,
) -> SessionDbResult<()> {
    db.insert("context_occupancy_projection")
        .value("projection_id", CONTEXT_OCCUPANCY_PROJECTION_ID)
        .value(
            "schema_version",
            DatabaseValue::Int64(i64::from(CONTEXT_OCCUPANCY_PROJECTION_SCHEMA_VERSION)),
        )
        .value(
            "context_epoch",
            seq_to_value(state.authoritative.context_epoch),
        )
        .value(
            "occupancy_json",
            state
                .authoritative
                .context_occupancy
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?,
        )
        .execute(db)
        .await?;
    update_projection_checkpoint(db, MaterializedProjection::RequestContextOccupancy, tail).await?;
    Ok(())
}

/// Reconcile the authoritative context-occupancy row for `event` without advancing its checkpoint.
async fn project_context_occupancy_row(
    db: &dyn Database,
    event: &SessionEvent,
) -> SessionDbResult<()> {
    use bcode_session_models::{RequestContextOccupancy, SessionEventKind};

    let row = db
        .select("context_occupancy_projection")
        .columns(&["schema_version", "context_epoch", "occupancy_json"])
        .where_eq("projection_id", CONTEXT_OCCUPANCY_PROJECTION_ID)
        .execute_first(db)
        .await?;
    let (context_epoch, current) = if let Some(row) = row.as_ref() {
        let schema_version = required_i64(row, "schema_version").map(i64_to_u64)?;
        if schema_version != u64::from(CONTEXT_OCCUPANCY_PROJECTION_SCHEMA_VERSION) {
            return Err(SessionDbError::ProjectionIncompatible {
                projection: MaterializedProjection::RequestContextOccupancy.as_str(),
                actual: schema_version,
                expected: u64::from(CONTEXT_OCCUPANCY_PROJECTION_SCHEMA_VERSION),
            });
        }
        let context_epoch = required_i64(row, "context_epoch").map(i64_to_u64)?;
        let current = optional_string(row, "occupancy_json")
            .map(|json| serde_json::from_str::<RequestContextOccupancy>(&json))
            .transpose()?;
        (context_epoch, current)
    } else {
        (0, None)
    };

    let (context_epoch, occupancy) = match &event.kind {
        SessionEventKind::ModelChanged { .. }
        | SessionEventKind::ContextCompacted { .. }
        | SessionEventKind::ProviderContextCompacted { .. } => (event.sequence, None),
        SessionEventKind::RequestContextObserved { observation } => (
            context_epoch,
            RequestContextOccupancy::reconcile(
                current.as_ref(),
                context_epoch,
                event.sequence,
                observation.clone(),
            ),
        ),
        _ => (context_epoch, current),
    };
    db.upsert("context_occupancy_projection")
        .value("projection_id", CONTEXT_OCCUPANCY_PROJECTION_ID)
        .value(
            "schema_version",
            DatabaseValue::Int64(i64::from(CONTEXT_OCCUPANCY_PROJECTION_SCHEMA_VERSION)),
        )
        .value("context_epoch", seq_to_value(context_epoch))
        .value(
            "occupancy_json",
            occupancy.as_ref().map(serde_json::to_string).transpose()?,
        )
        .execute(db)
        .await?;
    Ok(())
}

/// Project one canonical event into every derived read model and checkpoint them together.
///
/// This is the durable append hot path. Each statement is a full Turso round trip, so the base
/// projections and the occupancy projection share one multi-row checkpoint write instead of
/// advancing checkpoints one projection at a time.
pub(crate) async fn append_event_projections(
    db: &dyn Database,
    event: &SessionEvent,
    activity_timestamp_ms: Option<u64>,
) -> SessionDbResult<()> {
    insert_event(db, event, activity_timestamp_ms).await?;
    project_appended_event(db, event).await
}

async fn project_appended_event(db: &dyn Database, event: &SessionEvent) -> SessionDbResult<()> {
    project_event(db, event, true).await?;
    crate::child_projection::project(db, event).await?;
    project_model_context_event(db, event).await?;
    project_context_occupancy_row(db, event).await?;
    upsert_projection_checkpoints(db, MaterializedProjection::all(), event).await?;
    crate::storage_upgrade::project_extension_projections(
        db,
        crate::storage_upgrade::EXTENSION_PROJECTIONS,
        event,
    )
    .await?;
    project_turn_receipt(db, event).await
}

async fn project_turn_evidence(db: &dyn Database, event: &SessionEvent) -> SessionDbResult<()> {
    if harness_operation::project(db, event).await? {
        return Ok(());
    }
    if project_external_backend(db, event).await? {
        return Ok(());
    }
    if let Some(checkpoint) = bcode_session_models::CompactionSynthesisCheckpoint::from_event(event)
        .map_err(SessionDbError::InvalidData)?
    {
        db.insert("turn_evidence")
            .value("turn_id", checkpoint.operation_key)
            .value("evidence_kind", "compaction")
            .value("segment_order", seq_to_value(event.sequence))
            .value("event_seq", seq_to_value(event.sequence))
            .execute(db)
            .await?;
        return Ok(());
    }
    let (turn_id, kind, order) = match &event.kind {
        SessionEventKind::TraceEvent { trace } if matches!(&trace.payload, bcode_session_models::SessionTracePayload::ProviderEvent { event_type, .. } if event_type == bcode_session_models::PROVIDER_RETRY_CHECKPOINT_EVENT) =>
        {
            let Some(turn_id) = trace.turn_id.as_ref() else {
                return Ok(());
            };
            (turn_id, "retry", event.sequence)
        }
        SessionEventKind::ModelTurnFinished { turn_id, .. } => (turn_id, "terminal", 0),
        SessionEventKind::AssistantResponseSegment {
            turn_id,
            segment_order,
            ..
        }
        | SessionEventKind::PositionedAssistantResponseSegment {
            turn_id,
            segment_order,
            ..
        } => (turn_id, "output", u64::from(*segment_order)),
        _ => return Ok(()),
    };
    db.insert("turn_evidence")
        .value("turn_id", turn_id.clone())
        .value("evidence_kind", kind)
        .value("segment_order", seq_to_value(order))
        .value("event_seq", seq_to_value(event.sequence))
        .execute(db)
        .await?;
    Ok(())
}

async fn project_turn_receipt(db: &dyn Database, event: &SessionEvent) -> SessionDbResult<()> {
    crate::submission::project(db, event).await?;
    project_turn_evidence(db, event).await?;
    let admission = match &event.kind {
        SessionEventKind::UserMessage { admission, .. } => admission,
        SessionEventKind::SubmissionAccepted { submission }
            if submission.target
                == (bcode_session_models::SubmissionTarget::OwnTurn {
                    turn_id: bcode_session_models::TurnId::from_accepted_event(
                        event.session_id,
                        event.sequence,
                    ),
                })
                && submission.id
                    == bcode_session_models::SubmissionId::for_queued_turn(
                        submission.target.turn_id(),
                    ) =>
        {
            &submission.admission
        }
        _ => return Ok(()),
    };
    let Some((producer, idempotency_key)) = admission.idempotency_identity() else {
        return Ok(());
    };
    let receipt =
        bcode_session_models::TurnReceipt::from_accepted_event(event.session_id, event.sequence);
    db.insert("turn_receipts")
        .value("producer", producer.to_owned())
        .value("idempotency_key", idempotency_key.to_owned())
        .value(
            "accepted_event_seq",
            seq_to_value(receipt.accepted_event_sequence),
        )
        .value("turn_id", receipt.turn_id.to_string())
        .value("work_id", receipt.work_id.to_string())
        .execute(db)
        .await?;
    Ok(())
}

async fn project_materialized_event_without_checkpoints(
    db: &dyn Database,
    event: &SessionEvent,
) -> SessionDbResult<()> {
    project_event(db, event, false).await?;
    crate::child_projection::project(db, event).await
}

async fn finalize_migration_session_state(
    db: &dyn Database,
    tail: &SessionEvent,
) -> SessionDbResult<()> {
    db.upsert("session_state")
        .value("session_id", tail.session_id.to_string())
        .value("last_event_seq", seq_to_value(tail.sequence))
        .value("updated_at_ms", seq_to_value(event_created_at_ms(tail)))
        .execute(db)
        .await?;
    Ok(())
}

async fn project_migration_materialized_checkpoints_at_tail(
    db: &dyn Database,
    event: &SessionEvent,
) -> SessionDbResult<()> {
    upsert_projection_checkpoints(db, &BASE_MATERIALIZED_PROJECTIONS, event).await
}

/// Advance the supplied projection checkpoints to `event` in one multi-row upsert.
async fn upsert_projection_checkpoints(
    db: &dyn Database,
    projections: &[MaterializedProjection],
    event: &SessionEvent,
) -> SessionDbResult<()> {
    let rows = projections
        .iter()
        .map(|projection| {
            vec![
                (
                    "projection_name",
                    DatabaseValue::String(projection.as_str().to_owned()),
                ),
                ("last_event_seq", seq_to_value(event.sequence)),
                (
                    "projection_version",
                    DatabaseValue::Int64(i64::from(projection.schema_version())),
                ),
                ("updated_at_ms", seq_to_value(event_created_at_ms(event))),
            ]
        })
        .collect();
    let mut statement = db.upsert_multi("projection_checkpoints");
    statement
        .values(rows)
        .unique(vec![Box::new(switchy::database::query::identifier(
            "projection_name",
        ))]);
    statement.execute(db).await?;
    Ok(())
}

/// Load remembered per-model reasoning selections from the session-state projection.
async fn load_reasoning_memory(
    db: &dyn Database,
    session_id: SessionId,
) -> SessionDbResult<ReasoningMemory> {
    let row = db
        .select("session_state")
        .columns(&["reasoning_by_model"])
        .where_eq("session_id", session_id.to_string())
        .execute_first(db)
        .await?;
    Ok(row
        .as_ref()
        .and_then(|row| optional_string(row, "reasoning_by_model"))
        .as_deref()
        .map_or_else(ReasoningMemory::default, decode_reasoning_by_model))
}

/// Read the projection's active provider/model pair, when both are known.
async fn active_model_scope(
    db: &dyn Database,
    session_id: SessionId,
) -> SessionDbResult<Option<bcode_session_models::ModelScopeKey>> {
    let row = db
        .select("session_state")
        .columns(&["current_provider", "current_model"])
        .where_eq("session_id", session_id.to_string())
        .execute_first(db)
        .await?;
    Ok(row.as_ref().and_then(|row| {
        let provider = optional_string(row, "current_provider")?;
        let model = optional_string(row, "current_model")?;
        Some(bcode_session_models::ModelScopeKey::new(provider, model))
    }))
}

/// Insert or update one remembered reasoning selection, evicting least-recently-updated entries.
fn remember_reasoning_in_projection(
    memory: &mut std::collections::BTreeMap<
        bcode_session_models::ModelScopeKey,
        crate::state::RememberedReasoning,
    >,
    order: &mut Vec<bcode_session_models::ModelScopeKey>,
    scope: bcode_session_models::ModelScopeKey,
    reasoning: crate::state::RememberedReasoning,
) {
    order.retain(|existing| existing != &scope);
    if reasoning == crate::state::RememberedReasoning::default() {
        memory.remove(&scope);
        return;
    }
    memory.insert(scope.clone(), reasoning);
    order.push(scope);
    while order.len() > crate::state::REASONING_MEMORY_CAPACITY {
        let evicted = order.remove(0);
        memory.remove(&evicted);
    }
}

#[allow(clippy::too_many_lines)]
async fn project_event(
    db: &dyn Database,
    event: &SessionEvent,
    update_state: bool,
) -> SessionDbResult<()> {
    if update_state {
        update_session_state(db, event).await?;
    }
    recorded_activity::project(db, event).await?;
    crate::milestone::project(db, event).await?;
    crate::db_managed_tool::project(db, event).await?;
    project_native_harness_usage(db, event).await?;
    match &event.kind {
        SessionEventKind::SessionCreated {
            name,
            working_directory,
            ..
        } => {
            db.upsert("session_state")
                .value("session_id", event.session_id.to_string())
                .value("last_event_seq", seq_to_value(event.sequence))
                .value("explicit_name", name.clone())
                .value("title", name.clone())
                .value(
                    "working_directory",
                    working_directory.to_string_lossy().to_string(),
                )
                .value("updated_at_ms", seq_to_value(event_created_at_ms(event)))
                .execute(db)
                .await?;
        }
        SessionEventKind::ChildSessionCreated { request, .. } => {
            if request.child_id != event.session_id
                || request.parent_id == event.session_id
                || event.sequence != 1
            {
                return Err(SessionDbError::InvalidRow {
                    column: "child_session_created".into(),
                });
            }
            let row = db
                .select("session_state")
                .columns(&["parent_id"])
                .where_eq("session_id", event.session_id.to_string())
                .execute_first(db)
                .await?
                .ok_or_else(|| SessionDbError::InvalidRow {
                    column: "missing child session state".into(),
                })?;
            if optional_string(&row, "parent_id").is_some() {
                return Err(SessionDbError::InvalidRow {
                    column: "immutable parent_id".into(),
                });
            }
            db.update("session_state")
                .value("parent_id", request.parent_id.to_string())
                .where_eq("session_id", event.session_id.to_string())
                .execute(db)
                .await?;
        }
        SessionEventKind::ExecutionSessionCreated {
            provenance,
            visibility,
        } => {
            db.update("session_state")
                .value(
                    "execution_provenance",
                    serde_json::to_string(provenance)
                        .expect("execution session provenance serializes"),
                )
                .value(
                    "visibility",
                    serde_json::to_string(visibility).expect("session visibility serializes"),
                )
                .where_eq("session_id", event.session_id.to_string())
                .execute(db)
                .await?;
        }
        SessionEventKind::SessionRenamed { name } => {
            db.update("session_state")
                .value("explicit_name", name.clone())
                .value("title", name.clone())
                .where_eq("session_id", event.session_id.to_string())
                .execute(db)
                .await?;
        }
        SessionEventKind::ModelChanged {
            provider,
            model,
            selection_source,
            external_auth_binding,
            account_reference,
            ..
        } => {
            // Restore the reasoning selection remembered for the incoming provider/model pair so
            // the projection matches in-memory state without replaying history.
            let (memory, _) = load_reasoning_memory(db, event.session_id).await?;
            let remembered = memory
                .get(&bcode_session_models::ModelScopeKey::new(provider, model))
                .cloned()
                .unwrap_or_default();
            db.update("session_state")
                .value("current_provider", provider.clone())
                .value("current_model", model.clone())
                .value(
                    "model_selection_source",
                    encode_model_selection_source(*selection_source),
                )
                .value("external_auth_binding", external_auth_binding.clone())
                .value("account_reference", account_reference.clone())
                .value("reasoning_effort", remembered.effort)
                .value("reasoning_summary", remembered.summary)
                .where_eq("session_id", event.session_id.to_string())
                .execute(db)
                .await?;
        }
        SessionEventKind::ReasoningChanged {
            effort,
            summary,
            model_scope,
        } => {
            let (mut memory, mut order) = load_reasoning_memory(db, event.session_id).await?;
            // Fall back to the projection's active model for history persisted before reasoning
            // selections carried an explicit scope.
            let scope = match model_scope.clone() {
                Some(scope) => Some(scope),
                None => active_model_scope(db, event.session_id).await?,
            };
            if let Some(scope) = scope {
                remember_reasoning_in_projection(
                    &mut memory,
                    &mut order,
                    scope,
                    crate::state::RememberedReasoning {
                        effort: effort.clone(),
                        summary: summary.clone(),
                    },
                );
            }
            db.update("session_state")
                .value("reasoning_effort", effort.clone())
                .value("reasoning_summary", summary.clone())
                .value(
                    "reasoning_by_model",
                    encode_reasoning_by_model(&memory, &order),
                )
                .where_eq("session_id", event.session_id.to_string())
                .execute(db)
                .await?;
        }
        SessionEventKind::UserMessage { text, .. }
        | SessionEventKind::SubmissionAccepted {
            submission: bcode_session_models::PromptSubmission { text, .. },
        } => {
            db.insert("input_messages")
                .value("input_seq", seq_to_value(event.sequence))
                .value("event_seq", seq_to_value(event.sequence))
                .value("created_at_ms", seq_to_value(event_created_at_ms(event)))
                .value("text", text.clone())
                .execute(db)
                .await?;
            if db
                .select("session_state")
                .columns(&["derived_title"])
                .where_eq("session_id", event.session_id.to_string())
                .execute_first(db)
                .await?
                .as_ref()
                .and_then(|row| optional_string(row, "derived_title"))
                .is_none()
            {
                db.update("session_state")
                    .value("derived_title", crate::title_from_first_prompt(text))
                    .where_eq("session_id", event.session_id.to_string())
                    .execute(db)
                    .await?;
            }
            insert_transcript_item(db, event, "user", "message", "complete", Some(text.clone()))
                .await?;
        }
        SessionEventKind::ModelUsage { usage, .. } => {
            project_session_usage(db, event, usage).await?;
        }
        SessionEventKind::AssistantMessage { text }
        | SessionEventKind::AssistantResponseSegment { text, .. }
        | SessionEventKind::PositionedAssistantResponseSegment { text, .. } => {
            insert_transcript_item(
                db,
                event,
                "assistant",
                "message",
                "complete",
                Some(text.clone()),
            )
            .await?;
        }
        SessionEventKind::PluginStatusNote { text, .. } => {
            insert_transcript_item(
                db,
                event,
                "system",
                "plugin_status_note",
                "complete",
                Some(text.clone()),
            )
            .await?;
        }
        SessionEventKind::ToolCallRequested {
            tool_call_id,
            tool_name,
            ..
        }
        | SessionEventKind::PositionedToolCallRequested {
            tool_call_id,
            tool_name,
            ..
        } => {
            db.insert("tool_runs")
                .value("tool_call_id", tool_call_id.clone())
                .value("event_seq_start", seq_to_value(event.sequence))
                .value("status", "running")
                .value("tool_name", tool_name.clone())
                .value("started_at_ms", seq_to_value(event_created_at_ms(event)))
                .execute(db)
                .await?;
            insert_transcript_item(db, event, "tool", "invocation", "running", None).await?;
        }
        SessionEventKind::ToolInvocationResultRecorded { record } => {
            db.update("tool_runs")
                .value("event_seq_end", seq_to_value(event.sequence))
                .value("status", if record.is_error { "error" } else { "complete" })
                .value("completed_at_ms", seq_to_value(event_created_at_ms(event)))
                .value("is_error", bool_to_value(record.is_error))
                .where_eq("tool_call_id", record.invocation_id.clone())
                .execute(db)
                .await?;
            if let Some(ToolInvocationResult::Artifact { artifact }) = &record.result {
                project_artifact_references(db, event.sequence, artifact).await?;
            }
            finalize_tool_transcript_item(
                db,
                &record.invocation_id,
                event.sequence,
                record.is_error,
            )
            .await?;
        }
        SessionEventKind::ToolInvocationLifecycle { event: lifecycle } => {
            let status = match lifecycle.stage {
                bcode_session_models::ToolInvocationLifecycleStage::Started
                | bcode_session_models::ToolInvocationLifecycleStage::Progress
                | bcode_session_models::ToolInvocationLifecycleStage::Waiting => "running",
                bcode_session_models::ToolInvocationLifecycleStage::Completed => "complete",
                bcode_session_models::ToolInvocationLifecycleStage::Cancelled => "cancelled",
                bcode_session_models::ToolInvocationLifecycleStage::Failed => "error",
            };
            if matches!(
                lifecycle.stage,
                bcode_session_models::ToolInvocationLifecycleStage::Completed
                    | bcode_session_models::ToolInvocationLifecycleStage::Cancelled
                    | bcode_session_models::ToolInvocationLifecycleStage::Failed
            ) {
                let is_error = matches!(
                    lifecycle.stage,
                    bcode_session_models::ToolInvocationLifecycleStage::Failed
                        | bcode_session_models::ToolInvocationLifecycleStage::Cancelled
                );
                db.update("tool_runs")
                    .value("event_seq_end", seq_to_value(event.sequence))
                    .value("status", status)
                    .value("completed_at_ms", seq_to_value(event_created_at_ms(event)))
                    .value("is_error", bool_to_value(is_error))
                    .where_eq("tool_call_id", lifecycle.invocation_id.clone())
                    .execute(db)
                    .await?;
                finalize_tool_transcript_item(
                    db,
                    &lifecycle.invocation_id,
                    event.sequence,
                    is_error,
                )
                .await?;
            }
        }
        SessionEventKind::ToolContribution {
            event: contribution,
        } => {
            insert_transcript_item(
                db,
                event,
                "runtime",
                "tool_contribution",
                "complete",
                Some(serde_json::to_string(contribution)?),
            )
            .await?;
        }
        SessionEventKind::ToolExchangeRequested { request } => {
            insert_transcript_item(
                db,
                event,
                "runtime",
                "tool_exchange_requested",
                "running",
                Some(serde_json::to_string(request)?),
            )
            .await?;
        }
        SessionEventKind::ToolExchangeResolved { event: resolution } => {
            insert_transcript_item(
                db,
                event,
                "runtime",
                "tool_exchange_resolved",
                "complete",
                Some(serde_json::to_string(resolution)?),
            )
            .await?;
        }
        SessionEventKind::RuntimeWorkStarted {
            work_id,
            kind,
            label,
            parent_work_id,
            started_at_ms,
            cancellable,
            ..
        } => {
            // A later start may resume suspended work, but cannot reopen a terminal ID.
            let existing = db
                .select("runtime_work")
                .columns(&["status", "kind"])
                .where_eq("work_id", work_id.to_string())
                .execute_first(db)
                .await?;
            if let Some(row) = existing {
                crate::db_runtime_work::parse_runtime_work_kind(&required_string(&row, "kind")?)
                    .ok_or_else(|| SessionDbError::InvalidRow {
                        column: "kind".to_owned(),
                    })?;
                let status = crate::db_runtime_work::parse_runtime_work_status(&required_string(
                    &row, "status",
                )?)
                .ok_or_else(|| SessionDbError::InvalidRow {
                    column: "status".to_owned(),
                })?;
                if status.is_terminal() {
                    return Ok(());
                }
            }
            db.upsert("runtime_work")
                .unique(&["work_id"])
                .value("work_id", work_id.to_string())
                .value("event_seq_start", seq_to_value(event.sequence))
                .value("event_seq_end", DatabaseValue::Null)
                .value("finished_at_ms", DatabaseValue::Null)
                .value("message", DatabaseValue::Null)
                .value("kind", runtime_work_kind_name(*kind))
                .value("label", label.clone())
                .value(
                    "status",
                    runtime_work_status_name(RuntimeWorkStatus::Running),
                )
                .value(
                    "parent_work_id",
                    parent_work_id.as_ref().map(ToString::to_string),
                )
                .value("started_at_ms", started_at_ms.map(seq_to_value))
                .value("cancellable", bool_to_value(*cancellable))
                .execute(db)
                .await?;
        }
        SessionEventKind::RuntimeWorkCancelRequested { work_id, .. } => {
            db.update("runtime_work")
                .value(
                    "status",
                    runtime_work_status_name(RuntimeWorkStatus::Cancelling),
                )
                .where_eq("work_id", work_id.to_string())
                .where_in(
                    "status",
                    [
                        RuntimeWorkStatus::Queued,
                        RuntimeWorkStatus::Running,
                        RuntimeWorkStatus::Cancelling,
                    ]
                    .map(|status| {
                        DatabaseValue::String(runtime_work_status_name(status).to_owned())
                    })
                    .to_vec(),
                )
                .execute(db)
                .await?;
        }
        SessionEventKind::RuntimeWorkFinished {
            work_id,
            status,
            finished_at_ms,
            message,
        } => {
            db.update("runtime_work")
                .value("event_seq_end", seq_to_value(event.sequence))
                .value("status", runtime_work_status_name(*status))
                .value("finished_at_ms", finished_at_ms.map(seq_to_value))
                .value("message", message.clone())
                .where_eq("work_id", work_id.to_string())
                .where_in(
                    "status",
                    [
                        RuntimeWorkStatus::Queued,
                        RuntimeWorkStatus::Running,
                        RuntimeWorkStatus::Cancelling,
                        RuntimeWorkStatus::Suspended,
                    ]
                    .map(|status| {
                        DatabaseValue::String(runtime_work_status_name(status).to_owned())
                    })
                    .to_vec(),
                )
                .execute(db)
                .await?;
        }
        SessionEventKind::RuntimeWorkProgress {
            work_id, message, ..
        } => {
            db.update("runtime_work")
                .value("message", message.clone())
                .where_eq("work_id", work_id.to_string())
                .where_in(
                    "status",
                    [
                        RuntimeWorkStatus::Queued,
                        RuntimeWorkStatus::Running,
                        RuntimeWorkStatus::Cancelling,
                    ]
                    .map(|status| {
                        DatabaseValue::String(runtime_work_status_name(status).to_owned())
                    })
                    .to_vec(),
                )
                .execute(db)
                .await?;
        }
        SessionEventKind::WorkingDirectoryChanged {
            new_working_directory,
            ..
        } => {
            db.update("session_state")
                .value(
                    "working_directory",
                    new_working_directory.to_string_lossy().to_string(),
                )
                .where_eq("session_id", event.session_id.to_string())
                .execute(db)
                .await?;
        }
        kind @ SessionEventKind::ExternalHarnessOperation { .. } => {
            if let Some(text) = crate::managed_submission_text(kind) {
                project_managed_submission(db, event, text).await?;
            }
        }
        _ => {}
    }

    Ok(())
}

/// Managed input joins input history and names an untitled session, like a user message.
/// The canonical submission stays in the managed operation; no transcript row is added.
async fn project_managed_submission(
    db: &dyn Database,
    event: &SessionEvent,
    text: &str,
) -> Result<(), DatabaseError> {
    db.insert("input_messages")
        .value("input_seq", seq_to_value(event.sequence))
        .value("event_seq", seq_to_value(event.sequence))
        .value("created_at_ms", seq_to_value(event_created_at_ms(event)))
        .value("text", text.to_owned())
        .execute(db)
        .await?;
    if db
        .select("session_state")
        .columns(&["derived_title"])
        .where_eq("session_id", event.session_id.to_string())
        .execute_first(db)
        .await?
        .as_ref()
        .and_then(|row| optional_string(row, "derived_title"))
        .is_none()
    {
        db.update("session_state")
            .value("derived_title", crate::title_from_first_prompt(text))
            .where_eq("session_id", event.session_id.to_string())
            .execute(db)
            .await?;
    }
    Ok(())
}

async fn validate_original_usage_duplicate(
    db: &dyn Database,
    event: &SessionEvent,
    original: Option<&bcode_session_models::OriginalUsage>,
) -> SessionDbResult<()> {
    let SessionEventKind::ModelUsage { usage, .. } = &event.kind else {
        return Ok(());
    };
    let Some(request_id) = &usage.request_id else {
        return Ok(());
    };
    let Some(row) = db
        .select("session_usage_requests")
        .columns(&["event_seq"])
        .where_eq("request_key", request_id.clone())
        .execute_first(db)
        .await?
    else {
        return Ok(());
    };
    let canonical = db
        .select("events")
        .columns(&["payload"])
        .where_eq("event_seq", required_i64(&row, "event_seq")?)
        .execute_first(db)
        .await?
        .ok_or_else(|| SessionDbError::InvalidRow {
            column: "missing usage source".into(),
        })?;
    let payload = required_string(&canonical, "payload")?;
    let previous = decode_session_event(&payload)?;
    if let SessionEventKind::ModelUsage {
        usage: previous, ..
    } = previous.kind
        && previous.observation_ordinal == usage.observation_ordinal
        && crate::persisted::original_usage(&payload)
            .map_err(|column| SessionDbError::InvalidRow { column })?
            .as_ref()
            != original
    {
        return Err(SessionDbError::InvalidRow {
            column: "conflicting duplicate original billing evidence".into(),
        });
    }
    Ok(())
}

pub(crate) fn validate_renormalized_usage(
    previous: &SessionTokenUsage,
    next: &bcode_session_models::SessionUsageValuation,
) -> SessionDbResult<()> {
    if previous.catalog_family != next.usage.catalog_family
        || previous.catalog_api_surface != next.usage.catalog_api_surface
    {
        return Err(SessionDbError::InvalidRow {
            column: "normalization changed catalog attribution".into(),
        });
    }
    if previous.request != next.usage.request
        || previous.request_id != next.usage.request_id
        || previous.observation_id != next.usage.observation_id
        || previous.terminal != next.usage.terminal
        || previous.observation_ordinal != next.usage.observation_ordinal
        || previous.catalog_provider_id != next.usage.catalog_provider_id
        || previous.catalog_entry_id != next.usage.catalog_entry_id
        || previous.pricing_target != next.usage.pricing_target
    {
        return Err(SessionDbError::InvalidRow {
            column: "normalization changed request attribution".into(),
        });
    }
    let mut usage = next.usage.clone();
    usage.cost = Some(next.cost.clone());
    usage
        .validate()
        .map_err(|column| SessionDbError::InvalidRow { column })
}

async fn project_session_usage(
    db: &dyn Database,
    event: &SessionEvent,
    usage: &SessionTokenUsage,
) -> SessionDbResult<()> {
    let request_key = usage
        .request_id
        .clone()
        .unwrap_or_else(|| format!("event:{}", event.sequence));
    let existing = db
        .select("session_usage_requests")
        .columns(&[
            "usage_json",
            "cost_json",
            "first_observed_at_ms",
            "event_seq",
        ])
        .where_eq("request_key", request_key.clone())
        .execute_first(db)
        .await?;
    let current = existing
        .as_ref()
        .map(|row| {
            serde_json::from_str::<SessionTokenUsage>(&required_string(row, "usage_json")?).map_err(
                |_| SessionDbError::InvalidRow {
                    column: "session_usage_requests.usage_json".to_owned(),
                },
            )
        })
        .transpose()?;
    let accounting_error = |message: String| SessionDbError::InvalidRow {
        column: format!("session_usage: {message}"),
    };
    let canonical_current = if let Some(row) = &existing {
        let canonical = db
            .select("events")
            .columns(&["payload"])
            .where_eq("event_seq", required_i64(row, "event_seq")?)
            .execute_first(db)
            .await?
            .ok_or_else(|| SessionDbError::InvalidRow {
                column: "missing canonical usage".into(),
            })?;
        let event = decode_session_event(&required_string(&canonical, "payload")?)?;
        let SessionEventKind::ModelUsage { usage, .. } = event.kind else {
            return Err(SessionDbError::InvalidRow {
                column: "invalid canonical usage kind".into(),
            });
        };
        Some(usage)
    } else {
        None
    };
    if !crate::usage::accepts(canonical_current.as_ref(), usage).map_err(accounting_error)? {
        return Ok(());
    }
    let mut summary = read_session_usage_summary(db).await?;
    let mut current = current;
    if let (Some(current), Some(row)) = (&mut current, &existing) {
        current.cost = optional_string(row, "cost_json")
            .map(|json| serde_json::from_str(&json))
            .transpose()?;
    }
    let mut projected = usage.clone();
    // Existing embedded estimates may seed disposable state during upgrade/replay.
    // They never constrain a later catalog valuation or replace missing usage facts.
    projected.cost = Some(usage.cost.clone().unwrap_or(
        bcode_session_models::SessionCostEstimate::Unavailable {
            reason: bcode_session_models::SessionCostUnavailableReason::RequestPricingUnavailable,
        },
    ));
    crate::usage::replace(&mut summary, current.as_ref(), &projected).map_err(accounting_error)?;
    let first_observed = existing
        .as_ref()
        .map(|row| required_i64(row, "first_observed_at_ms"))
        .transpose()?
        .unwrap_or_else(|| i64::try_from(event.timestamp_ms).unwrap_or(i64::MAX));
    db.upsert("session_usage_requests")
        .unique(&["request_key"])
        .value("request_key", request_key)
        .value("usage_json", serde_json::to_string(usage)?)
        .value("cost_json", serde_json::to_string(&projected.cost)?)
        .value("first_observed_at_ms", DatabaseValue::Int64(first_observed))
        .value("event_seq", seq_to_value(event.sequence))
        .execute(db)
        .await?;
    db.upsert("session_usage_projection")
        .unique(&["projection_id"])
        .value("projection_id", DatabaseValue::Int32(1))
        .value("summary_json", serde_json::to_string(&summary)?)
        .execute(db)
        .await?;
    Ok(())
}

/// Fold vendor-reported native harness usage into the request-keyed usage projection.
///
/// Each native usage observation is one immutable terminal request contribution keyed by its
/// generation-scoped observation identity. Its vendor-reported cost (or absence of cost) is
/// recorded as-is and never valued by a pricing catalog. An identical redelivery is idempotent;
/// a conflicting observation for an existing identity is rejected.
async fn project_native_harness_usage(
    db: &dyn Database,
    event: &SessionEvent,
) -> SessionDbResult<()> {
    let contributions = bcode_session_models::native_harness_usage_in_event(&event.kind);
    if contributions.is_empty() {
        return Ok(());
    }
    let invalid = |column: String| SessionDbError::InvalidRow { column };
    let mut summary = read_session_usage_summary(db).await?;
    let mut changed = false;
    for usage in contributions {
        usage.validate().map_err(invalid)?;
        let Some(key) = usage.request_id.clone() else {
            return Err(invalid(
                "native harness usage requires a request key".into(),
            ));
        };
        if let Some(row) = db
            .select("session_usage_requests")
            .columns(&["usage_json", "cost_json"])
            .where_eq("request_key", key.clone())
            .execute_first(db)
            .await?
        {
            let mut previous: SessionTokenUsage =
                serde_json::from_str(&required_string(&row, "usage_json")?)?;
            previous.cost = optional_string(&row, "cost_json")
                .map(|json| serde_json::from_str(&json))
                .transpose()?;
            if previous == usage {
                continue;
            }
            return Err(invalid(
                "session_usage: conflicting native harness usage observation".into(),
            ));
        }
        crate::usage::replace(&mut summary, None, &usage)
            .map_err(|message| invalid(format!("session_usage: {message}")))?;
        let mut facts = usage.clone();
        facts.cost = None;
        db.insert("session_usage_requests")
            .value("request_key", key)
            .value("usage_json", serde_json::to_string(&facts)?)
            .value(
                "cost_json",
                usage.cost.as_ref().map(serde_json::to_string).transpose()?,
            )
            .value(
                "first_observed_at_ms",
                DatabaseValue::Int64(i64::try_from(event.timestamp_ms).unwrap_or(i64::MAX)),
            )
            .value("event_seq", seq_to_value(event.sequence))
            .execute(db)
            .await?;
        changed = true;
    }
    if changed {
        db.upsert("session_usage_projection")
            .unique(&["projection_id"])
            .value("projection_id", DatabaseValue::Int32(1))
            .value("summary_json", serde_json::to_string(&summary)?)
            .execute(db)
            .await?;
    }
    Ok(())
}

async fn set_projected_request_cost(
    db: &dyn Database,
    event: &SessionEvent,
    cost: &bcode_session_models::SessionCostEstimate,
) -> SessionDbResult<()> {
    let SessionEventKind::ModelUsage { usage, .. } = &event.kind else {
        return Ok(());
    };
    let key = usage
        .request_id
        .clone()
        .unwrap_or_else(|| format!("event:{}", event.sequence));
    let row = db
        .select("session_usage_requests")
        .columns(&["usage_json", "cost_json", "event_seq"])
        .where_eq("request_key", key.clone())
        .execute_first(db)
        .await?
        .ok_or_else(|| SessionDbError::InvalidRow {
            column: "session_usage_requests".to_owned(),
        })?;
    // Duplicate/stale usage must not overwrite an explicitly repriced contribution.
    if required_i64(&row, "event_seq")? != i64::try_from(event.sequence).unwrap_or(i64::MAX) {
        return Ok(());
    }
    let mut previous: SessionTokenUsage =
        serde_json::from_str(&required_string(&row, "usage_json")?)?;
    previous.cost = optional_string(&row, "cost_json")
        .map(|json| serde_json::from_str(&json))
        .transpose()?;
    let mut next = previous.clone();
    next.cost = Some(cost.clone());
    let mut summary = read_session_usage_summary(db).await?;
    crate::usage::replace(&mut summary, Some(&previous), &next)
        .map_err(|message| SessionDbError::InvalidRow { column: message })?;
    db.update("session_usage_requests")
        .value("cost_json", serde_json::to_string(cost)?)
        .where_eq("request_key", key)
        .execute(db)
        .await?;
    db.upsert("session_usage_projection")
        .unique(&["projection_id"])
        .value("projection_id", DatabaseValue::Int32(1))
        .value("summary_json", serde_json::to_string(&summary)?)
        .execute(db)
        .await?;
    Ok(())
}

async fn read_session_usage_summary(db: &dyn Database) -> SessionDbResult<SessionUsageSummary> {
    let row = db
        .select("session_usage_projection")
        .columns(&["summary_json"])
        .where_eq("projection_id", DatabaseValue::Int32(1))
        .execute_first(db)
        .await?;
    let Some(row) = row else {
        if db
            .select("session_usage_requests")
            .columns(&["request_key"])
            .limit(1)
            .execute_first(db)
            .await?
            .is_some()
        {
            return Err(SessionDbError::InvalidRow {
                column: "missing session_usage_projection for existing requests".to_owned(),
            });
        }
        return Ok(SessionUsageSummary::default());
    };
    serde_json::from_str(&required_string(&row, "summary_json")?).map_err(|_| {
        SessionDbError::InvalidRow {
            column: "session_usage_projection.summary_json".to_owned(),
        }
    })
}

async fn update_session_state(db: &dyn Database, event: &SessionEvent) -> SessionDbResult<()> {
    db.upsert("session_state")
        .value("session_id", event.session_id.to_string())
        .value("last_event_seq", seq_to_value(event.sequence))
        .value("updated_at_ms", seq_to_value(event_created_at_ms(event)))
        .execute(db)
        .await?;
    Ok(())
}

async fn insert_transcript_item(
    db: &dyn Database,
    event: &SessionEvent,
    role: &str,
    kind: &str,
    status: &str,
    content: Option<String>,
) -> SessionDbResult<()> {
    insert_transcript_item_with_range(
        db,
        event.sequence,
        event.sequence,
        event.sequence,
        event_created_at_ms(event),
        role,
        kind,
        status,
        content,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn insert_transcript_item_with_range(
    db: &dyn Database,
    transcript_seq: u64,
    event_seq_start: u64,
    event_seq_end: u64,
    created_at_ms: u64,
    role: &str,
    kind: &str,
    status: &str,
    content: Option<String>,
) -> SessionDbResult<()> {
    let mut statement = db
        .insert("transcript_items")
        .value("transcript_seq", seq_to_value(transcript_seq))
        .value("event_seq_start", seq_to_value(event_seq_start))
        .value("event_seq_end", seq_to_value(event_seq_end))
        .value("role", role)
        .value("kind", kind)
        .value("status", status)
        .value("created_at_ms", seq_to_value(created_at_ms));

    if let Some(content) = content {
        statement = statement.value("content", content);
    }

    statement.execute(db).await?;
    Ok(())
}

async fn finalize_tool_transcript_item(
    db: &dyn Database,
    tool_call_id: &str,
    event_sequence: u64,
    is_error: bool,
) -> SessionDbResult<()> {
    let row = db
        .select("tool_runs")
        .columns(&["event_seq_start"])
        .where_eq("tool_call_id", tool_call_id.to_owned())
        .execute_first(db)
        .await?;
    let Some(event_seq_start) = row
        .as_ref()
        .map(|row| required_i64(row, "event_seq_start").map(i64_to_u64))
        .transpose()?
    else {
        return Ok(());
    };
    db.update("transcript_items")
        .value("event_seq_end", seq_to_value(event_sequence))
        .value("kind", "result")
        .value("status", if is_error { "error" } else { "complete" })
        .where_eq("transcript_seq", seq_to_value(event_seq_start))
        .execute(db)
        .await?;
    Ok(())
}

const fn inspection_event_types(category: SessionInspectionCategory) -> &'static [&'static str] {
    match category {
        SessionInspectionCategory::FailedToolCalls => &[
            "tool_invocation_result_recorded",
            "tool_invocation_lifecycle",
        ],
        SessionInspectionCategory::Permissions => &["permission_requested", "permission_resolved"],
        SessionInspectionCategory::SelectionChanges => &[
            "model_changed",
            "reasoning_changed",
            "agent_changed",
            "working_directory_changed",
        ],
        SessionInspectionCategory::RuntimeWork => &[
            "runtime_work_started",
            "runtime_work_cancel_requested",
            "runtime_work_finished",
            "runtime_work_progress",
        ],
        SessionInspectionCategory::Compactions => {
            &["context_compacted", "provider_context_compacted"]
        }
        SessionInspectionCategory::TerminalOutcomes => &[
            "model_turn_finished",
            "tool_invocation_result_recorded",
            "tool_invocation_lifecycle",
            "runtime_work_finished",
        ],
    }
}

fn inspection_event_matches(category: SessionInspectionCategory, kind: &SessionEventKind) -> bool {
    match category {
        SessionInspectionCategory::FailedToolCalls => {
            matches!(
                kind,
                SessionEventKind::ToolInvocationResultRecorded { record } if record.is_error
            ) || matches!(
                kind,
                SessionEventKind::ToolInvocationLifecycle { event }
                    if event.stage == bcode_session_models::ToolInvocationLifecycleStage::Failed
            )
        }
        SessionInspectionCategory::Permissions => matches!(
            kind,
            SessionEventKind::PermissionRequested { .. }
                | SessionEventKind::PermissionResolved { .. }
        ),
        SessionInspectionCategory::SelectionChanges => matches!(
            kind,
            SessionEventKind::ModelChanged { .. }
                | SessionEventKind::ReasoningChanged { .. }
                | SessionEventKind::AgentChanged { .. }
                | SessionEventKind::WorkingDirectoryChanged { .. }
        ),
        SessionInspectionCategory::RuntimeWork => matches!(
            kind,
            SessionEventKind::RuntimeWorkStarted { .. }
                | SessionEventKind::RuntimeWorkCancelRequested { .. }
                | SessionEventKind::RuntimeWorkFinished { .. }
                | SessionEventKind::RuntimeWorkProgress { .. }
        ),
        SessionInspectionCategory::Compactions => matches!(
            kind,
            SessionEventKind::ContextCompacted { .. }
                | SessionEventKind::ProviderContextCompacted { .. }
        ),
        SessionInspectionCategory::TerminalOutcomes => {
            matches!(
                kind,
                SessionEventKind::ModelTurnFinished { .. }
                    | SessionEventKind::ToolInvocationResultRecorded { .. }
                    | SessionEventKind::RuntimeWorkFinished { .. }
            ) || matches!(
                kind,
                SessionEventKind::ToolInvocationLifecycle { event }
                    if matches!(
                        event.stage,
                        bcode_session_models::ToolInvocationLifecycleStage::Completed
                            | bcode_session_models::ToolInvocationLifecycleStage::Cancelled
                            | bcode_session_models::ToolInvocationLifecycleStage::Failed
                    )
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db_projection::ProjectionCheckpointState;
    use bcode_session_models::{
        CURRENT_SESSION_EVENT_SCHEMA_VERSION, ClientId, RequestContextObservation,
        RequestContextTokenCount,
    };
    use sha2::Digest;
    use std::collections::BTreeSet;
    use std::time::Duration;

    fn session_storage_files(root: &Path, session_id: SessionId) -> BTreeMap<String, Vec<u8>> {
        let session_dir = root.join(session_id.to_string());
        std::fs::read_dir(session_dir)
            .expect("session directory")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                let bytes = std::fs::read(entry.path()).expect("read session storage file");
                (name, bytes)
            })
            .collect()
    }

    #[tokio::test]
    async fn summary_latest_locators_preserve_agent_precedence_and_decode_errors() {
        let root = tempfile::tempdir().expect("temporary root");
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, root.path())
            .await
            .expect("current DB");
        assert_eq!(
            db.latest_agent_selection().await.expect("empty agent"),
            None
        );
        assert!(
            db.latest_context_compaction_event()
                .await
                .expect("empty marker")
                .is_none()
        );
        for sequence in [7, 2] {
            insert_event(
                db.database(),
                &event(
                    id,
                    sequence,
                    SessionEventKind::AgentChanged {
                        agent_id: format!("agent-{sequence}"),
                    },
                ),
                None,
            )
            .await
            .expect("agent row");
        }
        assert_eq!(
            db.latest_agent_selection()
                .await
                .expect("newest agent")
                .as_deref(),
            Some("agent-7")
        );
        let mut admission = bcode_session_models::TurnAdmissionMetadata::default();
        admission.execution.agent_profile = Some("admitted-agent".into());
        insert_event(
            db.database(),
            &event(
                id,
                9,
                SessionEventKind::UserMessage {
                    client_id: ClientId::new(),
                    text: "prompt".into(),
                    admission,
                },
            ),
            None,
        )
        .await
        .expect("admitted message");
        assert_eq!(
            db.latest_agent_selection()
                .await
                .expect("admission wins")
                .as_deref(),
            Some("admitted-agent")
        );
        insert_event(
            db.database(),
            &event(
                id,
                10,
                SessionEventKind::UserMessage {
                    client_id: ClientId::new(),
                    text: "prompt".into(),
                    admission: bcode_session_models::TurnAdmissionMetadata::default(),
                },
            ),
            None,
        )
        .await
        .expect("message without agent");
        assert_eq!(
            db.latest_agent_selection()
                .await
                .expect("legacy fallback")
                .as_deref(),
            Some("agent-7")
        );
        db.database()
            .update("events")
            .value("payload", "malformed current payload")
            .where_eq("event_seq", 10_i64)
            .execute(db.database())
            .await
            .expect("damage latest");
        assert!(db.latest_agent_selection().await.is_err());
    }

    #[tokio::test]
    async fn summary_compaction_locator_preserves_boundaries_and_rejects_damage() {
        let root = tempfile::tempdir().expect("temporary root");
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, root.path())
            .await
            .expect("current DB");
        for (sequence, boundary) in [(8, 7), (3, 2)] {
            insert_event(
                db.database(),
                &event(
                    id,
                    sequence,
                    SessionEventKind::ContextCompacted {
                        summary: "summary".into(),
                        compacted_through_sequence: boundary,
                    },
                ),
                None,
            )
            .await
            .expect("compaction row");
        }
        assert_eq!(
            db.latest_context_compaction_sequence()
                .await
                .expect("newest boundary"),
            Some(7)
        );
        insert_event(
            db.database(),
            &event(
                id,
                9,
                SessionEventKind::ContextCompacted {
                    summary: "invalid boundary".into(),
                    compacted_through_sequence: 10,
                },
            ),
            None,
        )
        .await
        .expect("invalid marker fixture");
        assert!(matches!(
            db.latest_context_compaction_event().await,
            Err(SessionDbError::InvalidCompactionMarker { .. })
        ));
        db.database()
            .delete("events")
            .execute(db.database())
            .await
            .expect("clear fixture");
        db.database()
            .insert("events")
            .value("event_seq", -1_i64)
            .value("event_type", "agent_changed")
            .value(
                "schema_version",
                i64::from(bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION),
            )
            .value("payload", "negative locator fixture")
            .execute(db.database())
            .await
            .expect("negative fixture");
        assert!(matches!(db.latest_agent_selection().await,
            Err(SessionDbError::InvalidRow { column }) if column == "event_seq"));
    }

    #[tokio::test]
    async fn canonical_tail_extremum_handles_empty_unordered_and_invalid_sequences() {
        let root = tempfile::tempdir().expect("temporary root");
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, root.path())
            .await
            .expect("current DB");
        assert_eq!(
            last_sequence(db.database()).await.expect("empty tail"),
            None
        );
        // Exercise the canonical-row reader directly, not append admission: physical
        // insertion order must not determine the maximum retained sequence.
        for sequence in [7, 2, 5] {
            let retained = event(
                id,
                sequence,
                SessionEventKind::SessionCreated {
                    origin: None,
                    name: None,
                    working_directory: root.path().to_path_buf(),
                },
            );
            insert_event(db.database(), &retained, None)
                .await
                .expect("canonical row");
            assert_eq!(
                last_sequence(db.database()).await.expect("newest tail"),
                Some(7)
            );
        }
        let retained = event(
            id,
            i64::MAX.cast_unsigned(),
            SessionEventKind::SessionCreated {
                origin: None,
                name: None,
                working_directory: root.path().to_path_buf(),
            },
        );
        insert_event(db.database(), &retained, None)
            .await
            .expect("scalar boundary");
        assert_eq!(
            last_sequence(db.database()).await.expect("bounded scalar"),
            Some(i64::MAX.cast_unsigned())
        );
        db.database()
            .delete("events")
            .execute(db.database())
            .await
            .expect("clear fixture");
        db.database()
            .insert("events")
            .value("event_seq", -1_i64)
            .value("event_type", "session_created")
            .value(
                "schema_version",
                i64::from(bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION),
            )
            .value("payload", "invalid sequence fixture")
            .execute(db.database())
            .await
            .expect("negative fixture");
        assert!(matches!(last_sequence(db.database()).await,
            Err(SessionDbError::InvalidRow { column }) if column == "event_seq"));
    }

    #[tokio::test]
    async fn epoch_eleven_upgrade_preserves_user_receipt_and_empty_submission_projection() {
        let root = tempfile::tempdir().unwrap();
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, root.path())
            .await
            .unwrap();
        let created = event(
            id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: None,
                working_directory: root.path().to_path_buf(),
            },
        );
        db.append_event(&created).await.unwrap();
        let admission = bcode_session_models::TurnAdmissionMetadata {
            origin: Some(bcode_session_models::TurnOrigin {
                producer: "test".into(),
                correlation_id: None,
                display_label: None,
            }),
            idempotency_key: Some("old".into()),
            ..Default::default()
        };
        let prompt = event(
            id,
            1,
            SessionEventKind::UserMessage {
                client_id: ClientId::new(),
                text: "old prompt".into(),
                admission,
            },
        );
        db.append_event(&prompt).await.unwrap();
        let receipt = db.turn_receipt("test", "old").await.unwrap();
        assert!(matches!(
            db.storage_compatibility().await.unwrap(),
            SessionStorageCompatibility::Current { .. }
        ));
        // Reproduce the released epoch-11 shape, before submissions and parent relationships.
        remove_milestone_projection_fixture(&db).await;
        remove_parent_relationship_fixture(&db).await;
        db.database()
            .delete(SESSION_MIGRATIONS_TABLE)
            .where_in(
                "id",
                vec![
                    "043_submissions_table",
                    "044_submissions_pending_index",
                    "045_submissions_target_index",
                    "046_session_state_parent_column",
                    "047_session_children",
                    "048_session_children_checkpoint",
                    "049_session_children_pending_index",
                ],
            )
            .execute(db.database())
            .await
            .unwrap();
        let facts = db.storage_compatibility_facts().await.unwrap();
        assert!(matches!(
            bcode_session_migration_target::classify_storage_facts(&facts).unwrap(),
            bcode_session_migration_target::StorageCompatibility::MigrationRequired { .. }
        ));
        db.database()
            .update("session_storage_contract")
            .value("writer_epoch", 11)
            .execute(db.database())
            .await
            .unwrap();
        drop(db);
        let maintenance = crate::lease::acquire_session_maintenance_guard(root.path(), id).unwrap();
        let write =
            crate::lease::acquire_maintenance_session_write_lock(&maintenance, root.path(), id)
                .unwrap();
        let migrated = SessionDb::migrate_turso_in_root(id, root.path(), &maintenance, &write)
            .await
            .unwrap();
        assert_eq!(migrated.turn_receipt("test", "old").await.unwrap(), receipt);
        assert_eq!(
            migrated.pending_submissions(None, 256).await.unwrap(),
            [] as [bcode_session_models::SubmissionRecord; 0]
        );
        assert_eq!(migrated.model_context_events().await.unwrap(), vec![prompt]);
        assert_eq!(
            migrated
                .materialized_projection_checkpoint(MaterializedProjection::Submissions)
                .await
                .unwrap(),
            Some(1)
        );
    }

    #[tokio::test]
    async fn catalog_pages_are_bounded_and_visit_equal_timestamp_rows_once() {
        let root = tempfile::tempdir().unwrap();
        let catalog = GlobalSessionDb::initialize_turso_in_root(root.path())
            .await
            .unwrap();
        let mut expected = BTreeSet::new();
        for _ in 0..259 {
            let id = SessionId::new();
            expected.insert(id);
            catalog
                .database()
                .insert("sessions")
                .value("session_id", id.to_string())
                .value("db_path", "unused")
                .value("title", "catalog only")
                .value("working_directory", "/project")
                .value("created_at_ms", 1_i64)
                .value("updated_at_ms", 1_i64)
                .value("state", "active")
                .value("projection_status", "fresh")
                .execute(catalog.database())
                .await
                .unwrap();
        }
        assert_eq!(
            catalog.list_sessions_page(None, 0).await.unwrap(),
            [] as [bcode_session_models::SessionSummary; 0]
        );
        let first = catalog.list_sessions_page(None, usize::MAX).await.unwrap();
        assert_eq!(first.len(), 256);
        let mut after = None;
        let mut seen = BTreeSet::new();
        loop {
            let page = catalog.list_sessions_page(after, 17).await.unwrap();
            assert!(page.len() <= 17);
            if page.is_empty() {
                break;
            }
            for row in &page {
                assert!(seen.insert(row.id));
            }
            after = page.last().map(|row| row.id);
        }
        assert_eq!(seen, expected);
        catalog.close().await.unwrap();
    }

    #[tokio::test]
    async fn global_catalog_close_reaches_abstract_terminal_state() {
        let root = tempfile::tempdir().expect("temp root");
        let catalog = GlobalSessionDb::initialize_turso_in_root(root.path())
            .await
            .expect("catalog initializes");
        assert!(!catalog.is_closed().await.expect("open probe"));
        catalog.clone().close().await.expect("catalog closes");
        assert!(catalog.is_closed().await.expect("closed probe"));
    }

    async fn insert_raw_history_event_with_schema(
        db: &SessionDb,
        session_id: SessionId,
        sequence: u64,
        event_type: &str,
        schema_version: u16,
        kind: serde_json::Value,
    ) {
        db.database()
            .insert("events")
            .value("event_seq", seq_to_value(sequence))
            .value("event_type", event_type)
            .value(
                "schema_version",
                DatabaseValue::Int32(i32::from(schema_version)),
            )
            .value("created_at_ms", seq_to_value(sequence))
            .value(
                "payload",
                serde_json::json!({
                    "schema_version": schema_version,
                    "sequence": sequence,
                    "session_id": session_id,
                    "kind": kind,
                })
                .to_string(),
            )
            .execute(db.database())
            .await
            .expect("insert raw history event");
    }

    async fn insert_raw_history_event(
        db: &SessionDb,
        session_id: SessionId,
        sequence: u64,
        event_type: &str,
        kind: serde_json::Value,
    ) {
        insert_raw_history_event_with_schema(
            db,
            session_id,
            sequence,
            event_type,
            CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            kind,
        )
        .await;
    }

    async fn reindex_model_context_for_test(
        db: &SessionDb,
        root: &Path,
        session_id: SessionId,
    ) -> usize {
        let maintenance = crate::lease::acquire_session_maintenance_guard(root, session_id)
            .expect("maintenance guard");
        let write =
            crate::lease::acquire_maintenance_session_write_lock(&maintenance, root, session_id)
                .expect("write guard");
        db.reindex_model_context(&maintenance, &write)
            .await
            .expect("explicit reindex")
    }

    fn request_context_event(session_id: SessionId, sequence: u64) -> SessionEvent {
        event(
            session_id,
            sequence,
            SessionEventKind::RequestContextObserved {
                observation: RequestContextObservation {
                    request: bcode_session_models::ModelRequestIdentity {
                        provider_plugin_id: "provider".to_string(),
                        requested_model_id: Some("alias".to_string()),
                        effective_model_id: "model".to_string(),
                        request_id: format!("request-{sequence}"),
                        model_turn_id: format!("turn-{sequence}"),
                        round: 0,
                        request_fingerprint: format!("fingerprint-{sequence}"),
                        effective_auth_profile: None,
                        context_format_version: None,
                        compatibility_key: None,
                        context_epoch: 0,
                    },
                    context_through_sequence: sequence.saturating_sub(1),
                    context_tokens: RequestContextTokenCount::Estimated(sequence),
                    local_estimate: bcode_session_models::LocalContextEstimate {
                        tokens: sequence,
                        algorithm_version: 1,
                    },
                },
            },
        )
    }

    fn session_created(working_directory: &std::path::Path) -> SessionEventKind {
        SessionEventKind::SessionCreated {
            name: None,
            working_directory: working_directory.into(),
            origin: None,
        }
    }

    fn event(session_id: SessionId, sequence: u64, kind: SessionEventKind) -> SessionEvent {
        SessionEvent {
            schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence,
            timestamp_ms: 1,
            session_id,
            provenance: None,
            kind,
        }
    }

    fn complete_checkpoint_snapshot(expected: u64) -> BTreeMap<String, ProjectionCheckpointState> {
        MaterializedProjection::all()
            .iter()
            .map(|projection| {
                (
                    projection.as_str().to_owned(),
                    ProjectionCheckpointState {
                        version: u64::from(projection.schema_version()),
                        checkpoint: expected,
                    },
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn first_unknown_event_envelope_is_bounded_and_fails_closed_for_future_schema() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open db");
        insert_raw_history_event_with_schema(
            &db,
            session_id,
            0,
            "future_event_kind",
            CURRENT_SESSION_EVENT_SCHEMA_VERSION + 1,
            serde_json::json!({"future_event_kind": {}}),
        )
        .await;

        assert_eq!(
            db.first_unknown_event_envelope()
                .await
                .expect("bounded classification"),
            Some((
                CURRENT_SESSION_EVENT_SCHEMA_VERSION + 1,
                "future_event_kind".to_owned()
            ))
        );
    }

    #[tokio::test]
    async fn first_non_current_event_schema_uses_bounded_scalar_detection() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session DB");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: None,
                working_directory: std::path::PathBuf::from("."),
            },
        ))
        .await
        .expect("append current event");
        assert_eq!(
            db.first_non_current_event_schema()
                .await
                .expect("schema query"),
            None
        );
        db.database()
            .update("events")
            .value("schema_version", DatabaseValue::Int64(40))
            .execute(db.database())
            .await
            .expect("install historical schema marker");
        assert_eq!(
            db.first_non_current_event_schema()
                .await
                .expect("schema query"),
            Some(40)
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn current_migration_target_implementation_exercises_every_operation() {
        use bcode_session_migration_target::MigrationTarget as _;

        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session DB");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: Some("target API".to_owned()),
                working_directory: temp_dir.path().to_path_buf(),
            },
        ))
        .await
        .expect("append event");
        db.database()
            .delete("session_migration_receipts")
            .execute(db.database())
            .await
            .expect("clear receipts");
        let metrics = MetricsRegistry::in_memory();
        let mut target = SessionMigrationTarget::new(db.database(), &metrics);
        target
            .materialize_current_schema()
            .await
            .expect("materialize schema");
        let mut rows = target.canonical_page(0, 1).await.expect("canonical page");
        assert_eq!(rows.len(), 1);
        let row = rows.pop().expect("canonical row");
        target
            .replace_canonical_row(row)
            .await
            .expect("replace canonical row");
        let current_event = event(
            session_id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: Some("target API".to_owned()),
                working_directory: temp_dir.path().to_path_buf(),
            },
        );
        target
            .ingest_projectors(&current_event)
            .await
            .expect("ingest projectors");
        target
            .write_authoritative_state(0, None)
            .await
            .expect("write authoritative state");
        target
            .finalize_projectors(Some(0))
            .await
            .expect("finalize projectors");
        let validation = target
            .validate_strict_current()
            .await
            .expect("strict validation facts");
        validate_strict_target_facts(&validation).expect("strict current target");
        let operation_id = bcode_session_models::SessionOpenOperationId::new();
        target
            .persist_migration_receipt(&bcode_session_migration_target::MigrationReceipt {
                operation_id: operation_id.to_string(),
                session_id,
                source_writer_epoch: 4,
                target_writer_epoch: CURRENT_SESSION_STORAGE_WRITER_EPOCH,
                migration_step_ids: vec!["fixture-step".to_owned()],
                source_event_count: 1,
                source_event_tail: Some(0),
                source_payload_digest_sha256: "source".to_owned(),
                target_event_count: 1,
                target_event_tail: Some(0),
                target_payload_digest_sha256: "target".to_owned(),
                converted_events: BTreeMap::new(),
                retired_known_events: BTreeMap::new(),
                completed_at_ms: 1,
            })
            .await
            .expect("persist receipt");
        target
            .finalize_writer_contract()
            .await
            .expect("finalize writer");
        let receipt = db
            .database()
            .select("session_migration_receipts")
            .columns(&["operation_id"])
            .where_eq("operation_id", operation_id.to_string())
            .execute_first(db.database())
            .await
            .expect("receipt query");
        assert!(receipt.is_some());
        db.validate_write_readiness()
            .await
            .expect("target remains writable");
    }

    #[test]
    fn current_migration_target_capability_surface_is_complete_and_policy_free() {
        use bcode_session_migration_target::CurrentMigrationTargetCapability as Capability;

        assert_eq!(
            bcode_session_migration_target::current_migration_target_capabilities(),
            BTreeSet::from([
                Capability::MaterializeCurrentSchema,
                Capability::ReadBoundedCanonicalPage,
                Capability::ReplaceCanonicalRow,
                Capability::WriteAuthoritativeState,
                Capability::IngestProjectors,
                Capability::FinalizeProjectors,
                Capability::ValidateStrictCurrent,
                Capability::PersistMigrationReceipt,
                Capability::FinalizeWriterContract,
            ])
        );
    }

    #[tokio::test]
    async fn storage_compatibility_rejects_future_writer_epoch() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        let future = u64::from(CURRENT_SESSION_STORAGE_WRITER_EPOCH).saturating_add(1);
        db.database()
            .update("session_storage_contract")
            .value(
                "writer_epoch",
                DatabaseValue::Int64(i64::try_from(future).expect("future epoch fits")),
            )
            .where_eq("contract_id", SESSION_STORAGE_CONTRACT_ID)
            .execute(db.database())
            .await
            .expect("set future writer epoch");

        assert!(matches!(
            db.storage_compatibility().await,
            Err(SessionDbError::WriterIncompatible {
                actual: Some(actual),
                expected
            }) if actual == future
                && expected == u64::from(CURRENT_SESSION_STORAGE_WRITER_EPOCH)
        ));
    }

    #[tokio::test]
    async fn storage_compatibility_rejects_contract_missing_from_completed_history() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        switchy::database::schema::drop_table("session_storage_contract")
            .execute(db.database())
            .await
            .expect("drop contract table");

        assert!(matches!(
            db.storage_compatibility().await,
            Err(SessionDbError::MigrationHistoryIncompatible { .. })
        ));
    }

    #[tokio::test]
    async fn storage_compatibility_classifies_clean_legacy_prefix() {
        // A legacy store is one whose ledger stops exactly before the storage-contract migration.
        // Derive that suffix from the current schema so this test tracks new migrations instead
        // of maintaining a hand-typed list that silently goes stale.
        const FIRST_CONTRACT_MIGRATION: &str = "026_session_storage_contract_table";
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        let post_legacy_migration_ids = session_migrations()
            .migrations()
            .await
            .expect("current session migrations")
            .into_iter()
            .map(|migration| migration.id().to_owned())
            .skip_while(|id| id != FIRST_CONTRACT_MIGRATION)
            .map(DatabaseValue::String)
            .collect::<Vec<_>>();
        assert!(
            post_legacy_migration_ids.len() > 1,
            "the contract migration must exist and be followed by later migrations"
        );
        db.database()
            .delete(SESSION_MIGRATIONS_TABLE)
            .where_in("id", post_legacy_migration_ids)
            .execute(db.database())
            .await
            .expect("remove contract migrations");
        switchy::database::schema::drop_table("session_storage_contract")
            .execute(db.database())
            .await
            .expect("drop contract table");

        assert_eq!(
            db.storage_compatibility().await.expect("compatibility"),
            SessionStorageCompatibility::KnownLegacy {
                writer_epoch: u64::from(LEGACY_SESSION_STORAGE_WRITER_EPOCH),
            }
        );
    }

    #[test]
    fn complete_checkpoint_snapshot_at_expected_tail_passes() {
        validate_projection_checkpoint_snapshot(&complete_checkpoint_snapshot(7), 7)
            .expect("complete checkpoint snapshot");
    }

    #[test]
    fn missing_checkpoint_snapshot_row_is_stale() {
        let mut snapshot = complete_checkpoint_snapshot(7);
        snapshot.remove(MaterializedProjection::ToolRuns.as_str());
        assert!(matches!(
            validate_projection_checkpoint_snapshot(&snapshot, 7),
            Err(SessionDbError::ProjectionStale {
                projection: "tool_runs",
                checkpoint: None,
                expected: 7
            })
        ));
    }

    #[test]
    fn incompatible_checkpoint_snapshot_version_is_rejected() {
        let mut snapshot = complete_checkpoint_snapshot(7);
        let state = snapshot
            .get_mut(MaterializedProjection::ToolRuns.as_str())
            .expect("tool runs checkpoint");
        state.version = 3;
        state.checkpoint = 6;
        assert!(matches!(
            validate_projection_checkpoint_snapshot(&snapshot, 7),
            Err(SessionDbError::ProjectionIncompatible {
                projection: "tool_runs",
                actual: 3,
                expected: 2
            })
        ));
    }

    #[test]
    fn stale_checkpoint_snapshot_row_is_rejected() {
        let mut snapshot = complete_checkpoint_snapshot(7);
        snapshot
            .get_mut(MaterializedProjection::ToolRuns.as_str())
            .expect("tool runs checkpoint")
            .checkpoint = 6;
        assert!(matches!(
            validate_projection_checkpoint_snapshot(&snapshot, 7),
            Err(SessionDbError::ProjectionStale {
                projection: "tool_runs",
                checkpoint: Some(6),
                expected: 7
            })
        ));
    }

    fn local_marker(session_id: SessionId, sequence: u64, boundary: u64) -> SessionEvent {
        event(
            session_id,
            sequence,
            SessionEventKind::ContextCompacted {
                summary: format!("local-{sequence}"),
                compacted_through_sequence: boundary,
            },
        )
    }

    fn provider_marker(session_id: SessionId, sequence: u64, boundary: u64) -> SessionEvent {
        event(
            session_id,
            sequence,
            SessionEventKind::ProviderContextCompacted {
                snapshot: bcode_session_models::ProviderContextSnapshot {
                    format_version: 1,
                    request_fingerprint: None,
                    request_id: None,
                    provider_plugin_id: "provider".to_string(),
                    model_id: "model".to_string(),
                    compatibility_key: "surface".to_string(),
                    auth_profile: None,
                    origin: bcode_session_models::ProviderContextSnapshotOrigin::Explicit,
                    messages_json: "[]".to_string(),
                    portable_summary: format!("provider-{sequence}"),
                },
                compacted_through_sequence: boundary,
            },
        )
    }

    fn message(session_id: SessionId, sequence: u64, text: &str) -> SessionEvent {
        event(
            session_id,
            sequence,
            SessionEventKind::AssistantMessage {
                text: text.to_string(),
            },
        )
    }

    fn assert_marker_transition(first: SessionEvent, second: SessionEvent) {
        let session_id = first.session_id;
        let events = canonical_model_context_from_events(vec![
            message(session_id, 1, "old"),
            first,
            message(session_id, 4, "retained-before-marker"),
            second,
            message(session_id, 7, "retained-after-marker"),
        ]);
        assert_eq!(
            events
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>(),
            vec![6, 4, 7]
        );
    }

    #[test]
    fn local_to_local_uses_newest_marker_boundary() {
        let id = SessionId::new();
        assert_marker_transition(local_marker(id, 3, 1), local_marker(id, 6, 2));
    }

    #[test]
    fn local_to_provider_uses_newest_marker_boundary() {
        let id = SessionId::new();
        assert_marker_transition(local_marker(id, 3, 1), provider_marker(id, 6, 2));
    }

    #[test]
    fn provider_to_local_uses_newest_marker_boundary() {
        let id = SessionId::new();
        assert_marker_transition(provider_marker(id, 3, 1), local_marker(id, 6, 2));
    }

    #[test]
    fn provider_to_provider_uses_newest_marker_boundary() {
        let id = SessionId::new();
        assert_marker_transition(provider_marker(id, 3, 1), provider_marker(id, 6, 2));
    }

    #[test]
    fn retained_event_before_marker_sequence_survives_boundary() {
        let id = SessionId::new();
        let events = canonical_model_context_from_events(vec![
            message(id, 4, "retained"),
            local_marker(id, 10, 2),
        ]);
        assert_eq!(
            events
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>(),
            vec![10, 4]
        );
    }

    #[test]
    fn retained_event_after_marker_insertion_survives_boundary() {
        let id = SessionId::new();
        let events = canonical_model_context_from_events(vec![
            local_marker(id, 3, 2),
            message(id, 4, "after"),
        ]);
        assert_eq!(
            events
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>(),
            vec![3, 4]
        );
    }

    #[test]
    fn older_markers_are_excluded_from_canonical_context() {
        let id = SessionId::new();
        let events = canonical_model_context_from_events(vec![
            local_marker(id, 3, 1),
            provider_marker(id, 5, 2),
            local_marker(id, 7, 4),
        ]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].sequence, 7);
    }

    #[tokio::test]
    async fn db_projection_matches_in_memory_boundary_projection() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, temp_dir.path())
            .await
            .expect("db");
        let source = vec![
            message(id, 0, "old"),
            local_marker(id, 1, 0),
            message(id, 2, "retained"),
            provider_marker(id, 3, 1),
            message(id, 4, "after"),
        ];
        for item in &source {
            db.append_event(item).await.expect("append");
        }
        assert_eq!(
            db.model_context_events().await.expect("db context"),
            canonical_model_context_from_events(source)
        );
    }

    #[tokio::test]
    async fn observed_session_open_records_initialization_and_migrations() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let metrics = MetricsRegistry::in_memory();
        let session_id = SessionId::new();
        let db =
            SessionDb::open_turso_in_root_observed(session_id, temp_dir.path(), metrics.clone())
                .await
                .expect("observed session database should open");
        drop(db);

        let report = metrics.report();
        assert!(
            report
                .snapshot
                .counters
                .get("database.operation.total")
                .is_some_and(|count| *count > 1)
        );
        assert!(
            report.descriptors["database.operation.total"]
                .label_keys
                .contains(&"database_role".to_owned())
        );
    }

    #[tokio::test]
    async fn structural_identity_and_sequence_gap_fixtures_fail_closed() {
        let identity_root = tempfile::tempdir().expect("identity temp dir");
        let identity_session = SessionId::new();
        let identity_db = SessionDb::open_turso_in_root(identity_session, identity_root.path())
            .await
            .expect("open identity DB");
        let identity_payload =
            include_str!("../fixtures/migrations/mismatched-session-id-v39.json");
        identity_db
            .database()
            .insert("events")
            .value("event_seq", seq_to_value(0))
            .value("event_type", "assistant_message")
            .value("schema_version", DatabaseValue::Int32(38))
            .value("created_at_ms", seq_to_value(0))
            .value("payload", identity_payload)
            .execute(identity_db.database())
            .await
            .expect("insert identity fixture");
        assert!(matches!(
            identity_db.all_events().await,
            Err(SessionDbError::PersistedEvent(
                PersistedSessionEventError::UnsupportedSchemaVersion { actual: 39, .. }
            ))
        ));

        let gap_root = tempfile::tempdir().expect("gap temp dir");
        let fixture_session: SessionId = "00000000-0000-0000-0000-000000000001"
            .parse()
            .expect("fixture session id");
        let gap_db = SessionDb::open_turso_in_root(fixture_session, gap_root.path())
            .await
            .expect("open gap DB");
        for payload in include_str!("../fixtures/migrations/sequence-gap-v39.jsonl").lines() {
            let value: serde_json::Value = serde_json::from_str(payload).expect("gap fixture JSON");
            let sequence = value["sequence"].as_u64().expect("fixture sequence");
            let event_type = value["kind"]
                .as_object()
                .and_then(|kind| kind.keys().next())
                .expect("fixture event kind")
                .clone();
            gap_db
                .database()
                .insert("events")
                .value("event_seq", seq_to_value(sequence))
                .value("event_type", event_type)
                .value("schema_version", DatabaseValue::Int32(38))
                .value("created_at_ms", seq_to_value(sequence))
                .value("payload", payload)
                .execute(gap_db.database())
                .await
                .expect("insert gap fixture");
        }
        let maintenance =
            crate::lease::acquire_session_maintenance_guard(gap_root.path(), fixture_session)
                .expect("maintenance guard");
        let write = crate::lease::acquire_maintenance_session_write_lock(
            &maintenance,
            gap_root.path(),
            fixture_session,
        )
        .expect("write guard");
        assert!(matches!(
            gap_db
                .reindex_model_context(&maintenance, &write)
                .await
                .expect_err("non-current history must fail closed"),
            SessionDbError::PersistedEvent(PersistedSessionEventError::UnsupportedSchemaVersion {
                actual: 39,
                ..
            })
        ));
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn epoch_three_unknown_history_fails_writable_migration_atomically() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: Some("opaque migration".to_owned()),
                working_directory: temp_dir.path().to_path_buf(),
            },
        ))
        .await
        .expect("append session created");
        insert_raw_history_event(
            &db,
            session_id,
            1,
            "future_event_kind",
            serde_json::json!({ "future_event_kind": { "value": true } }),
        )
        .await;
        db.database()
            .update("session_storage_contract")
            .value(
                "writer_epoch",
                DatabaseValue::Int64(i64::from(PREVIOUS_SESSION_STORAGE_WRITER_EPOCH)),
            )
            .where_eq(
                "contract_id",
                DatabaseValue::Int32(SESSION_STORAGE_CONTRACT_ID),
            )
            .execute(db.database())
            .await
            .expect("mark epoch three");
        db.database()
            .delete(SESSION_MIGRATIONS_TABLE)
            .where_in(
                "id",
                vec![
                    DatabaseValue::String("028_session_compatibility_state".to_owned()),
                    DatabaseValue::String("029_session_compatibility_issues".to_owned()),
                ],
            )
            .execute(db.database())
            .await
            .expect("remove epoch four migrations");
        drop(db);

        let maintenance =
            crate::lease::acquire_session_maintenance_guard(temp_dir.path(), session_id)
                .expect("maintenance guard");
        let write = crate::lease::acquire_maintenance_session_write_lock(
            &maintenance,
            temp_dir.path(),
            session_id,
        )
        .expect("write guard");
        let error =
            SessionDb::migrate_turso_in_root(session_id, temp_dir.path(), &maintenance, &write)
                .await
                .expect_err("unknown history must fail writable migration");
        assert!(matches!(
            error,
            SessionDbError::MigrationHistoryIncompatible { .. }
        ));
        drop(write);
        drop(maintenance);

        let unchanged = SessionDb::open_existing_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("source store should remain openable after rollback");
        assert_eq!(
            unchanged
                .storage_writer_epoch()
                .await
                .expect("writer epoch"),
            u64::from(PREVIOUS_SESSION_STORAGE_WRITER_EPOCH)
        );
        assert_eq!(
            unchanged.last_event_sequence().await.expect("tail"),
            Some(1)
        );
        drop(unchanged);

        let retry_db = SessionDb::open_existing_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("source store should reopen for retry");
        retry_db
            .database()
            .delete("events")
            .where_eq("event_seq", seq_to_value(1))
            .execute(retry_db.database())
            .await
            .expect("remove unsupported fixture event before retry");
        drop(retry_db);
        let retry_maintenance =
            crate::lease::acquire_session_maintenance_guard(temp_dir.path(), session_id)
                .expect("retry maintenance guard");
        let retry_write = crate::lease::acquire_maintenance_session_write_lock(
            &retry_maintenance,
            temp_dir.path(),
            session_id,
        )
        .expect("retry write guard");
        let retried = SessionDb::migrate_turso_in_root(
            session_id,
            temp_dir.path(),
            &retry_maintenance,
            &retry_write,
        )
        .await
        .expect("retry after pre-commit rollback should succeed");
        assert_eq!(
            retried.storage_writer_epoch().await.expect("writer epoch"),
            u64::from(CURRENT_SESSION_STORAGE_WRITER_EPOCH)
        );
        retried
            .validate_write_readiness()
            .await
            .expect("retried migration should be writable");
    }

    #[tokio::test]
    async fn normal_history_reads_reject_future_events_without_mutation() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");

        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: Some("test".to_string()),
                working_directory: temp_dir.path().to_path_buf(),
            },
        ))
        .await
        .expect("append valid event");

        insert_raw_history_event(
            &db,
            session_id,
            1,
            "future_event_kind",
            serde_json::json!({ "future_event_kind": { "value": true } }),
        )
        .await;
        insert_raw_history_event(
            &db,
            session_id,
            2,
            "tool_invocation_result_recorded",
            serde_json::json!({ "tool_invocation_result_recorded": { "record": { "model_output": "missing invocation id" } } }),
        )
        .await;
        insert_event(
            db.database(),
            &event(
                session_id,
                3,
                SessionEventKind::AssistantMessage {
                    text: "still readable".to_string(),
                },
            ),
            None,
        )
        .await
        .expect("insert second valid event");

        let history_error = db
            .all_events()
            .await
            .expect_err("structurally corrupt history must be reported");
        assert!(matches!(history_error, SessionDbError::PersistedEvent(_)));

        let page_error = db
            .history_page(SessionHistoryQuery {
                cursor: None,
                direction: SessionHistoryDirection::Forward,
                limit: 8,
            })
            .await
            .expect_err("structurally corrupt page must be reported");
        assert!(matches!(page_error, SessionDbError::PersistedEvent(_)));

        db.database()
            .delete("events")
            .where_eq("event_seq", seq_to_value(2))
            .execute(db.database())
            .await
            .expect("remove deliberately corrupt test row");

        assert!(matches!(
            db.all_events().await,
            Err(SessionDbError::PersistedEvent(
                PersistedSessionEventError::UnsupportedEventKind { .. }
            ))
        ));
        assert!(matches!(
            db.history_page(SessionHistoryQuery {
                cursor: None,
                direction: SessionHistoryDirection::Forward,
                limit: 8,
            })
            .await,
            Err(SessionDbError::PersistedEvent(
                PersistedSessionEventError::UnsupportedEventKind { .. }
            ))
        ));

        let raw_rows = db
            .database()
            .select("events")
            .columns(&["event_seq"])
            .sort("event_seq", SortDirection::Asc)
            .execute(db.database())
            .await
            .expect("raw rows should remain");
        assert_eq!(raw_rows.len(), 3);
    }

    mod permission_batch_tests {
        include!("permission_batch_tests.rs");
    }

    #[tokio::test]
    async fn append_event_batch_is_atomic_and_updates_projections() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        let events = vec![
            (
                event(
                    session_id,
                    0,
                    SessionEventKind::SessionCreated {
                        origin: None,
                        name: Some("batch".to_owned()),
                        working_directory: temp_dir.path().to_path_buf(),
                    },
                ),
                Some(10),
            ),
            (
                event(
                    session_id,
                    1,
                    SessionEventKind::UserMessage {
                        client_id: ClientId::new(),
                        text: "hello".to_owned(),
                        admission: bcode_session_models::TurnAdmissionMetadata::default(),
                    },
                ),
                Some(11),
            ),
            (
                event(
                    session_id,
                    2,
                    SessionEventKind::AssistantMessage {
                        text: "hi".to_owned(),
                    },
                ),
                Some(12),
            ),
        ];
        db.append_event_batch(&events).await.expect("batch append");
        assert_eq!(db.all_events().await.expect("history").len(), 3);
        assert_eq!(db.input_history().await.expect("input history").len(), 1);
        assert_eq!(
            db.materialized_projection_checkpoint(MaterializedProjection::Transcript)
                .await
                .expect("checkpoint"),
            Some(2)
        );

        let invalid = vec![
            (
                event(
                    session_id,
                    3,
                    SessionEventKind::AssistantMessage {
                        text: "rolled back".to_owned(),
                    },
                ),
                None,
            ),
            (
                event(
                    session_id,
                    5,
                    SessionEventKind::AssistantMessage {
                        text: "gap".to_owned(),
                    },
                ),
                None,
            ),
        ];
        assert!(db.append_event_batch(&invalid).await.is_err());
        assert_eq!(
            db.all_events().await.expect("history after rollback").len(),
            3
        );
    }

    #[tokio::test]
    async fn append_event_updates_input_history_and_transcript_projections() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");

        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: Some("test".to_string()),
                working_directory: temp_dir.path().to_path_buf(),
            },
        ))
        .await
        .expect("append session created");
        db.append_event(&event(
            session_id,
            1,
            SessionEventKind::UserMessage {
                client_id: ClientId::new(),
                text: "hello".to_string(),
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
            },
        ))
        .await
        .expect("append user message");
        db.append_event(&event(
            session_id,
            2,
            SessionEventKind::AssistantMessage {
                text: "hi there".to_string(),
            },
        ))
        .await
        .expect("append assistant message");

        let input_history = db.input_history().await.expect("input history");
        assert_eq!(
            input_history,
            vec![SessionInputHistoryEntry {
                sequence: 1,
                timestamp_ms: 1,
                text: "hello".to_string(),
            }]
        );

        let transcript = db
            .latest_transcript_items(10)
            .await
            .expect("transcript items");
        assert_eq!(transcript.len(), 2);
        assert_eq!(transcript[0].role, "user");
        assert_eq!(transcript[0].content.as_deref(), Some("hello"));
        assert_eq!(transcript[1].role, "assistant");
        assert_eq!(transcript[1].content.as_deref(), Some("hi there"));

        assert_eq!(
            db.materialized_projection_checkpoint(MaterializedProjection::InputHistory)
                .await
                .expect("input checkpoint"),
            Some(2)
        );
        assert_eq!(
            db.materialized_projection_checkpoint(MaterializedProjection::Transcript)
                .await
                .expect("transcript checkpoint"),
            Some(2)
        );
        for projection in MaterializedProjection::all() {
            assert_eq!(
                db.materialized_projection_checkpoint(*projection)
                    .await
                    .expect("materialized projection checkpoint"),
                Some(2),
                "projection {} should be checkpointed",
                projection.as_str()
            );
        }
        assert_eq!(
            db.projection_checkpoint("model_context")
                .await
                .expect("model context should not be checkpointed"),
            None
        );
    }

    #[tokio::test]
    async fn active_tool_runs_reflect_running_projection_rows() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");

        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::ToolCallRequested {
                tool_call_id: "tool-1".to_string(),
                producer_plugin_id: None,
                tool_name: "shell".to_string(),
                arguments_json: "{}".to_string(),
                working_directory: None,
            },
        ))
        .await
        .expect("append tool request");

        let active = db.active_tool_runs().await.expect("active tool runs");
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].tool_call_id, "tool-1");
        assert_eq!(active[0].tool_name.as_deref(), Some("shell"));
        assert_eq!(active[0].status, "running");

        db.append_event(&event(
            session_id,
            1,
            SessionEventKind::ToolInvocationResultRecorded {
                record: bcode_session_models::ToolInvocationResultRecord {
                    invocation_id: "tool-1".to_string(),
                    model_output: "done".to_string(),
                    is_error: false,
                    presentation: None,
                    result: None,
                    content: Vec::new(),
                },
            },
        ))
        .await
        .expect("append tool finish");

        assert_eq!(
            db.active_tool_runs().await.expect("active after finish"),
            [] as [crate::db::ToolRun; 0]
        );
        let completed = db
            .tool_runs_by_status("complete")
            .await
            .expect("complete tool runs");
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].event_seq_end, Some(1));
        assert_eq!(completed[0].is_error, Some(false));
    }

    #[tokio::test]
    async fn generic_result_record_finishes_bounded_tool_run_projection() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::ToolCallRequested {
                tool_call_id: "tool-1".to_owned(),
                producer_plugin_id: Some("example.plugin".to_owned()),
                tool_name: "example.tool".to_owned(),
                arguments_json: "{}".to_owned(),
                working_directory: None,
            },
        ))
        .await
        .expect("append generic tool request");
        db.append_event(&event(
            session_id,
            1,
            SessionEventKind::ToolInvocationResultRecorded {
                record: bcode_session_models::ToolInvocationResultRecord {
                    invocation_id: "tool-1".to_owned(),
                    model_output: "done".to_owned(),
                    is_error: false,
                    presentation: None,
                    result: None,
                    content: Vec::new(),
                },
            },
        ))
        .await
        .expect("append generic tool result");

        assert_eq!(
            db.active_tool_runs().await.expect("active tool runs"),
            [] as [crate::db::ToolRun; 0]
        );
        let completed = db
            .tool_runs_by_status("complete")
            .await
            .expect("completed tool runs");
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].event_seq_end, Some(1));
        let transcript = db
            .latest_transcript_items(10)
            .await
            .expect("bounded transcript");
        assert_eq!(transcript.len(), 1);
        assert_eq!(transcript[0].event_seq_end, 1);
        assert_eq!(transcript[0].status, "complete");
    }

    #[tokio::test]
    async fn generic_exchange_records_enter_bounded_transcript_index_opaquely() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        let request = bcode_session_models::ToolExchangeRequest {
            invocation_id: "call-1".to_owned(),
            exchange_id: "exchange-1".to_owned(),
            producer_id: "example.plugin".to_owned(),
            schema: "example.request".to_owned(),
            schema_version: 7,
            payload: serde_json::json!({"opaque": [1, 2]}),
            response_policy: bcode_session_models::ToolExchangeResponsePolicy::Required,
        };
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::ToolExchangeRequested {
                request: request.clone(),
            },
        ))
        .await
        .expect("append exchange request");
        db.append_event(&event(
            session_id,
            1,
            SessionEventKind::ToolExchangeResolved {
                event: bcode_session_models::ToolExchangeResolutionEvent {
                    invocation_id: request.invocation_id,
                    exchange_id: request.exchange_id,
                    resolution: bcode_session_models::ToolExchangeResolution::Responded {
                        payload: serde_json::json!({"opaque_response": true}),
                    },
                },
            },
        ))
        .await
        .expect("append exchange resolution");

        let transcript = db
            .latest_transcript_items(10)
            .await
            .expect("bounded transcript");
        assert_eq!(transcript.len(), 2);
        assert_eq!(transcript[0].kind, "tool_exchange_requested");
        assert_eq!(transcript[0].status, "running");
        assert!(
            transcript[0]
                .content
                .as_deref()
                .is_some_and(|content| content.contains("\"opaque\":[1,2]"))
        );
        assert_eq!(transcript[1].kind, "tool_exchange_resolved");
        assert_eq!(transcript[1].status, "complete");
    }

    #[tokio::test]
    async fn presentation_note_is_in_bounded_transcript_projection() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::PluginStatusNote {
                plugin_id: "bcode.host".to_owned(),
                note_id: "notice-1".to_owned(),
                text: "durable notice".to_owned(),
                metadata: BTreeMap::from([(
                    "presentation_only".to_owned(),
                    serde_json::Value::Bool(true),
                )]),
            },
        ))
        .await
        .expect("append presentation note");

        let transcript = db
            .latest_transcript_items(10)
            .await
            .expect("bounded transcript");
        assert_eq!(transcript.len(), 1);
        assert_eq!(transcript[0].role, "system");
        assert_eq!(transcript[0].kind, "plugin_status_note");
        assert_eq!(transcript[0].content.as_deref(), Some("durable notice"));
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn generic_records_reopen_to_identical_canonical_and_bounded_projections() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        let events = vec![
            event(
                session_id,
                0,
                SessionEventKind::ToolCallRequested {
                    tool_call_id: "call-1".to_owned(),
                    producer_plugin_id: Some("future.plugin".to_owned()),
                    tool_name: "future.tool".to_owned(),
                    arguments_json: "{}".to_owned(),
                    working_directory: None,
                },
            ),
            event(
                session_id,
                1,
                SessionEventKind::ToolInvocationLifecycle {
                    event: bcode_session_models::ToolInvocationLifecycleEvent {
                        invocation_id: "call-1".to_owned(),
                        sequence: 1,
                        stage: bcode_session_models::ToolInvocationLifecycleStage::Waiting,
                        message: Some("waiting".to_owned()),
                        metadata: serde_json::json!({"opaque": true}),
                    },
                },
            ),
            event(
                session_id,
                2,
                SessionEventKind::ToolContribution {
                    event: bcode_session_models::ToolContributionEvent {
                        invocation_id: "call-1".to_owned(),
                        contribution_id: "surface".to_owned(),
                        sequence: 1,
                        producer_id: "future.plugin".to_owned(),
                        schema: "future.schema".to_owned(),
                        schema_version: 9,
                        operation: bcode_session_models::ToolContributionOperation::Upsert,
                        persistence: bcode_session_models::ToolContributionPersistence::Durable,
                        artifact: None,
                        payload: serde_json::json!({"opaque": [1, 2]}),
                    },
                },
            ),
            event(
                session_id,
                3,
                SessionEventKind::ToolExchangeRequested {
                    request: bcode_session_models::ToolExchangeRequest {
                        invocation_id: "call-1".to_owned(),
                        exchange_id: "exchange-1".to_owned(),
                        producer_id: "future.plugin".to_owned(),
                        schema: "future.exchange".to_owned(),
                        schema_version: 3,
                        payload: serde_json::json!({"question": true}),
                        response_policy: bcode_session_models::ToolExchangeResponsePolicy::Required,
                    },
                },
            ),
            event(
                session_id,
                4,
                SessionEventKind::ToolExchangeResolved {
                    event: bcode_session_models::ToolExchangeResolutionEvent {
                        invocation_id: "call-1".to_owned(),
                        exchange_id: "exchange-1".to_owned(),
                        resolution: bcode_session_models::ToolExchangeResolution::Responded {
                            payload: serde_json::json!({"answer": 42}),
                        },
                    },
                },
            ),
            event(
                session_id,
                5,
                SessionEventKind::ToolInvocationResultRecorded {
                    record: bcode_session_models::ToolInvocationResultRecord {
                        invocation_id: "call-1".to_owned(),
                        model_output: "done".to_owned(),
                        is_error: false,
                        presentation: None,
                        result: None,
                        content: Vec::new(),
                    },
                },
            ),
        ];
        for event in &events {
            db.append_event(event).await.expect("append generic event");
        }
        let before_events = db.all_events_strict().await.expect("canonical events");
        let before_transcript = db
            .latest_transcript_items(32)
            .await
            .expect("bounded transcript");
        let before_tools = db.tool_runs_by_status("complete").await.expect("tool runs");
        let before_context = db.model_context_events().await.expect("model context");
        drop(db);

        let reopened = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("reopen session db");
        assert_eq!(
            reopened.all_events_strict().await.expect("reopened events"),
            before_events
        );
        assert_eq!(
            reopened
                .latest_transcript_items(32)
                .await
                .expect("reopened transcript"),
            before_transcript
        );
        assert_eq!(
            reopened
                .tool_runs_by_status("complete")
                .await
                .expect("reopened tools"),
            before_tools
        );
        assert_eq!(
            reopened
                .model_context_events()
                .await
                .expect("reopened context"),
            before_context
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)] // The fixture constructs and verifies one complete legacy migration boundary.
    async fn epoch_four_migration_repairs_terminal_tool_projection() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let tool_call_id = "call-legacy-terminal".to_owned();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::ToolCallRequested {
                tool_call_id: tool_call_id.clone(),
                producer_plugin_id: Some("bcode.test".to_owned()),
                tool_name: "test.tool".to_owned(),
                arguments_json: "{}".to_owned(),
                working_directory: None,
            },
        ))
        .await
        .expect("append tool request");
        db.append_event(&event(
            session_id,
            1,
            SessionEventKind::ToolInvocationLifecycle {
                event: bcode_session_models::ToolInvocationLifecycleEvent {
                    invocation_id: tool_call_id.clone(),
                    sequence: u64::MAX,
                    stage: bcode_session_models::ToolInvocationLifecycleStage::Completed,
                    message: None,
                    metadata: serde_json::Value::Null,
                },
            },
        ))
        .await
        .expect("append terminal lifecycle");
        db.database()
            .update("tool_runs")
            .value("event_seq_end", DatabaseValue::Null)
            .value("status", "running")
            .value("completed_at_ms", DatabaseValue::Null)
            .value("is_error", DatabaseValue::Null)
            .where_eq("tool_call_id", tool_call_id.clone())
            .execute(db.database())
            .await
            .expect("restore legacy stale tool projection");
        db.database()
            .update("transcript_items")
            .value("event_seq_end", DatabaseValue::Int64(0))
            .value("kind", "invocation")
            .value("status", "running")
            .where_eq("transcript_seq", DatabaseValue::Int64(0))
            .execute(db.database())
            .await
            .expect("restore legacy stale transcript projection");
        db.database()
            .update("projection_checkpoints")
            .value("projection_version", DatabaseValue::Int64(1))
            .where_in(
                "projection_name",
                vec![
                    DatabaseValue::String("transcript".to_owned()),
                    DatabaseValue::String("tool_runs".to_owned()),
                ],
            )
            .execute(db.database())
            .await
            .expect("restore legacy projection versions");
        db.database()
            .update("session_storage_contract")
            .value(
                "writer_epoch",
                DatabaseValue::Int64(i64::from(PREVIOUS_SESSION_STORAGE_WRITER_EPOCH)),
            )
            .where_eq(
                "contract_id",
                DatabaseValue::Int32(SESSION_STORAGE_CONTRACT_ID),
            )
            .execute(db.database())
            .await
            .expect("restore epoch four contract");
        db.database()
            .delete(SESSION_MIGRATIONS_TABLE)
            .where_eq("id", "032_terminal_tool_lifecycle_projection")
            .execute(db.database())
            .await
            .expect("remove epoch five migration");
        drop(db);

        let maintenance =
            crate::lease::acquire_session_maintenance_guard(temp_dir.path(), session_id)
                .expect("maintenance guard");
        let write = crate::lease::acquire_maintenance_session_write_lock(
            &maintenance,
            temp_dir.path(),
            session_id,
        )
        .expect("write guard");
        let migrated =
            SessionDb::migrate_turso_in_root(session_id, temp_dir.path(), &maintenance, &write)
                .await
                .expect("migrate epoch four session");

        assert_eq!(
            migrated.storage_writer_epoch().await.expect("writer epoch"),
            u64::from(CURRENT_SESSION_STORAGE_WRITER_EPOCH)
        );
        assert_eq!(
            migrated
                .tool_runs_by_status("running")
                .await
                .expect("running tools"),
            [] as [crate::db::ToolRun; 0]
        );
        let complete = migrated
            .tool_runs_by_status("complete")
            .await
            .expect("complete tools");
        assert_eq!(complete.len(), 1);
        assert_eq!(complete[0].tool_call_id, tool_call_id);
        assert_eq!(complete[0].event_seq_end, Some(1));
        assert_eq!(complete[0].started_at_ms, Some(1));
        assert_eq!(complete[0].completed_at_ms, Some(1));
    }

    #[tokio::test]
    async fn terminal_tool_lifecycle_closes_running_tool_projection() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        let tool_call_id = "call-terminal".to_owned();

        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::ToolCallRequested {
                tool_call_id: tool_call_id.clone(),
                producer_plugin_id: Some("bcode.test".to_owned()),
                tool_name: "test.tool".to_owned(),
                arguments_json: "{}".to_owned(),
                working_directory: None,
            },
        ))
        .await
        .expect("append tool request");
        db.append_event(&event(
            session_id,
            1,
            SessionEventKind::ToolInvocationLifecycle {
                event: bcode_session_models::ToolInvocationLifecycleEvent {
                    invocation_id: tool_call_id.clone(),
                    sequence: u64::MAX,
                    stage: bcode_session_models::ToolInvocationLifecycleStage::Completed,
                    message: None,
                    metadata: serde_json::Value::Null,
                },
            },
        ))
        .await
        .expect("append terminal lifecycle");

        assert_eq!(
            db.tool_runs_by_status("running").await.expect("running"),
            [] as [crate::db::ToolRun; 0]
        );
        let complete = db
            .tool_runs_by_status("complete")
            .await
            .expect("complete tools");
        assert_eq!(complete.len(), 1);
        assert_eq!(complete[0].tool_call_id, tool_call_id);
        assert_eq!(complete[0].event_seq_end, Some(1));
        assert_eq!(complete[0].started_at_ms, Some(1));
        assert_eq!(complete[0].completed_at_ms, Some(1));
        assert_eq!(complete[0].is_error, Some(false));
        let timing = db
            .database()
            .select("tool_runs")
            .columns(&["started_at_ms", "completed_at_ms"])
            .where_eq("tool_call_id", tool_call_id.clone())
            .execute_first(db.database())
            .await
            .expect("tool timing query")
            .expect("tool timing row");
        assert_eq!(required_i64(&timing, "started_at_ms").expect("started"), 1);
        assert_eq!(
            required_i64(&timing, "completed_at_ms").expect("completed"),
            1
        );
        let transcript = db.latest_transcript_items(16).await.expect("transcript");
        let invocation = transcript
            .iter()
            .find(|item| item.role == "tool" && item.kind == "result")
            .expect("tool result transcript item");
        assert_eq!(invocation.status, "complete");
        assert_eq!(invocation.event_seq_end, 1);
    }

    #[tokio::test]
    async fn resumed_runtime_work_clears_suspended_completion_fields() {
        let root = tempfile::tempdir().expect("session root");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, root.path())
            .await
            .expect("session database");
        let start = SessionEventKind::RuntimeWorkStarted {
            work_id: WorkId::new("resumable"),
            kind: RuntimeWorkKind::Workflow,
            label: "resumable work".to_owned(),
            tool_call_id: None,
            plugin_id: None,
            service_interface: None,
            operation: None,
            parent_work_id: None,
            started_at_ms: Some(10),
            cancellable: true,
        };
        db.append_event(&event(session_id, 0, start.clone()))
            .await
            .expect("start");
        db.append_event(&event(
            session_id,
            1,
            SessionEventKind::RuntimeWorkFinished {
                work_id: WorkId::new("resumable"),
                status: RuntimeWorkStatus::Suspended,
                finished_at_ms: Some(20),
                message: Some("waiting for resume".to_owned()),
            },
        ))
        .await
        .expect("suspend");
        assert_eq!(
            db.active_runtime_work().await.expect("inactive"),
            [] as [crate::db::RuntimeWorkProjection; 0]
        );
        db.append_event(&event(session_id, 2, start))
            .await
            .expect("resume");
        let active = db.active_runtime_work().await.expect("active resumed work");
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].status, RuntimeWorkStatus::Running);
        assert_eq!(active[0].event_seq_start, 2);
        assert_eq!(active[0].event_seq_end, None);
        assert_eq!(active[0].finished_at_ms, None);
        assert_eq!(active[0].message, None);
        assert_eq!(db.runtime_work_history(1).await.expect("history"), active);
    }

    #[tokio::test]
    async fn runtime_work_lifecycles_remain_isolated_in_projection() {
        for status in [
            RuntimeWorkStatus::Completed,
            RuntimeWorkStatus::Failed,
            RuntimeWorkStatus::TimedOut,
            RuntimeWorkStatus::Cancelled,
        ] {
            assert_runtime_terminal_isolation(status).await;
        }
    }

    async fn assert_runtime_terminal_isolation(status: RuntimeWorkStatus) {
        let root = tempfile::tempdir().expect("session root");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, root.path())
            .await
            .expect("session database");
        for (sequence, work_id) in [(0, "first"), (2, "second")] {
            db.append_event(&event(
                session_id,
                sequence,
                SessionEventKind::RuntimeWorkStarted {
                    work_id: WorkId::new(work_id),
                    kind: RuntimeWorkKind::Tool,
                    label: work_id.to_owned(),
                    tool_call_id: None,
                    plugin_id: None,
                    service_interface: None,
                    operation: None,
                    parent_work_id: None,
                    started_at_ms: Some(sequence),
                    cancellable: true,
                },
            ))
            .await
            .expect("start work");
            if sequence == 0 {
                db.append_event(&event(
                    session_id,
                    1,
                    SessionEventKind::RuntimeWorkFinished {
                        work_id: WorkId::new("first"),
                        status,
                        finished_at_ms: Some(1),
                        message: Some("first completed".to_owned()),
                    },
                ))
                .await
                .expect("complete first work");
            }
        }
        let history = db.runtime_work_history(10).await.expect("history");
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].work_id, WorkId::new("first"));
        assert_eq!(history[0].status, status);
        assert_eq!(history[0].event_seq_end, Some(1));
        assert_eq!(history[0].message.as_deref(), Some("first completed"));
        assert_eq!(history[1].work_id, WorkId::new("second"));
        assert_eq!(history[1].status, RuntimeWorkStatus::Running);
        assert_eq!(history[1].event_seq_end, None);
        assert_eq!(history[1].message, None);
        db.append_event(&event(
            session_id,
            3,
            SessionEventKind::RuntimeWorkCancelRequested {
                work_id: WorkId::new("second"),
                requested_at_ms: Some(3),
                client_id: None,
            },
        ))
        .await
        .expect("cancel second work");
        let after = db.runtime_work_history(10).await.expect("updated history");
        assert_eq!(after[0], history[0]);
        assert_eq!(after[1].status, RuntimeWorkStatus::Cancelling);
        let active = db.active_runtime_work().await.expect("active work");
        assert_eq!(active.len(), 1);
        assert_eq!(active[0], after[1]);
        assert_late_runtime_updates(&db, session_id, &after, &active).await;
    }

    async fn assert_late_runtime_updates(
        db: &SessionDb,
        session_id: SessionId,
        after: &[RuntimeWorkProjection],
        active: &[RuntimeWorkProjection],
    ) {
        db.append_event(&event(
            session_id,
            4,
            SessionEventKind::RuntimeWorkCancelRequested {
                work_id: WorkId::new("first"),
                requested_at_ms: Some(4),
                client_id: None,
            },
        ))
        .await
        .expect("persist stale cancellation");
        db.append_event(&event(
            session_id,
            5,
            SessionEventKind::RuntimeWorkFinished {
                work_id: WorkId::new("first"),
                status: RuntimeWorkStatus::Failed,
                finished_at_ms: Some(5),
                message: Some("stale conflicting finish".to_owned()),
            },
        ))
        .await
        .expect("persist conflicting finish");
        db.append_event(&event(
            session_id,
            6,
            SessionEventKind::RuntimeWorkProgress {
                work_id: WorkId::new("first"),
                message: "stale progress".to_owned(),
                progress_at_ms: Some(6),
                completed_units: None,
                total_units: None,
            },
        ))
        .await
        .expect("persist stale progress");
        assert_eq!(
            db.runtime_work_history(10).await.expect("stable history"),
            after
        );
        assert_eq!(
            db.active_runtime_work().await.expect("stable active work"),
            active
        );
        db.append_event(&event(
            session_id,
            7,
            SessionEventKind::RuntimeWorkProgress {
                work_id: WorkId::new("second"),
                message: "cleaning up".to_owned(),
                progress_at_ms: Some(7),
                completed_units: None,
                total_units: None,
            },
        ))
        .await
        .expect("active progress");
        let updated = db.runtime_work_history(10).await.expect("progress history");
        assert_eq!(updated[0], after[0]);
        assert_eq!(updated[1].message.as_deref(), Some("cleaning up"));
        assert_terminal_restart_ignored(db, session_id, &updated).await;
    }

    async fn assert_terminal_restart_ignored(
        db: &SessionDb,
        session_id: SessionId,
        expected: &[RuntimeWorkProjection],
    ) {
        db.append_event(&event(
            session_id,
            8,
            SessionEventKind::RuntimeWorkStarted {
                work_id: WorkId::new("first"),
                kind: RuntimeWorkKind::Tool,
                label: "stale restart".to_owned(),
                tool_call_id: None,
                plugin_id: None,
                service_interface: None,
                operation: None,
                parent_work_id: None,
                started_at_ms: Some(8),
                cancellable: true,
            },
        ))
        .await
        .expect("persist stale restart");
        assert_eq!(
            db.runtime_work_history(10).await.expect("terminal history"),
            expected
        );
    }

    #[tokio::test]
    async fn runtime_work_history_rejects_unknown_projection_values_without_repair() {
        let root = tempfile::tempdir().expect("session root");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, root.path())
            .await
            .expect("database");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::RuntimeWorkStarted {
                work_id: WorkId::new("unknown-projection"),
                kind: RuntimeWorkKind::Tool,
                label: "work".to_owned(),
                tool_call_id: None,
                plugin_id: None,
                service_interface: None,
                operation: None,
                parent_work_id: None,
                started_at_ms: Some(0),
                cancellable: true,
            },
        ))
        .await
        .expect("start");
        for (column, valid) in [("kind", "tool"), ("status", "running")] {
            db.database()
                .update("runtime_work")
                .value(column, "future_variant")
                .where_eq("work_id", "unknown-projection")
                .execute(db.database())
                .await
                .expect("damage test projection");
            assert!(matches!(db.runtime_work_history(1).await,
                Err(SessionDbError::InvalidRow { column: invalid }) if invalid == column));
            let restart = event(
                session_id,
                1,
                SessionEventKind::RuntimeWorkStarted {
                    work_id: WorkId::new("unknown-projection"),
                    kind: RuntimeWorkKind::Tool,
                    label: "restart".to_owned(),
                    tool_call_id: None,
                    plugin_id: None,
                    service_interface: None,
                    operation: None,
                    parent_work_id: None,
                    started_at_ms: Some(1),
                    cancellable: true,
                },
            );
            assert!(matches!(db.append_event(&restart).await,
                Err(SessionDbError::InvalidRow { column: invalid }) if invalid == column));
            assert_eq!(
                db.last_event_sequence()
                    .await
                    .expect("canonical tail after rejection"),
                Some(0)
            );
            let row = db
                .database()
                .select("runtime_work")
                .columns(&[column])
                .where_eq("work_id", "unknown-projection")
                .execute_first(db.database())
                .await
                .expect("inspect projection")
                .expect("row");
            assert_eq!(
                required_string(&row, column).expect("unchanged value"),
                "future_variant"
            );
            db.database()
                .update("runtime_work")
                .value(column, valid)
                .where_eq("work_id", "unknown-projection")
                .execute(db.database())
                .await
                .expect("restore test fixture");
        }
        assert_runtime_timestamp_damage_rejected(&db).await;
        assert_eq!(
            db.runtime_work_history(1)
                .await
                .expect("valid history")
                .len(),
            1
        );
    }

    async fn assert_runtime_timestamp_damage_rejected(db: &SessionDb) {
        for column in ["started_at_ms", "finished_at_ms"] {
            db.database()
                .update("runtime_work")
                .value(column, -1_i64)
                .where_eq("work_id", "unknown-projection")
                .execute(db.database())
                .await
                .expect("damage timestamp fixture");
            assert!(matches!(db.runtime_work_history(1).await,
                Err(SessionDbError::InvalidRow { column: invalid }) if invalid == column));
            assert!(matches!(db.active_runtime_work().await,
                Err(SessionDbError::InvalidRow { column: invalid }) if invalid == column));
            let row = db
                .database()
                .select("runtime_work")
                .columns(&[column])
                .where_eq("work_id", "unknown-projection")
                .execute_first(db.database())
                .await
                .expect("inspect timestamp")
                .expect("row");
            assert_eq!(required_i64(&row, column).expect("unchanged timestamp"), -1);
            db.database()
                .update("runtime_work")
                .value(column, DatabaseValue::Null)
                .where_eq("work_id", "unknown-projection")
                .execute(db.database())
                .await
                .expect("restore timestamp fixture");
        }
    }

    #[tokio::test]
    async fn exact_runtime_work_lookup_is_count_byte_bounded_and_preserves_old_owned_rows() {
        let root = tempfile::tempdir().unwrap();
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, root.path())
            .await
            .unwrap();
        for sequence in 0..205 {
            db.append_event(&event(
                id,
                sequence,
                SessionEventKind::RuntimeWorkStarted {
                    work_id: WorkId::new(format!("work-{sequence}")),
                    kind: RuntimeWorkKind::Tool,
                    label: "label 🦀".to_owned(),
                    tool_call_id: None,
                    plugin_id: None,
                    service_interface: None,
                    operation: None,
                    parent_work_id: None,
                    started_at_ms: Some(sequence),
                    cancellable: true,
                },
            ))
            .await
            .unwrap();
        }
        let wanted = [WorkId::new("work-0"), WorkId::new("work-204")];
        let rows = db.runtime_work_by_ids(&wanted, 4096).await.unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| row.work_id.clone())
                .collect::<Vec<_>>(),
            wanted
        );
        assert_eq!(rows[0].event_seq_start, 0);
        assert!(db.runtime_work_by_ids(&wanted, 1).await.is_err());
        assert!(
            db.runtime_work_by_ids(&[WorkId::new("missing")], 4096)
                .await
                .is_err()
        );
        assert!(
            db.runtime_work_by_ids(&[wanted[0].clone(), wanted[0].clone()], 4096)
                .await
                .is_err()
        );
        assert!(
            db.runtime_work_by_ids(&vec![WorkId::new("work-0"); 201], 4096)
                .await
                .is_err()
        );
        assert!(db.runtime_work_by_ids(&[], 0).await.is_err());
        assert_eq!(
            db.runtime_work_by_ids(&[], 4096).await.unwrap(),
            [] as [crate::db::RuntimeWorkProjection; 0]
        );
        // Corrupt only the disposable projection with the existing structured query API.
        db.db
            .update("runtime_work")
            .value("status", "future-status")
            .where_eq("work_id", "work-0")
            .execute(&**db.db)
            .await
            .unwrap();
        assert!(db.runtime_work_by_ids(&wanted, 4096).await.is_err());
        // Unrelated damaged rows must not affect a valid exact lookup or cause repair.
        let valid = db
            .runtime_work_by_ids(&[wanted[1].clone()], 4096)
            .await
            .unwrap();
        assert_eq!(valid[0].work_id, wanted[1]);
        db.close().await.unwrap();
    }

    #[tokio::test]
    async fn active_runtime_work_uses_projection_rows() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        let work_id = WorkId::new("work-1");

        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::RuntimeWorkStarted {
                work_id: work_id.clone(),
                kind: RuntimeWorkKind::Tool,
                label: "shell".to_string(),
                tool_call_id: None,
                plugin_id: None,
                service_interface: None,
                operation: None,
                parent_work_id: None,
                started_at_ms: Some(123),
                cancellable: true,
            },
        ))
        .await
        .expect("append runtime work start");

        let active = db.active_runtime_work().await.expect("active runtime work");
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].work_id, work_id);
        assert_eq!(active[0].label, "shell");
        assert_eq!(active[0].status, RuntimeWorkStatus::Running);
        assert!(active[0].cancellable);

        db.append_event(&event(
            session_id,
            1,
            SessionEventKind::RuntimeWorkFinished {
                work_id: work_id.clone(),
                status: RuntimeWorkStatus::Failed,
                finished_at_ms: Some(456),
                message: Some("daemon stopped".to_string()),
            },
        ))
        .await
        .expect("append runtime work finish");

        assert_eq!(
            db.active_runtime_work().await.expect("active after finish"),
            [] as [crate::db::RuntimeWorkProjection; 0]
        );
    }

    #[tokio::test]
    async fn provider_snapshot_opaque_json_survives_exact_db_persistence_and_replay() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open db");
        let opaque = r#"[{"type":"provider_state","nested":{"escaped":"a\\nb","order":[3,2,1]},"unicode":"λ"}]"#;
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::ProviderContextCompacted {
                snapshot: bcode_session_models::ProviderContextSnapshot {
                    format_version: 7,
                    request_fingerprint: None,
                    request_id: None,
                    provider_plugin_id: "provider".to_string(),
                    model_id: "model".to_string(),
                    compatibility_key: "surface".to_string(),
                    auth_profile: Some("profile".to_string()),
                    origin: bcode_session_models::ProviderContextSnapshotOrigin::Explicit,
                    messages_json: opaque.to_string(),
                    portable_summary: "portable".to_string(),
                },
                compacted_through_sequence: 0,
            },
        ))
        .await
        .expect("append snapshot");
        drop(db);

        let reopened = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("reopen db");
        let context = reopened.model_context_events().await.expect("context");
        let SessionEventKind::ProviderContextCompacted { snapshot, .. } = &context[0].kind else {
            panic!("expected provider snapshot");
        };
        assert_eq!(snapshot.messages_json.as_bytes(), opaque.as_bytes());
        assert_eq!(snapshot.format_version, 7);
        assert_eq!(snapshot.compatibility_key, "surface");
        assert_eq!(snapshot.auth_profile.as_deref(), Some("profile"));
    }

    #[tokio::test]
    async fn normal_model_context_read_is_non_mutating_and_does_not_replay_replaced_prefix() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open db");
        db.append_event(&message(session_id, 0, "old"))
            .await
            .expect("old");
        db.append_event(&local_marker(session_id, 1, 0))
            .await
            .expect("marker");
        db.append_event(&message(session_id, 2, "tail"))
            .await
            .expect("tail");
        db.database()
            .update("events")
            .value("payload", "not valid json")
            .where_eq("event_seq", seq_to_value(0))
            .execute(db.database())
            .await
            .expect("corrupt replaced prefix");
        let rows_before = db
            .database()
            .select("events")
            .columns(&["event_seq", "payload"])
            .sort("event_seq", SortDirection::Asc)
            .execute(db.database())
            .await
            .expect("before");

        let context = db
            .model_context_events()
            .await
            .expect("bounded context read");

        assert_eq!(
            context
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        let rows_after = db
            .database()
            .select("events")
            .columns(&["event_seq", "payload"])
            .sort("event_seq", SortDirection::Asc)
            .execute(db.database())
            .await
            .expect("after");
        assert_eq!(rows_before, rows_after);
        assert_eq!(db.last_event_sequence().await.expect("last"), Some(2));
    }

    #[test]
    fn context_history_roles_separate_model_visible_structural_and_excluded_events() {
        assert!(is_model_context_event_type("model_turn_started"));
        assert!(is_model_context_event_type("model_turn_finished"));
        assert!(!is_model_context_event_type("request_context_observed"));
    }

    #[tokio::test]
    #[ignore = "requires BCODE_MODEL_CONTEXT_BENCHMARK_DB and BCODE_MODEL_CONTEXT_BENCHMARK_SESSION_ID"]
    async fn benchmark_model_context_events_from_database_copy() {
        let path = std::env::var_os("BCODE_MODEL_CONTEXT_BENCHMARK_DB")
            .map(std::path::PathBuf::from)
            .expect("BCODE_MODEL_CONTEXT_BENCHMARK_DB must name a disposable database copy");
        let session_id = std::env::var("BCODE_MODEL_CONTEXT_BENCHMARK_SESSION_ID")
            .expect("BCODE_MODEL_CONTEXT_BENCHMARK_SESSION_ID must be set")
            .parse::<SessionId>()
            .expect("benchmark session ID must be valid");
        let db = SessionDb::open_turso(session_id, &path)
            .await
            .expect("open benchmark database copy");
        if matches!(
            db.model_context_projection_status()
                .await
                .expect("projection status"),
            ModelContextProjectionStatus::Missing
        ) {
            let root = path
                .parent()
                .and_then(Path::parent)
                .expect("benchmark DB must use sessions/<id>/session.db layout");
            reindex_model_context_for_test(&db, root, session_id).await;
        }
        let _ = db
            .model_context_events()
            .await
            .expect("warm projected context");
        let mut projected_samples_ms = Vec::with_capacity(20);
        let mut projected = Vec::new();
        for _ in 0..20 {
            let projected_started_at = std::time::Instant::now();
            projected = db.model_context_events().await.expect("projected context");
            projected_samples_ms.push(projected_started_at.elapsed().as_millis());
        }
        projected_samples_ms.sort_unstable();
        let projected_p95_ms = projected_samples_ms[18];
        eprintln!(
            "model_context_events: events={}, projected_samples_ms={:?}, projected_p95_ms={}",
            projected.len(),
            projected_samples_ms,
            projected_p95_ms
        );
    }

    #[tokio::test]
    #[ignore = "release-mode append-path benchmark; run explicitly with --ignored --nocapture"]
    async fn benchmark_canonical_append_path() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let metrics = MetricsRegistry::in_memory();
        // Optionally benchmark against a disposable copy of a real session database so index
        // sizes and payload distributions match production rather than an empty file.
        let (session_id, db) = if let (Some(path), Ok(session_id)) = (
            std::env::var_os("BCODE_APPEND_BENCHMARK_DB").map(std::path::PathBuf::from),
            std::env::var("BCODE_APPEND_BENCHMARK_SESSION_ID"),
        ) {
            let session_id = session_id
                .parse::<SessionId>()
                .expect("benchmark session ID must be valid");
            let db = SessionDb::open_existing_turso_observed(session_id, &path, metrics.clone())
                .await
                .expect("open benchmark database copy");
            (session_id, db)
        } else {
            let session_id = SessionId::new();
            let db = SessionDb::open_turso_in_root_observed(
                session_id,
                temp_dir.path(),
                metrics.clone(),
            )
            .await
            .expect("open session db");
            db.append_event(&event(
                session_id,
                0,
                SessionEventKind::SessionCreated {
                    origin: None,
                    name: None,
                    working_directory: std::path::PathBuf::from("."),
                },
            ))
            .await
            .expect("append created event");
            (session_id, db)
        };
        let first_sequence = db
            .last_event_sequence()
            .await
            .expect("tail")
            .map_or(1, |sequence| sequence + 1);
        let iterations = std::env::var("BCODE_APPEND_BENCHMARK_ITERATIONS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(200);
        let operations_before = metrics
            .snapshot()
            .counters
            .get("database.operation.total")
            .copied()
            .unwrap_or_default();
        let mut samples_us = Vec::with_capacity(usize::try_from(iterations).unwrap_or(200));
        for sequence in first_sequence..first_sequence + iterations {
            let kind = if sequence % 4 == 0 {
                SessionEventKind::AssistantMessage {
                    text: "x".repeat(2_048),
                }
            } else {
                SessionEventKind::UserMessage {
                    client_id: ClientId::new(),
                    text: "benchmark prompt text".to_owned(),
                    admission: bcode_session_models::TurnAdmissionMetadata::default(),
                }
            };
            let started_at = std::time::Instant::now();
            db.append_event(&event(session_id, sequence, kind))
                .await
                .expect("append benchmark event");
            samples_us.push(started_at.elapsed().as_micros());
        }
        samples_us.sort_unstable();
        let percentile = |p: usize| samples_us[(samples_us.len() - 1) * p / 100];
        let operations_after = metrics
            .snapshot()
            .counters
            .get("database.operation.total")
            .copied()
            .unwrap_or_default();
        // Isolate what one transaction's connection churn costs versus the statements inside it.
        let mut begin_commit_us = Vec::with_capacity(100);
        for _ in 0..100 {
            let started_at = std::time::Instant::now();
            let tx = db.database().begin_transaction().await.expect("begin");
            tx.commit().await.expect("commit");
            begin_commit_us.push(started_at.elapsed().as_micros());
        }
        begin_commit_us.sort_unstable();
        eprintln!(
            "canonical_append: n={} p50_us={} p95_us={} p99_us={} max_us={} db_ops_per_append={} empty_tx_p50_us={}",
            samples_us.len(),
            percentile(50),
            percentile(95),
            percentile(99),
            samples_us[samples_us.len() - 1],
            operations_after.saturating_sub(operations_before) / iterations,
            begin_commit_us[50]
        );
    }

    #[tokio::test]
    async fn reopening_legacy_database_keeps_projection_missing_until_explicit_reindex() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        {
            let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
                .await
                .expect("open session db");
            insert_event(
                db.database(),
                &event(
                    session_id,
                    0,
                    SessionEventKind::UserMessage {
                        client_id: ClientId::new(),
                        text: "legacy".to_string(),
                        admission: bcode_session_models::TurnAdmissionMetadata::default(),
                    },
                ),
                None,
            )
            .await
            .expect("insert legacy canonical event");
        }

        let reopened = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("reopen migrated session db");
        assert_eq!(
            reopened
                .model_context_projection_status()
                .await
                .expect("projection status"),
            ModelContextProjectionStatus::Missing
        );
        assert!(matches!(
            reopened
                .model_context_events()
                .await
                .expect_err("normal reads must require explicit reindex"),
            SessionDbError::ProjectionStale {
                projection: "model_context",
                checkpoint: None,
                expected: 0
            }
        ));
    }

    #[tokio::test]
    async fn explicit_reindex_projects_canonical_compaction_transitions() {
        let scenarios = [
            (
                "uncompacted",
                vec![
                    message(SessionId::new(), 0, "first"),
                    message(SessionId::new(), 1, "second"),
                ],
                vec![0, 1],
            ),
            (
                "local-to-local",
                vec![
                    message(SessionId::new(), 0, "old"),
                    local_marker(SessionId::new(), 1, 0),
                    message(SessionId::new(), 2, "middle"),
                    local_marker(SessionId::new(), 3, 2),
                    message(SessionId::new(), 4, "new"),
                ],
                vec![3, 4],
            ),
            (
                "local-to-provider",
                vec![
                    message(SessionId::new(), 0, "old"),
                    local_marker(SessionId::new(), 1, 0),
                    message(SessionId::new(), 2, "middle"),
                    provider_marker(SessionId::new(), 3, 2),
                    message(SessionId::new(), 4, "new"),
                ],
                vec![3, 4],
            ),
            (
                "provider-to-local",
                vec![
                    message(SessionId::new(), 0, "old"),
                    provider_marker(SessionId::new(), 1, 0),
                    message(SessionId::new(), 2, "middle"),
                    local_marker(SessionId::new(), 3, 2),
                    message(SessionId::new(), 4, "new"),
                ],
                vec![3, 4],
            ),
            (
                "provider-to-provider",
                vec![
                    message(SessionId::new(), 0, "old"),
                    provider_marker(SessionId::new(), 1, 0),
                    message(SessionId::new(), 2, "middle"),
                    provider_marker(SessionId::new(), 3, 2),
                    message(SessionId::new(), 4, "new"),
                ],
                vec![3, 4],
            ),
        ];

        for (name, template, expected_sequences) in scenarios {
            let temp_dir = tempfile::tempdir().expect("temp dir");
            let session_id = SessionId::new();
            let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
                .await
                .expect("open session db");
            let events = template
                .into_iter()
                .map(|mut event| {
                    event.session_id = session_id;
                    event
                })
                .collect::<Vec<_>>();
            for event in &events {
                insert_event(db.database(), event, None)
                    .await
                    .unwrap_or_else(|error| panic!("insert {name} canonical event: {error}"));
            }
            assert!(matches!(
                db.model_context_events().await,
                Err(SessionDbError::ProjectionStale {
                    projection: "model_context",
                    checkpoint: None,
                    ..
                })
            ));
            reindex_model_context_for_test(&db, temp_dir.path(), session_id).await;
            let projected = db
                .model_context_events()
                .await
                .unwrap_or_else(|error| panic!("load {name} projected context: {error}"));
            assert_eq!(
                projected
                    .iter()
                    .map(|event| event.sequence)
                    .collect::<Vec<_>>(),
                expected_sequences,
                "scenario {name}"
            );
        }
    }

    #[tokio::test]
    async fn reindex_rejects_canonical_sequence_gaps_without_replacing_projection() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::UserMessage {
                client_id: ClientId::new(),
                text: "projected".to_string(),
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
            },
        ))
        .await
        .expect("append projected event");
        insert_event(
            db.database(),
            &event(
                session_id,
                2,
                SessionEventKind::AssistantMessage {
                    text: "gap".to_string(),
                },
            ),
            None,
        )
        .await
        .expect("insert gapped canonical event");

        assert!(matches!(
            {
                let maintenance =
                    crate::lease::acquire_session_maintenance_guard(temp_dir.path(), session_id)
                        .expect("maintenance guard");
                let write = crate::lease::acquire_maintenance_session_write_lock(
                    &maintenance,
                    temp_dir.path(),
                    session_id,
                )
                .expect("write guard");
                db.reindex_model_context(&maintenance, &write)
                    .await
                    .expect_err("gap must reject reindex")
            },
            SessionDbError::InvalidCanonicalSequence {
                expected: 1,
                actual: 2
            }
        ));
        let rows = db
            .database()
            .select("model_context_entries")
            .columns(&["event_seq"])
            .execute(db.database())
            .await
            .expect("existing projection entries");
        assert_eq!(rows.len(), 1);
        assert_eq!(required_i64(&rows[0], "event_seq").expect("event seq"), 0);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn bounded_history_has_exact_outcomes_for_every_migration_fixture() {
        enum ExpectedHistory {
            Sequences(&'static [u64]),
            PersistedEventError,
        }

        let cases = [
            (
                "future-schema-v40.json",
                include_str!("../fixtures/migrations/future-schema-v40.json"),
                ExpectedHistory::PersistedEventError,
            ),
            (
                "future-schema-v41.json",
                include_str!("../fixtures/migrations/future-schema-v41.json"),
                ExpectedHistory::PersistedEventError,
            ),
            (
                "current-schema-v42.json",
                include_str!("../fixtures/migrations/current-schema-v42.json"),
                ExpectedHistory::PersistedEventError,
            ),
            (
                "current-schema-v43.json",
                include_str!("../fixtures/migrations/current-schema-v43.json"),
                ExpectedHistory::PersistedEventError,
            ),
            (
                "current-schema-v44.json",
                include_str!("../fixtures/migrations/current-schema-v44.json"),
                ExpectedHistory::PersistedEventError,
            ),
            (
                "current-schema-v45.json",
                include_str!("../fixtures/migrations/current-schema-v45.json"),
                ExpectedHistory::PersistedEventError,
            ),
            (
                "current-schema-v46.json",
                include_str!("../fixtures/migrations/current-schema-v46.json"),
                ExpectedHistory::PersistedEventError,
            ),
            (
                "future-schema-v44.json",
                include_str!("../fixtures/migrations/future-schema-v44.json"),
                ExpectedHistory::PersistedEventError,
            ),
            (
                "future-schema-v47.json",
                &include_str!("../fixtures/migrations/future-schema-v47.json").replace(
                    "\"schema_version\":47",
                    &format!("\"schema_version\":{CURRENT_SESSION_EVENT_SCHEMA_VERSION}"),
                ),
                ExpectedHistory::Sequences(&[0]),
            ),
            (
                "malformed-json-v39.json",
                include_str!("../fixtures/migrations/malformed-json-v39.json"),
                ExpectedHistory::PersistedEventError,
            ),
            (
                "mismatched-session-id-v39.json",
                include_str!("../fixtures/migrations/mismatched-session-id-v39.json"),
                ExpectedHistory::PersistedEventError,
            ),
            (
                "plugin-status-note-v39.json",
                include_str!("../fixtures/migrations/plugin-status-note-v39.json"),
                ExpectedHistory::PersistedEventError,
            ),
            (
                "unknown-future-event-kind-v39.json",
                include_str!("../fixtures/migrations/unknown-future-event-kind-v39.json"),
                ExpectedHistory::PersistedEventError,
            ),
            (
                "sequence-gap-v39.jsonl",
                include_str!("../fixtures/migrations/sequence-gap-v39.jsonl"),
                ExpectedHistory::PersistedEventError,
            ),
        ];
        let fixture_session: SessionId = "00000000-0000-0000-0000-000000000001"
            .parse()
            .expect("fixture session ID");

        for (fixture_name, fixture, expected) in cases {
            let temp_dir = tempfile::tempdir().expect("temp dir");
            let db = SessionDb::open_turso_in_root(fixture_session, temp_dir.path())
                .await
                .expect("fixture DB should initialize");
            let expected_sequences = match &expected {
                ExpectedHistory::Sequences(sequences) => *sequences,
                ExpectedHistory::PersistedEventError => &[0],
            };
            for (payload, sequence) in fixture.lines().zip(expected_sequences.iter().copied()) {
                let parsed = serde_json::from_str::<serde_json::Value>(payload).ok();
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
                db.database()
                    .insert("events")
                    .value("event_seq", seq_to_value(sequence))
                    .value("event_type", event_type)
                    .value("schema_version", DatabaseValue::Int32(schema_version))
                    .value("created_at_ms", seq_to_value(sequence))
                    .value("payload", payload)
                    .execute(db.database())
                    .await
                    .unwrap_or_else(|error| panic!("insert {fixture_name}: {error}"));
            }

            match expected {
                ExpectedHistory::Sequences(expected_sequences) => {
                    let page = db
                        .history_page(SessionHistoryQuery {
                            cursor: None,
                            direction: SessionHistoryDirection::Forward,
                            limit: 1,
                        })
                        .await
                        .unwrap_or_else(|error| panic!("history {fixture_name}: {error}"));
                    assert_eq!(
                        page.events
                            .iter()
                            .map(|event| event.sequence)
                            .collect::<Vec<_>>(),
                        expected_sequences,
                        "fixture {fixture_name}"
                    );
                }
                ExpectedHistory::PersistedEventError => {
                    let result = db
                        .history_page(SessionHistoryQuery {
                            cursor: None,
                            direction: SessionHistoryDirection::Forward,
                            limit: 1,
                        })
                        .await;
                    assert!(
                        matches!(result, Err(SessionDbError::PersistedEvent(_))),
                        "fixture {fixture_name} returned {result:?}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn explicit_reindex_builds_missing_projection_from_canonical_history() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        for (sequence, kind) in [
            (
                0,
                SessionEventKind::UserMessage {
                    client_id: ClientId::new(),
                    text: "old".to_string(),
                    admission: bcode_session_models::TurnAdmissionMetadata::default(),
                },
            ),
            (
                1,
                SessionEventKind::ContextCompacted {
                    summary: "summary".to_string(),
                    compacted_through_sequence: 0,
                },
            ),
            (
                2,
                SessionEventKind::AssistantMessage {
                    text: "new".to_string(),
                },
            ),
        ] {
            insert_event(db.database(), &event(session_id, sequence, kind), None)
                .await
                .expect("insert canonical event");
        }
        assert_eq!(
            db.model_context_projection_status()
                .await
                .expect("missing status"),
            ModelContextProjectionStatus::Missing
        );
        assert!(matches!(
            db.model_context_events()
                .await
                .expect_err("missing projection requires explicit reindex"),
            SessionDbError::ProjectionStale {
                projection: "model_context",
                checkpoint: None,
                expected: 2
            }
        ));

        assert_eq!(
            reindex_model_context_for_test(&db, temp_dir.path(), session_id).await,
            3
        );
        assert_eq!(
            db.model_context_projection_status()
                .await
                .expect("fresh status"),
            ModelContextProjectionStatus::Fresh { checkpoint: 2 }
        );
        let projected = db.model_context_events().await.expect("projected context");
        assert_eq!(
            projected
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[tokio::test]
    async fn fresh_model_context_projection_tracks_semantic_entries_and_compaction() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");

        for (sequence, kind) in [
            (
                0,
                SessionEventKind::SessionCreated {
                    origin: None,
                    name: Some("projection".to_string()),
                    working_directory: temp_dir.path().to_path_buf(),
                },
            ),
            (
                1,
                SessionEventKind::UserMessage {
                    client_id: ClientId::new(),
                    text: "old".to_string(),
                    admission: bcode_session_models::TurnAdmissionMetadata::default(),
                },
            ),
            (
                2,
                SessionEventKind::AssistantMessage {
                    text: "old response".to_string(),
                },
            ),
            (
                3,
                SessionEventKind::ContextCompacted {
                    summary: "summary".to_string(),
                    compacted_through_sequence: 2,
                },
            ),
            (
                4,
                SessionEventKind::UserMessage {
                    client_id: ClientId::new(),
                    text: "new".to_string(),
                    admission: bcode_session_models::TurnAdmissionMetadata::default(),
                },
            ),
            (
                5,
                SessionEventKind::ModelTurnStarted {
                    turn_id: "turn-1".to_string(),
                },
            ),
            (
                6,
                SessionEventKind::ModelTurnFinished {
                    turn_id: "turn-1".to_string(),
                    outcome: bcode_session_models::ModelTurnOutcome::Completed,
                    message: None,
                },
            ),
        ] {
            db.append_event(&event(session_id, sequence, kind))
                .await
                .expect("append projected event");
        }
        db.append_event(&request_context_event(session_id, 7))
            .await
            .expect("append excluded occupancy event");

        let state = db
            .database()
            .select("model_context_projection_state")
            .columns(&["schema_version", "last_event_seq"])
            .execute_first(db.database())
            .await
            .expect("projection state")
            .expect("fresh projection state");
        assert_eq!(
            required_i64(&state, "schema_version").expect("version"),
            i64::from(MODEL_CONTEXT_PROJECTION_SCHEMA_VERSION)
        );
        assert_eq!(required_i64(&state, "last_event_seq").expect("last"), 7);

        let context = db.model_context_events().await.expect("projected context");
        assert_eq!(context.len(), 4);
        assert_eq!(context[0].sequence, 3);
        assert_eq!(context[1].sequence, 4);
        assert!(matches!(
            context[2].kind,
            SessionEventKind::ModelTurnStarted { .. }
        ));
        assert!(matches!(
            context[3].kind,
            SessionEventKind::ModelTurnFinished { .. }
        ));
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn explicit_migration_rebuilds_user_input_history_without_producer_submissions() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("initialize session db");
        let produced = bcode_session_models::TurnAdmissionMetadata {
            origin: Some(bcode_session_models::TurnOrigin {
                producer: "bcode.session_notification".to_string(),
                correlation_id: None,
                display_label: None,
            }),
            ..bcode_session_models::TurnAdmissionMetadata::default()
        };
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: None,
                working_directory: temp_dir.path().to_path_buf(),
            },
        ))
        .await
        .expect("append session creation");
        for (sequence, text, admission) in [
            (
                1,
                "typed",
                bcode_session_models::TurnAdmissionMetadata::default(),
            ),
            (2, "Work queue update", produced),
        ] {
            db.append_event(&event(
                session_id,
                sequence,
                SessionEventKind::UserMessage {
                    client_id: ClientId::new(),
                    text: text.to_string(),
                    admission,
                },
            ))
            .await
            .expect("append input");
        }
        db.database()
            .update("session_storage_contract")
            .value(
                "writer_epoch",
                DatabaseValue::Int64(i64::from(LEGACY_SESSION_STORAGE_WRITER_EPOCH)),
            )
            .where_eq("contract_id", SESSION_STORAGE_CONTRACT_ID)
            .execute(db.database())
            .await
            .expect("set legacy writer epoch");
        drop(db);

        let maintenance =
            crate::lease::acquire_session_maintenance_guard(temp_dir.path(), session_id)
                .expect("maintenance guard");
        let write = crate::lease::acquire_maintenance_session_write_lock(
            &maintenance,
            temp_dir.path(),
            session_id,
        )
        .expect("write guard");
        let migrated =
            SessionDb::migrate_turso_in_root(session_id, temp_dir.path(), &maintenance, &write)
                .await
                .expect("exclusive storage migration");
        let texts = |entries: Vec<SessionInputHistoryEntry>| {
            entries
                .into_iter()
                .map(|entry| entry.text)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            texts(migrated.input_history().await.expect("input history")),
            ["typed"]
        );
        migrated
            .append_event(&event(
                session_id,
                3,
                SessionEventKind::UserMessage {
                    client_id: ClientId::new(),
                    text: "after migration".to_string(),
                    admission: bcode_session_models::TurnAdmissionMetadata::default(),
                },
            ))
            .await
            .expect("append after migration");
        assert_eq!(
            texts(migrated.input_history().await.expect("input history")),
            ["typed", "after migration"]
        );
        assert!(
            migrated
                .session_state()
                .await
                .expect("session state")
                .expect("session state row")
                .has_user_message
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn mixed_version_incident_is_blocked_before_canonical_divergence() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("initialize session db");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: None,
                working_directory: temp_dir.path().to_path_buf(),
            },
        ))
        .await
        .expect("append canonical session creation");
        db.append_event(&event(
            session_id,
            1,
            SessionEventKind::UserMessage {
                client_id: ClientId::new(),
                text: "legacy history through N".to_string(),
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
            },
        ))
        .await
        .expect("append history through N");
        db.database()
            .update("session_storage_contract")
            .value(
                "writer_epoch",
                DatabaseValue::Int64(i64::from(LEGACY_SESSION_STORAGE_WRITER_EPOCH)),
            )
            .where_eq("contract_id", SESSION_STORAGE_CONTRACT_ID)
            .execute(db.database())
            .await
            .expect("set legacy writer epoch");
        db.database()
            .update("model_context_projection_state")
            .value("schema_version", DatabaseValue::Int64(1))
            .execute(db.database())
            .await
            .expect("set legacy model-context schema");
        drop(db);

        let maintenance =
            crate::lease::acquire_session_maintenance_guard(temp_dir.path(), session_id)
                .expect("maintenance guard");
        let write = crate::lease::acquire_maintenance_session_write_lock(
            &maintenance,
            temp_dir.path(),
            session_id,
        )
        .expect("write guard");
        let migrated =
            SessionDb::migrate_turso_in_root(session_id, temp_dir.path(), &maintenance, &write)
                .await
                .expect("exclusive storage migration");
        assert_eq!(
            migrated.storage_writer_epoch().await.expect("writer epoch"),
            u64::from(CURRENT_SESSION_STORAGE_WRITER_EPOCH)
        );
        assert_eq!(
            migrated
                .model_context_projection_status()
                .await
                .expect("model-context status"),
            ModelContextProjectionStatus::Fresh { checkpoint: 1 }
        );
        drop(write);
        drop(maintenance);

        let rejected = event(
            session_id,
            2,
            SessionEventKind::AssistantMessage {
                text: "incompatible writer must not commit".to_string(),
            },
        );
        for writer_epoch in [LEGACY_SESSION_STORAGE_WRITER_EPOCH, 21, 22] {
            let error = migrated
                .append_event_for_writer_epoch(&rejected, None, writer_epoch)
                .await
                .expect_err("older writer must be fenced before canonical insert");
            assert!(matches!(
                error,
                SessionDbError::WriterIncompatible {
                    actual: Some(actual),
                    expected
                } if actual == u64::from(CURRENT_SESSION_STORAGE_WRITER_EPOCH)
                    && expected == u64::from(writer_epoch)
            ));
        }
        assert_eq!(
            migrated
                .last_event_sequence()
                .await
                .expect("canonical tail"),
            Some(1)
        );
        for projection in MaterializedProjection::all() {
            assert_eq!(
                migrated
                    .materialized_projection_checkpoint(*projection)
                    .await
                    .expect("projection checkpoint"),
                Some(1),
                "projection {} must remain fresh at N",
                projection.as_str()
            );
        }
        assert_eq!(
            migrated
                .model_context_events()
                .await
                .expect("model context")
                .len(),
            1
        );

        migrated
            .append_event(&event(
                session_id,
                2,
                SessionEventKind::AssistantMessage {
                    text: "compatible append".to_string(),
                },
            ))
            .await
            .expect("compatible writer should append N+1");
        assert_eq!(
            migrated
                .last_event_sequence()
                .await
                .expect("canonical tail"),
            Some(2)
        );
        for projection in MaterializedProjection::all() {
            assert_eq!(
                migrated
                    .materialized_projection_checkpoint(*projection)
                    .await
                    .expect("projection checkpoint"),
                Some(2),
                "projection {} must advance atomically to N+1",
                projection.as_str()
            );
        }
        assert_eq!(
            migrated
                .model_context_projection_status()
                .await
                .expect("model-context status"),
            ModelContextProjectionStatus::Fresh { checkpoint: 2 }
        );
        assert_eq!(
            migrated
                .model_context_events()
                .await
                .expect("model context")
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn queued_native_input_persists_in_order_until_removed() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open");
        let input = |id: &str, at: u64| bcode_session_models::external_harness::QueuedNativeInput {
            submission_id: id.into(),
            attempt_id: format!("{id}-attempt"),
            text: format!("message {id}"),
            queued_at_ms: at,
        };
        db.queue_native_input(&input("later", 2))
            .await
            .expect("queue");
        db.queue_native_input(&input("first", 1))
            .await
            .expect("queue");
        // An identity is held once.
        assert!(db.queue_native_input(&input("first", 3)).await.is_err());
        db.close().await.expect("close");

        let reopened = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("reopen");
        let held = reopened.queued_native_input().await.expect("list");
        assert_eq!(
            held.iter()
                .map(|input| input.submission_id.as_str())
                .collect::<Vec<_>>(),
            ["first", "later"]
        );
        reopened
            .remove_queued_native_input("first")
            .await
            .expect("remove");
        assert_eq!(
            reopened.queued_native_input().await.expect("list"),
            vec![input("later", 2)]
        );
        // Fresh identities keep the message and its place.
        reopened
            .queue_native_input(&input("last", 3))
            .await
            .expect("queue");
        for new in ["later.retry1", "somebody else"] {
            reopened
                .renew_queued_native_input("later", new, "fresh-attempt")
                .await
                .expect("renew");
        }
        assert_eq!(
            reopened.queued_native_input().await.expect("list"),
            vec![
                bcode_session_models::external_harness::QueuedNativeInput {
                    submission_id: "later.retry1".into(),
                    attempt_id: "fresh-attempt".into(),
                    ..input("later", 2)
                },
                input("last", 3)
            ],
            "an input that is not held any more does not come back"
        );
    }

    #[tokio::test]
    async fn incompatible_storage_writer_contract_rejects_mutations_after_reopen() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: Some("writer contract".to_string()),
                working_directory: temp_dir.path().to_path_buf(),
            },
        ))
        .await
        .expect("append initial event");
        let future_epoch = u64::from(CURRENT_SESSION_STORAGE_WRITER_EPOCH).saturating_add(1);
        db.database()
            .update("session_storage_contract")
            .value("writer_epoch", seq_to_value(future_epoch))
            .where_eq("contract_id", SESSION_STORAGE_CONTRACT_ID)
            .execute(db.database())
            .await
            .expect("set future writer epoch");
        drop(db);

        let reopened = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("runtime open may inspect incompatible contract");
        assert_eq!(
            reopened.storage_writer_epoch().await.expect("writer epoch"),
            future_epoch
        );
        let error = reopened
            .append_event(&event(
                session_id,
                1,
                SessionEventKind::AssistantMessage {
                    text: "must not commit".to_string(),
                },
            ))
            .await
            .expect_err("future writer contract must reject append");
        assert!(matches!(
            error,
            SessionDbError::WriterIncompatible {
                actual: Some(actual),
                expected
            } if actual == future_epoch
                && expected == u64::from(CURRENT_SESSION_STORAGE_WRITER_EPOCH)
        ));
        assert!(matches!(
            reopened.set_session_composer_draft("blocked", 1).await,
            Err(SessionDbError::WriterIncompatible { .. })
        ));
        assert_eq!(
            reopened
                .last_event_sequence()
                .await
                .expect("canonical tail"),
            Some(0)
        );
        assert_eq!(
            reopened.session_composer_draft().await.expect("draft read"),
            None
        );
    }

    #[tokio::test]
    async fn missing_storage_writer_contract_fails_closed_for_mutation() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        db.database()
            .delete("session_storage_contract")
            .execute(db.database())
            .await
            .expect("remove writer contract");

        let error = db
            .append_event(&event(
                session_id,
                0,
                SessionEventKind::SessionCreated {
                    origin: None,
                    name: Some("missing contract".to_string()),
                    working_directory: temp_dir.path().to_path_buf(),
                },
            ))
            .await
            .expect_err("missing contract must reject append");
        assert!(matches!(
            error,
            SessionDbError::WriterIncompatible {
                actual: Some(actual),
                expected
            } if actual == u64::from(LEGACY_SESSION_STORAGE_WRITER_EPOCH)
                && expected == u64::from(CURRENT_SESSION_STORAGE_WRITER_EPOCH)
        ));
        assert_eq!(
            db.storage_writer_epoch()
                .await
                .expect("legacy writer epoch"),
            u64::from(LEGACY_SESSION_STORAGE_WRITER_EPOCH)
        );
        assert_eq!(
            db.last_event_sequence().await.expect("canonical tail"),
            None
        );
    }

    #[tokio::test]
    async fn stale_model_context_projection_rejects_append_atomically() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::UserMessage {
                client_id: ClientId::new(),
                text: "projected".to_string(),
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
            },
        ))
        .await
        .expect("append projected event");
        db.database()
            .update("model_context_projection_state")
            .value("last_event_seq", seq_to_value(1))
            .execute(db.database())
            .await
            .expect("make model context checkpoint invalid");

        let error = db
            .append_event(&event(
                session_id,
                1,
                SessionEventKind::AssistantMessage {
                    text: "must roll back".to_string(),
                },
            ))
            .await
            .expect_err("stale projection must reject append");
        assert!(matches!(
            error,
            SessionDbError::ModelContextProjectionStale {
                checkpoint: 1,
                expected: 0
            }
        ));
        assert_eq!(
            db.last_event_sequence().await.expect("canonical tail"),
            Some(0)
        );
        for projection in MaterializedProjection::all() {
            assert_eq!(
                db.materialized_projection_checkpoint(*projection)
                    .await
                    .expect("projection checkpoint"),
                Some(0)
            );
        }
    }

    #[tokio::test]
    async fn incompatible_context_occupancy_rejects_append_atomically() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: Some("projection".to_string()),
                working_directory: temp_dir.path().to_path_buf(),
            },
        ))
        .await
        .expect("append initial event");
        db.database()
            .update("context_occupancy_projection")
            .value("schema_version", DatabaseValue::Int64(3))
            .execute(db.database())
            .await
            .expect("make occupancy schema incompatible");

        let error = db
            .append_event(&event(
                session_id,
                1,
                SessionEventKind::AssistantMessage {
                    text: "must roll back".to_string(),
                },
            ))
            .await
            .expect_err("incompatible projection must reject append");
        assert!(matches!(
            error,
            SessionDbError::ProjectionIncompatible {
                projection: "context_occupancy",
                actual: 3,
                expected: 4
            }
        ));
        assert_eq!(
            db.last_event_sequence().await.expect("canonical tail"),
            Some(0)
        );
    }

    #[tokio::test]
    async fn readiness_on_second_connection_does_not_stale_writer_snapshot() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let writer = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("writer connection should open");
        writer
            .append_event(&event(
                session_id,
                0,
                SessionEventKind::SessionCreated {
                    origin: None,
                    name: Some("snapshot".to_string()),
                    working_directory: temp_dir.path().to_path_buf(),
                },
            ))
            .await
            .expect("initial event should append");
        let validator = SessionDb::open_existing_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("validation connection should open");
        validator
            .validate_write_readiness()
            .await
            .expect("second connection should validate readiness");

        writer
            .append_event(&event(
                session_id,
                1,
                SessionEventKind::AssistantMessage {
                    text: "followup".to_string(),
                },
            ))
            .await
            .expect("writer snapshot should refresh after second-connection read");
        assert_eq!(
            writer.last_event_sequence().await.expect("canonical tail"),
            Some(1)
        );
    }

    async fn usage_fixture_payload(db: &SessionDb) -> String {
        required_string(
            &db.database()
                .select("events")
                .columns(&["payload"])
                .where_eq("event_seq", 1)
                .execute_first(db.database())
                .await
                .unwrap()
                .unwrap(),
            "payload",
        )
        .unwrap()
    }

    fn corrected_usage_normalizer() -> crate::actor::UsageNormalizer {
        Arc::new(|source| {
            Box::pin(async move {
                let raw = &source.original.as_ref().unwrap().reports[0].usage_json;
                assert!(raw.contains("123456789012345678901234567890"));
                let parsed: serde_json::Value = serde_json::from_str(raw).unwrap();
                let mut usage = source.usage;
                usage.cache_write_input_tokens = parsed
                    .pointer("/input_tokens_details/cache_write_tokens")
                    .and_then(serde_json::Value::as_u64)
                    .map(|tokens| u32::try_from(tokens).unwrap());
                usage.input_tokens = Some(120);
                Ok(bcode_session_models::SessionUsageValuation {
                    usage,
                    cost: bcode_session_models::SessionCostEstimate::Estimated {
                        currency: "USD".into(),
                        total_micros: 42,
                        source: "corrected".into(),
                        revision: None,
                        components: vec![bcode_session_models::SessionCostComponent {
                            bucket: "input".into(),
                            modality: None,
                            tokens: 42,
                            price_micros: 1_000_000,
                            cost_micros: 42,
                        }],
                    },
                })
            })
        })
    }

    #[test]
    fn original_usage_evidence_is_preserved_by_current_migration_codec() {
        let id = SessionId::new();
        let usage = SessionTokenUsage {request_id:Some("r".into()),observation_id:Some("r:usage".into()),request:Some(Box::new(serde_json::from_value(serde_json::json!({"provider_plugin_id":"provider","effective_model_id":"model","request_id":"r","model_turn_id":"t","round":0,"request_fingerprint":"f"})).unwrap())),..Default::default()};
        let event = event(
            id,
            1,
            SessionEventKind::ModelUsage {
                turn_id: "t".into(),
                usage,
            },
        );
        let evidence = bcode_session_models::OriginalUsage {
            provider_id: "provider".into(),
            api_shape: "responses".into(),
            reports: vec![bcode_session_models::OriginalUsageReport {
                source: "usage".into(),
                usage_json: r#"{"future":123456789012345678901234567890}"#.into(),
                confirmed: BTreeMap::new(),
            }],
            ..Default::default()
        };
        let encoded =
            crate::persisted::encode_session_event_with_original(&event, Some(&evidence)).unwrap();
        let decoded = decode_session_event(&encoded).unwrap();
        let retained = crate::persisted::original_usage(&encoded).unwrap();
        assert_eq!(
            crate::persisted::encode_session_event_with_original(&decoded, retained.as_ref())
                .unwrap(),
            encoded
        );
        assert!(!serde_json::to_string(&decoded).unwrap().contains("future"));
    }

    async fn assert_usage_evidence_is_private(db: &SessionDb) {
        let page = db
            .usage_page(&bcode_session_models::SessionUsageQuery {
                range: bcode_session_models::SessionCostRange {
                    from_timestamp_ms: 0,
                    to_timestamp_ms: 101,
                },
                after: None,
                limit: 1,
                generation: None,
            })
            .await
            .unwrap();
        let evidence = page.entries[0].evidence.as_ref().unwrap();
        assert!(evidence.complete);
        assert_eq!(evidence.report_count, 1);
        assert_eq!(evidence.capture_issue, None);
        assert!(!serde_json::to_string(&page).unwrap().contains("future"));
    }

    #[tokio::test]
    async fn global_catalog_missing_parent_column_is_rejected_without_repair() {
        let root = tempfile::tempdir().expect("catalog root");
        let catalog = GlobalSessionDb::initialize_turso_in_root(root.path())
            .await
            .expect("initialize");
        switchy::database::schema::drop_index("idx_sessions_parent_id", "sessions")
            .execute(&**catalog.db)
            .await
            .expect("drop derived index");
        switchy::database::schema::alter_table("sessions")
            .drop_column("parent_id".into())
            .execute(&**catalog.db)
            .await
            .expect("legacy catalog fixture");
        catalog.close().await.expect("close");
        for _ in 0..2 {
            assert!(matches!(
                GlobalSessionDb::open_existing_turso_in_root(root.path()).await,
                Err(SessionDbError::MigrationHistoryIncompatible { .. })
            ));
        }
    }

    #[tokio::test]
    async fn original_usage_survives_reopen_and_corrected_normalization() {
        let root = tempfile::tempdir().unwrap();
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, root.path())
            .await
            .unwrap();
        db.append_event(&event(id, 0, session_created(root.path())))
            .await
            .unwrap();
        let original = bcode_session_models::OriginalUsage {
            provider_id:"provider".into(),api_shape:"responses".into(),complete:true,
            reports:vec![bcode_session_models::OriginalUsageReport { source:"response.completed".into(),usage_json:r#"{"input_tokens":100,"output_tokens":10,"input_tokens_details":{"cache_write_tokens":80},"future":123456789012345678901234567890}"#.into(),confirmed:BTreeMap::new() }],..Default::default()
        };
        let mut usage_event = event(
            id,
            1,
            SessionEventKind::ModelUsage {
                turn_id: "turn".into(),
                usage: SessionTokenUsage {
                    request: Some(Box::new(serde_json::from_value(serde_json::json!({"provider_plugin_id":"provider","effective_model_id":"model","request_id":"r","model_turn_id":"turn","round":0,"request_fingerprint":"f"})).unwrap())),
                    request_id: Some("r".into()),
                    observation_id: Some("r:final".into()),
                    terminal: true,
                    input_tokens: Some(100),
                    output_tokens: Some(10),
                    ..Default::default()
                },
            },
        );
        usage_event.timestamp_ms = 100;
        db.append_event_with_original(&usage_event, None, Some(&original), None)
            .await
            .unwrap();
        let before = usage_fixture_payload(&db).await;
        assert!(
            !serde_json::to_string(&db.events_range(0, 1, 2).await.unwrap())
                .unwrap()
                .contains("future")
        );
        drop(db);
        let db = SessionDb::open_existing_turso_in_root(id, root.path())
            .await
            .unwrap();
        let prior_summary = db.session_usage_summary().await.unwrap();
        assert_usage_evidence_is_private(&db).await;
        let rejected: crate::actor::UsageNormalizer =
            Arc::new(|_| Box::pin(async { Err("normalizer unavailable".into()) }));
        assert!(
            db.renormalize_usage(
                bcode_session_models::SessionCostRange {
                    from_timestamp_ms: 100,
                    to_timestamp_ms: 101
                },
                rejected
            )
            .await
            .is_err()
        );
        assert_eq!(db.session_usage_summary().await.unwrap(), prior_summary);
        let normalizer = corrected_usage_normalizer();
        let (count, summary) = db
            .renormalize_usage(
                bcode_session_models::SessionCostRange {
                    from_timestamp_ms: 100,
                    to_timestamp_ms: 101,
                },
                normalizer,
            )
            .await
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(summary.cumulative_metered_tokens, 130);
        assert_eq!(summary.totals_micros["USD"], 42);
        assert_eq!(
            summary.latest_usage.unwrap().cache_write_input_tokens,
            Some(80)
        );
        assert_eq!(usage_fixture_payload(&db).await, before);
        assert_eq!(
            crate::persisted::original_usage(&before).unwrap(),
            Some(original.clone())
        );
        let mut duplicate = usage_event;
        duplicate.sequence = 2;
        db.append_event_with_original(&duplicate, None, Some(&original), None)
            .await
            .unwrap();
        assert_eq!(
            db.session_usage_summary()
                .await
                .unwrap()
                .cumulative_metered_tokens,
            130
        );
    }

    async fn remove_milestone_projection_fixture(db: &SessionDb) {
        switchy::database::schema::alter_table("session_state")
            .drop_column("account_reference".into())
            .execute(db.database())
            .await
            .unwrap();
        switchy::database::schema::alter_table("session_state")
            .drop_column("external_auth_binding".into())
            .execute(db.database())
            .await
            .unwrap();
        switchy::database::schema::drop_index("idx_events_managed_tool_key", "events")
            .execute(db.database())
            .await
            .unwrap();
        switchy::database::schema::alter_table("events")
            .drop_column("managed_tool_key".into())
            .execute(db.database())
            .await
            .unwrap();
        switchy::database::schema::drop_table("managed_tool_claims")
            .execute(db.database())
            .await
            .unwrap();

        for table in [
            "milestone_evaluations",
            "session_milestones",
            "milestone_scheduling",
            "milestone_turns",
        ] {
            switchy::database::schema::drop_table(table)
                .if_exists(true)
                .execute(db.database())
                .await
                .unwrap();
        }
        for column in [
            "automatic_title",
            "automatic_title_source_sequence",
            "explicit_name",
            "derived_title",
        ] {
            switchy::database::schema::alter_table("session_state")
                .drop_column(column.into())
                .execute(db.database())
                .await
                .unwrap();
        }
        switchy::database::schema::drop_table("submission_recovery_operations")
            .if_exists(true)
            .execute(db.database())
            .await
            .unwrap();
        switchy::database::schema::drop_index("idx_submission_queue", "submissions")
            .execute(db.database())
            .await
            .unwrap();
        switchy::database::schema::alter_table("submissions")
            .drop_column("queue_visible".into())
            .execute(db.database())
            .await
            .unwrap();
        db.database()
            .delete(SESSION_MIGRATIONS_TABLE)
            .where_gte("id", "050")
            .execute(db.database())
            .await
            .unwrap();
    }

    async fn remove_parent_relationship_fixture(db: &SessionDb) {
        for table in ["session_children", "session_children_checkpoint"] {
            switchy::database::schema::drop_table(table)
                .execute(db.database())
                .await
                .unwrap();
        }
        switchy::database::schema::alter_table("session_state")
            .drop_column("parent_id".into())
            .execute(db.database())
            .await
            .unwrap();
    }

    async fn remove_usage_staging_fixture(db: &SessionDb) {
        switchy::database::schema::drop_table("turn_evidence")
            .execute(db.database())
            .await
            .unwrap();
        switchy::database::schema::drop_table("usage_valuation_staging")
            .execute(db.database())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn epoch_seven_upgrade_preserves_usage_and_seeds_separate_cost() {
        let dir = tempfile::tempdir().unwrap();
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, dir.path()).await.unwrap();
        db.append_event(&event(id, 0, session_created(dir.path())))
            .await
            .unwrap();
        let legacy = event(
            id,
            1,
            SessionEventKind::ModelUsage {
                turn_id: "t".into(),
                usage: SessionTokenUsage {
                    request_id: Some("r".into()),
                    observation_id: Some("r:usage".into()),
                    terminal: true,
                    input_tokens: Some(10),
                    output_tokens: Some(0),
                    cost: Some(bcode_session_models::SessionCostEstimate::Estimated {
                        currency: "USD".into(),
                        total_micros: 10,
                        source: "original".into(),
                        revision: None,
                        components: vec![bcode_session_models::SessionCostComponent {
                            bucket: "input".into(),
                            modality: None,
                            tokens: 10,
                            price_micros: 1_000_000,
                            cost_micros: 10,
                        }],
                    }),
                    ..Default::default()
                },
            },
        );
        db.append_event(&legacy).await.unwrap();
        let bytes = usage_fixture_payload(&db).await;
        switchy::database::schema::drop_index(
            "idx_session_usage_timestamp",
            "session_usage_requests",
        )
        .execute(db.database())
        .await
        .unwrap();
        for column in ["cost_json", "first_observed_at_ms"] {
            switchy::database::schema::alter_table("session_usage_requests")
                .drop_column(column.to_owned())
                .execute(db.database())
                .await
                .unwrap();
        }
        remove_usage_staging_fixture(&db).await;
        remove_milestone_projection_fixture(&db).await;
        remove_parent_relationship_fixture(&db).await;
        db.database()
            .delete(SESSION_MIGRATIONS_TABLE)
            .where_gte("id", "038")
            .execute(db.database())
            .await
            .unwrap();
        db.database()
            .update("session_storage_contract")
            .value("writer_epoch", 7)
            .execute(db.database())
            .await
            .unwrap();
        drop(db);
        let maintenance = crate::lease::acquire_session_maintenance_guard(dir.path(), id).unwrap();
        let write =
            crate::lease::acquire_maintenance_session_write_lock(&maintenance, dir.path(), id)
                .unwrap();
        let migrated = SessionDb::migrate_turso_in_root(id, dir.path(), &maintenance, &write)
            .await
            .unwrap();
        let restored = migrated.session_usage_summary().await.unwrap();
        assert_eq!(restored.totals_micros["USD"], 10);
        assert_eq!(usage_fixture_payload(&migrated).await, bytes);
        let row = migrated
            .database()
            .select("session_usage_requests")
            .columns(&["cost_json", "first_observed_at_ms"])
            .where_eq("request_key", "r")
            .execute_first(migrated.database())
            .await
            .unwrap()
            .unwrap();
        let cost_json = required_string(&row, "cost_json").unwrap();
        assert!(cost_json.contains("original"));
        assert_eq!(
            required_i64(&row, "first_observed_at_ms")
                .unwrap()
                .cast_unsigned(),
            legacy.timestamp_ms
        );
    }

    #[tokio::test]
    async fn usage_pages_reject_stale_projection_without_repairing_it() {
        use bcode_session_models::{SessionCostRange, SessionUsageQuery};
        let dir = tempfile::tempdir().unwrap();
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, dir.path()).await.unwrap();
        db.append_event(&event(
            id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: None,
                working_directory: dir.path().into(),
            },
        ))
        .await
        .unwrap();
        db.db
            .delete("projection_checkpoints")
            .where_eq(
                "projection_name",
                MaterializedProjection::SessionUsage.as_str(),
            )
            .execute(&**db.db)
            .await
            .unwrap();
        let query = SessionUsageQuery {
            range: SessionCostRange {
                from_timestamp_ms: 0,
                to_timestamp_ms: 100,
            },
            after: None,
            limit: 1,
            generation: None,
        };
        assert!(matches!(
            db.usage_page(&query).await,
            Err(SessionDbError::ProjectionStale { .. })
        ));
        assert_eq!(
            db.materialized_projection_checkpoint(MaterializedProjection::SessionUsage)
                .await
                .unwrap(),
            None
        );
        assert_eq!(db.last_event_sequence().await.unwrap(), Some(0));
    }

    #[tokio::test]
    async fn usage_pages_are_bounded_filtered_and_generation_fenced() {
        use bcode_session_models::{SessionCostRange, SessionUsageQuery};
        let dir = tempfile::tempdir().unwrap();
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, dir.path()).await.unwrap();
        db.append_event(&event(
            id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: None,
                working_directory: dir.path().into(),
            },
        ))
        .await
        .unwrap();
        for sequence in 1..=3 {
            let mut observation = event(
                id,
                sequence,
                SessionEventKind::ModelUsage {
                    turn_id: "turn".into(),
                    usage: SessionTokenUsage {
                        request_id: Some(format!("r{sequence}")),
                        observation_id: Some(format!("r{sequence}:usage")),
                        terminal: true,
                        input_tokens: Some(10),
                        ..Default::default()
                    },
                },
            );
            observation.timestamp_ms = sequence * 100;
            db.append_event(&observation).await.unwrap();
        }
        let history = db.events_range(0, 3, 4).await.unwrap();
        let summary = db.session_usage_summary().await.unwrap();
        let mut query = SessionUsageQuery {
            range: SessionCostRange {
                from_timestamp_ms: 200,
                to_timestamp_ms: 300,
            },
            after: None,
            limit: 1,
            generation: None,
        };
        let first = db.usage_page(&query).await.unwrap();
        assert_eq!(
            first.entries,
            [] as [bcode_session_models::SessionUsageEntry; 0]
        );
        assert_eq!(first.scanned, 1);
        assert_eq!(first.next_after.as_deref(), Some("r1"));
        query.after = first.next_after;
        assert!(db.usage_page(&query).await.is_err());
        query.generation = Some(first.generation);
        let second = db.usage_page(&query).await.unwrap();
        assert_eq!(second.entries.len(), 1);
        assert_eq!(second.entries[0].first_observed_at_ms, 200);
        assert_eq!(second.entries[0].usage.input_tokens, Some(10));
        assert!(matches!(
            second.entries[0].usage.cost,
            Some(bcode_session_models::SessionCostEstimate::Unavailable { .. })
        ));
        query.after = second.next_after;
        let third = db.usage_page(&query).await.unwrap();
        assert_eq!(
            third.entries,
            [] as [bcode_session_models::SessionUsageEntry; 0]
        );
        query.after = third.next_after;
        let end = db.usage_page(&query).await.unwrap();
        assert_eq!(end.scanned, 0);
        assert!(end.next_after.is_none());
        assert_eq!(db.session_usage_summary().await.unwrap(), summary);
        assert_eq!(db.events_range(0, 3, 4).await.unwrap(), history);
        db.reprice_usage(query.range, &|_| {
            bcode_session_models::SessionCostEstimate::Unavailable {
                reason: bcode_session_models::SessionCostUnavailableReason::ProviderUsageIncomplete,
            }
        })
        .await
        .unwrap();
        assert!(db.usage_page(&query).await.is_err());
        query.after = None;
        query.generation = None;
        let updated = db.usage_page(&query).await.unwrap();
        assert_eq!(
            updated.generation.cost_revision,
            first.generation.cost_revision + 1
        );
        query.limit = 257;
        assert!(db.usage_page(&query).await.is_err());
    }

    #[tokio::test]
    async fn repricing_is_atomic_range_scoped_and_leaves_events_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, dir.path()).await.unwrap();
        db.append_event(&event(
            id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: None,
                working_directory: dir.path().into(),
            },
        ))
        .await
        .unwrap();
        let cost = |micros| bcode_session_models::SessionCostEstimate::Estimated {
            currency: "USD".into(),
            total_micros: micros,
            source: "snapshot".into(),
            revision: Some("revision".into()),
            components: vec![bcode_session_models::SessionCostComponent {
                bucket: "input".into(),
                modality: None,
                tokens: 10,
                price_micros: micros * 100_000,
                cost_micros: micros,
            }],
        };
        for seq in 1..=3 {
            let mut e = event(
                id,
                seq,
                SessionEventKind::ModelUsage {
                    turn_id: "turn".into(),
                    usage: SessionTokenUsage {
                        request_id: Some(format!("r{seq}")),
                        observation_id: Some(format!("r{seq}:usage")),
                        terminal: true,
                        input_tokens: Some(10),
                        output_tokens: Some(0),
                        ..Default::default()
                    },
                },
            );
            e.timestamp_ms = seq * 100;
            db.append_event_with_cost(&e, Some(&cost(100)), None)
                .await
                .unwrap();
        }
        let before = db.events_range(0, 3, 4).await.unwrap();
        assert!(before.iter().all(|event| !matches!(&event.kind, SessionEventKind::ModelUsage { usage, .. } if usage.cost.is_some())));
        let range = bcode_session_models::SessionCostRange {
            from_timestamp_ms: 100,
            to_timestamp_ms: 300,
        };
        let (count, summary) = db
            .reprice_usage(range, &|facts| {
                assert!(facts.cost.is_none());
                cost(20)
            })
            .await
            .unwrap();
        assert_eq!(count, 2);
        assert_eq!(summary.totals_micros["USD"], 140);
        assert_eq!(summary.cost_revision, 1);
        assert_eq!(summary.through_sequence, Some(3));
        assert_eq!(db.events_range(0, 3, 4).await.unwrap(), before);
        let invalid =
            |_: &SessionTokenUsage| bcode_session_models::SessionCostEstimate::Estimated {
                currency: "USD".into(),
                total_micros: 1,
                components: Vec::new(),
                source: "bad".into(),
                revision: None,
            };
        assert!(db.reprice_usage(range, &invalid).await.is_err());
        assert_eq!(db.session_usage_summary().await.unwrap(), summary);
        let (_, partial) = db
            .reprice_usage(range, &|_| {
                bcode_session_models::SessionCostEstimate::Unavailable {
            reason: bcode_session_models::SessionCostUnavailableReason::RequestPricingUnavailable,
        }
            })
            .await
            .unwrap();
        assert_eq!(partial.totals_micros["USD"], 100);
        assert_eq!(partial.unavailable_usage_count, 2);
        assert_eq!(db.events_range(0, 3, 4).await.unwrap(), before);
        let mut duplicate = before[1].clone();
        duplicate.sequence = 4;
        db.append_event_with_cost(&duplicate, Some(&cost(999)), None)
            .await
            .unwrap();
        let total = db.session_usage_summary().await.unwrap();
        assert_eq!(total.totals_micros["USD"], 100);
        assert_eq!(total.unavailable_usage_count, 2);
    }

    #[tokio::test]
    async fn session_usage_rejects_conflicts_atomically_and_missing_projection() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .unwrap();
        let pending = SessionTokenUsage {
            request_id: Some("attempt".into()),
            observation_id: Some("attempt:pending".into()),
            cost: Some(bcode_session_models::SessionCostEstimate::Unavailable {
                reason: bcode_session_models::SessionCostUnavailableReason::ProviderUsageIncomplete,
            }),
            ..Default::default()
        };
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: None,
                working_directory: temp_dir.path().to_path_buf(),
            },
        ))
        .await
        .unwrap();
        db.append_event(&event(
            session_id,
            1,
            SessionEventKind::ModelUsage {
                turn_id: "turn".into(),
                usage: pending.clone(),
            },
        ))
        .await
        .unwrap();
        let mut conflict = pending.clone();
        conflict.input_tokens = Some(100);
        assert!(
            db.append_event(&event(
                session_id,
                2,
                SessionEventKind::ModelUsage {
                    turn_id: "turn".into(),
                    usage: conflict
                }
            ))
            .await
            .is_err()
        );
        assert_eq!(db.last_event_sequence().await.unwrap(), Some(1));
        db.append_event(&event(
            session_id,
            2,
            SessionEventKind::ModelUsage {
                turn_id: "turn".into(),
                usage: pending,
            },
        ))
        .await
        .unwrap();
        let summary = db.session_usage_summary().await.unwrap();
        assert_eq!(summary.through_sequence, Some(2));
        assert_eq!(summary.observed_usage_count, 1);
        assert_eq!(summary.unavailable_usage_count, 1);
        db.database()
            .delete("session_usage_projection")
            .execute(db.database())
            .await
            .unwrap();
        assert!(db.session_usage_summary().await.is_err());
    }

    #[tokio::test]
    async fn session_usage_projection_restores_complete_deduplicated_accounting() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: None,
                working_directory: temp_dir.path().to_path_buf(),
            },
        ))
        .await
        .expect("append session");
        let usage = |request: &str, ordinal, terminal, tokens, cost| SessionTokenUsage {
            request_id: Some(request.to_owned()),
            observation_id: Some(format!("{request}:{ordinal}")),
            observation_ordinal: ordinal,
            terminal,
            total_tokens: Some(tokens),
            cost: Some(bcode_session_models::SessionCostEstimate::Estimated {
                currency: "USD".to_owned(),
                total_micros: cost,
                components: vec![bcode_session_models::SessionCostComponent {
                    bucket: "input".to_owned(),
                    modality: None,
                    tokens,
                    price_micros: 1_000_000,
                    cost_micros: cost,
                }],
                source: "fixture".to_owned(),
                revision: None,
            }),
            ..SessionTokenUsage::default()
        };
        for (sequence, request_usage) in [
            (1, usage("request-1", 0, false, 10, 10)),
            (2, usage("request-1", 1, true, 15, 15)),
            (3, usage("request-2", 0, true, 20, 20)),
        ] {
            db.append_event(&event(
                session_id,
                sequence,
                SessionEventKind::ModelUsage {
                    turn_id: "turn".to_owned(),
                    usage: request_usage,
                },
            ))
            .await
            .expect("append usage");
        }

        let summary = db.session_usage_summary().await.expect("usage summary");
        assert_eq!(summary.cumulative_metered_tokens, 35);
        assert_eq!(summary.totals_micros["USD"], 35);
        assert_eq!(summary.observed_usage_count, 2);
        assert_eq!(summary.estimated_usage_count, 2);
        assert_eq!(
            summary.latest_usage.and_then(|usage| usage.request_id),
            Some("request-2".to_owned())
        );
    }

    #[tokio::test]
    async fn checkpoint_upsert_inserts_missing_row() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        let projection = MaterializedProjection::ToolRuns;
        db.database()
            .delete("projection_checkpoints")
            .where_eq("projection_name", projection.as_str())
            .execute(db.database())
            .await
            .expect("remove checkpoint");

        update_projection_checkpoint(
            db.database(),
            projection,
            &event(
                session_id,
                7,
                SessionEventKind::AssistantMessage {
                    text: "checkpoint".to_owned(),
                },
            ),
        )
        .await
        .expect("insert checkpoint");

        assert_eq!(
            projection_checkpoint_snapshot(db.database())
                .await
                .expect("checkpoint snapshot")
                .get(projection.as_str()),
            Some(&ProjectionCheckpointState {
                version: u64::from(projection.schema_version()),
                checkpoint: 7,
            })
        );
    }

    #[tokio::test]
    async fn checkpoint_upsert_updates_existing_row() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        let projection = MaterializedProjection::ToolRuns;
        let first = event(
            session_id,
            6,
            SessionEventKind::AssistantMessage {
                text: "first checkpoint".to_owned(),
            },
        );
        let second = event(
            session_id,
            7,
            SessionEventKind::AssistantMessage {
                text: "second checkpoint".to_owned(),
            },
        );
        update_projection_checkpoint(db.database(), projection, &first)
            .await
            .expect("insert checkpoint");
        update_projection_checkpoint(db.database(), projection, &second)
            .await
            .expect("update checkpoint");

        assert_eq!(
            projection_checkpoint_snapshot(db.database())
                .await
                .expect("checkpoint snapshot")
                .get(projection.as_str()),
            Some(&ProjectionCheckpointState {
                version: u64::from(projection.schema_version()),
                checkpoint: 7,
            })
        );
    }

    #[tokio::test]
    async fn incompatible_checkpoint_is_not_overwritten_and_append_rolls_back() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: Some("projection".to_owned()),
                working_directory: temp_dir.path().to_path_buf(),
            },
        ))
        .await
        .expect("append initial event");
        db.database()
            .update("projection_checkpoints")
            .value("projection_version", DatabaseValue::Int64(3))
            .where_eq("projection_name", MaterializedProjection::ToolRuns.as_str())
            .execute(db.database())
            .await
            .expect("make checkpoint incompatible");
        let before = projection_checkpoint_snapshot(db.database())
            .await
            .expect("checkpoint snapshot before append");

        let error = db
            .append_event(&event(
                session_id,
                1,
                SessionEventKind::AssistantMessage {
                    text: "must roll back".to_owned(),
                },
            ))
            .await
            .expect_err("incompatible checkpoint must reject append");

        assert!(matches!(
            error,
            SessionDbError::ProjectionIncompatible {
                projection: "tool_runs",
                actual: 3,
                expected: 2
            }
        ));
        assert_eq!(
            db.last_event_sequence().await.expect("canonical tail"),
            Some(0)
        );
        assert_eq!(
            projection_checkpoint_snapshot(db.database())
                .await
                .expect("checkpoint snapshot after append"),
            before
        );
    }

    #[tokio::test]
    async fn compaction_checkpoint_restart_retirement_and_corruption() {
        use bcode_session_models::CompactionSynthesisCheckpoint as Checkpoint;
        let temp = tempfile::tempdir().expect("temp");
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, temp.path())
            .await
            .expect("open");
        let checkpoint = |sequence, payload: Option<&str>| {
            event(
                id,
                sequence,
                Checkpoint {
                    version: 1,
                    operation_key: "prior-marker/policy".into(),
                    host_payload: payload.map(str::to_owned),
                }
                .into_event_kind(0)
                .expect("kind"),
            )
        };
        db.append_event(&checkpoint(0, Some("{\"version\":1,\"consumed\":7}")))
            .await
            .expect("checkpoint");
        for sequence in 1..301 {
            db.append_event(&event(
                id,
                sequence,
                SessionEventKind::ModelTurnFinished {
                    turn_id: format!("cancelled-{sequence}"),
                    outcome: bcode_session_models::ModelTurnOutcome::Cancelled,
                    message: None,
                },
            ))
            .await
            .expect("unrelated");
        }
        drop(db);
        let db = SessionDb::open_existing_turso_in_root(id, temp.path())
            .await
            .expect("restart");
        let record = db
            .compaction_checkpoint("prior-marker/policy")
            .await
            .expect("read")
            .expect("record");
        assert_eq!(record.sequence, 0);
        assert!(
            db.model_context_events()
                .await
                .expect("context")
                .iter()
                .all(|event| Checkpoint::from_event(event).expect("valid").is_none())
        );
        assert!(
            db.compaction_checkpoint("different")
                .await
                .expect("absent")
                .is_none()
        );
        db.append_event(&checkpoint(301, None))
            .await
            .expect("retire");
        let record = db
            .compaction_checkpoint("prior-marker/policy")
            .await
            .expect("read")
            .expect("retired");
        assert_eq!(record.sequence, 301);
        assert!(
            Checkpoint::from_event(&record)
                .expect("decode")
                .expect("record")
                .host_payload
                .is_none()
        );
        // Corrupt only the disposable locator; a cancelled turn cannot stand in for evidence.
        db.database()
            .update("turn_evidence")
            .value("event_seq", DatabaseValue::Int64(300))
            .where_eq("evidence_kind", "compaction")
            .where_eq("segment_order", DatabaseValue::Int64(301))
            .execute(db.database())
            .await
            .expect("damage locator");
        assert!(
            db.compaction_checkpoint("prior-marker/policy")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn compaction_checkpoint_unknown_version_fails_closed_without_repair() {
        use bcode_session_models::{
            CompactionSynthesisCheckpoint as Checkpoint, SessionTracePayload,
        };
        let temp = tempfile::tempdir().expect("temp");
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, temp.path())
            .await
            .expect("open");
        let mut record = event(
            id,
            0,
            Checkpoint {
                version: 1,
                operation_key: "key".into(),
                host_payload: Some("opaque".into()),
            }
            .into_event_kind(0)
            .expect("kind"),
        );
        db.append_event(&record).await.expect("checkpoint");
        let SessionEventKind::TraceEvent { trace } = &mut record.kind else {
            panic!("trace")
        };
        let SessionTracePayload::ProviderEvent { detail, .. } = &mut trace.payload else {
            panic!("provider event")
        };
        *detail =
            Some("{\"version\":2,\"operation_key\":\"key\",\"host_payload\":\"opaque\"}".into());
        let payload = encode_session_event(&record).expect("encode future fixture");
        db.database()
            .update("events")
            .value("payload", payload.clone())
            .where_eq("event_seq", DatabaseValue::Int64(0))
            .execute(db.database())
            .await
            .expect("future fixture");
        assert!(db.compaction_checkpoint("key").await.is_err());
        let rows = db
            .database()
            .select("events")
            .columns(&["payload"])
            .where_eq("event_seq", DatabaseValue::Int64(0))
            .limit(1)
            .execute(db.database())
            .await
            .expect("preserved");
        assert_eq!(
            required_string(&rows[0], "payload").expect("payload"),
            payload
        );
    }

    async fn assert_compaction_restart_fences(
        db: &SessionDb,
        request: &crate::CompactionCheckpointRestart,
        template: &SessionEvent,
        checkpoint: &SessionEvent,
    ) {
        // All comparison failures occur inside the transaction and leave even retirement absent.
        for field in 0..4 {
            let mut stale = request.clone();
            match field {
                0 => stale.expected_checkpoint_sequence = 2,
                1 => stale.source[0].sha256 = "0".repeat(64),
                2 => stale.rejection.sha256 = "0".repeat(64),
                _ => {
                    stale.expected_prior_marker = Some(crate::CompactionEventIdentity {
                        sequence: 0,
                        sha256: "0".repeat(64),
                    });
                }
            }
            if let Ok(stale_events) = stale.events(template) {
                assert!(
                    db.restart_compaction_checkpoint(&stale, &stale_events)
                        .await
                        .is_err()
                );
            }
            assert_eq!(db.last_event_sequence().await.unwrap(), Some(2));
            assert_eq!(
                db.compaction_checkpoint("old").await.unwrap(),
                Some(checkpoint.clone())
            );
            assert!(
                db.compaction_checkpoint("replacement")
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    }

    async fn compaction_restart_fixture(
        db: &SessionDb,
        id: SessionId,
    ) -> (SessionEvent, crate::CompactionCheckpointRestart) {
        let source = event(
            id,
            0,
            SessionEventKind::SystemMessage {
                text: "source".into(),
            },
        );
        db.append_event(&source).await.unwrap();
        let checkpoint = event(
            id,
            1,
            bcode_session_models::CompactionSynthesisCheckpoint {
                version: 1,
                operation_key: "old".into(),
                host_payload: Some("consumed=2".into()),
            }
            .into_event_kind(0)
            .unwrap(),
        );
        db.append_event(&checkpoint).await.unwrap();
        let rejection = event(
            id,
            2,
            SessionEventKind::SystemMessage {
                text: "host-validated rejection".into(),
            },
        );
        db.append_event(&rejection).await.unwrap();
        let request = crate::CompactionCheckpointRestart {
            operation_key: "old".into(),
            expected_checkpoint_sequence: 1,
            expected_prior_marker: None,
            source: vec![crate::compaction_event_identity(&source).unwrap()],
            rejection: crate::compaction_event_identity(&rejection).unwrap(),
            expected_tail: None,
            replacement_key: "replacement".into(),
            replacement_payload: "fresh explicit allowance".into(),
            pointer_key: "discovery".into(),
            pointer_payload: "replacement".into(),
        };
        (checkpoint, request)
    }

    #[tokio::test]
    async fn durable_restart_can_select_history_appended_after_old_checkpoint() {
        let temp = tempfile::tempdir().unwrap();
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, temp.path())
            .await
            .unwrap();
        let (_, mut request) = compaction_restart_fixture(&db, id).await;
        let old_rejection = db.restart_event_at(&**db.db, 2).await.unwrap();
        let added = event(
            id,
            3,
            SessionEventKind::SystemMessage {
                text: "history appended after the old checkpoint".into(),
            },
        );
        db.append_event(&added).await.unwrap();
        request.source.extend([
            crate::compaction_event_identity(&old_rejection).unwrap(),
            crate::compaction_event_identity(&added).unwrap(),
        ]);
        let rejection = event(
            id,
            4,
            SessionEventKind::SystemMessage {
                text: "latest host-validated rejection".into(),
            },
        );
        db.append_event(&rejection).await.unwrap();
        request.rejection = crate::compaction_event_identity(&rejection).unwrap();
        let template = event(
            id,
            5,
            SessionEventKind::SystemMessage {
                text: String::new(),
            },
        );
        for case in 0..5 {
            let mut invalid = request.clone();
            match case {
                0 => {
                    invalid.source.remove(1);
                }
                1 => invalid.source[1].sha256 = "0".repeat(64),
                2 => invalid.source.push(invalid.rejection.clone()),
                3 => invalid.rejection.sequence = invalid.expected_checkpoint_sequence,
                _ => invalid.expected_checkpoint_sequence += 1,
            }
            if let Ok(events) = invalid.events(&template) {
                assert!(
                    db.restart_compaction_checkpoint(&invalid, &events)
                        .await
                        .is_err()
                );
            }
            assert_eq!(db.last_event_sequence().await.unwrap(), Some(4));
            assert!(
                db.compaction_checkpoint("replacement")
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        let events = request.events(&template).unwrap();
        let replacement = db
            .restart_compaction_checkpoint(&request, &events)
            .await
            .unwrap();
        assert_eq!(replacement.sequence, 7);
        assert_eq!(db.restart_event_at(&**db.db, 3).await.unwrap(), added);
        assert_eq!(
            db.restart_compaction_checkpoint(&request, &events)
                .await
                .unwrap(),
            replacement
        );
        assert_eq!(db.last_event_sequence().await.unwrap(), Some(8));
        drop(db);
        let reopened = SessionDb::open_turso_in_root(id, temp.path())
            .await
            .unwrap();
        assert_eq!(
            reopened
                .restart_compaction_checkpoint(&request, &events)
                .await
                .unwrap(),
            replacement
        );
        assert_eq!(reopened.last_event_sequence().await.unwrap(), Some(8));
    }

    #[tokio::test]
    async fn compaction_restart_is_atomic_and_retry_survives_reopen() {
        use bcode_session_models::CompactionSynthesisCheckpoint as Checkpoint;
        let temp = tempfile::tempdir().unwrap();
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, temp.path())
            .await
            .unwrap();
        let (checkpoint, request) = compaction_restart_fixture(&db, id).await;
        let template = event(
            id,
            3,
            SessionEventKind::SystemMessage {
                text: String::new(),
            },
        );
        let events = request.events(&template).unwrap();
        Box::pin(assert_compaction_restart_fences(
            &db,
            &request,
            &template,
            &checkpoint,
        ))
        .await;
        let terminal = event(
            id,
            3,
            SessionEventKind::ModelTurnFinished {
                turn_id: "owning-turn".into(),
                outcome: bcode_session_models::ModelTurnOutcome::Cancelled,
                message: None,
            },
        );
        db.append_event(&terminal).await.unwrap();
        assert!(
            db.restart_compaction_checkpoint(&request, &events)
                .await
                .is_err()
        );
        let mut request = request;
        request.expected_tail = Some(crate::compaction_event_identity(&terminal).unwrap());
        let template = event(
            id,
            4,
            SessionEventKind::SystemMessage {
                text: String::new(),
            },
        );
        let events = request.events(&template).unwrap();
        for field in 0..2 {
            let mut stale = request.clone();
            if field == 0 {
                stale.expected_tail.as_mut().unwrap().sha256 = "0".repeat(64);
            } else {
                stale.source[0].sha256 = "0".repeat(64);
            }
            let stale_events = stale.events(&template).unwrap();
            assert!(
                db.restart_compaction_checkpoint(&stale, &stale_events)
                    .await
                    .is_err()
            );
            assert_eq!(db.last_event_sequence().await.unwrap(), Some(3));
        }
        let replacement = db
            .restart_compaction_checkpoint(&request, &events)
            .await
            .unwrap();
        assert_eq!(replacement, events[2]);
        assert_eq!(
            db.last_event_sequence().await.unwrap(),
            Some(replacement.sequence + 1)
        );
        assert!(
            Checkpoint::from_event(&db.compaction_checkpoint("old").await.unwrap().unwrap())
                .unwrap()
                .unwrap()
                .host_payload
                .is_none()
        );
        assert_eq!(
            db.restart_event_at(db.database(), 1).await.unwrap(),
            checkpoint
        );
        drop(db);
        let db = SessionDb::open_existing_turso_in_root(id, temp.path())
            .await
            .unwrap();
        Box::pin(assert_compaction_restart_retry(&db, &request, &replacement)).await;
    }

    async fn assert_compaction_restart_retry(
        db: &SessionDb,
        request: &crate::CompactionCheckpointRestart,
        replacement: &SessionEvent,
    ) {
        let retry_template = event(
            replacement.session_id,
            replacement.sequence + 2,
            SessionEventKind::SystemMessage {
                text: String::new(),
            },
        );
        let retry_events = request.events(&retry_template).unwrap();
        assert_eq!(
            db.restart_compaction_checkpoint(request, &retry_events)
                .await
                .unwrap(),
            *replacement
        );
        let mut conflict = request.clone();
        conflict.replacement_payload = "extra allowance".into();
        let conflict_events = conflict.events(&retry_template).unwrap();
        assert!(
            db.restart_compaction_checkpoint(&conflict, &conflict_events)
                .await
                .is_err()
        );
        assert_eq!(
            db.last_event_sequence().await.unwrap(),
            Some(replacement.sequence + 1)
        );
    }

    #[tokio::test]
    async fn compaction_checkpoint_commit_is_atomic_and_rejects_stale_source() {
        use bcode_session_models::CompactionSynthesisCheckpoint as Checkpoint;
        let temp = tempfile::tempdir().expect("temp");
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, temp.path())
            .await
            .expect("open");
        let source = event(
            id,
            0,
            SessionEventKind::SystemMessage {
                text: "source".into(),
            },
        );
        db.append_event(&source).await.expect("source");
        db.append_event(&event(
            id,
            1,
            Checkpoint {
                version: 1,
                operation_key: "key".into(),
                host_payload: Some("v1:carry:consumed=2".into()),
            }
            .into_event_kind(0)
            .expect("kind"),
        ))
        .await
        .expect("carry");
        let tail = event(
            id,
            2,
            SessionEventKind::SystemMessage {
                text: "unconsumed tail".into(),
            },
        );
        db.append_event(&tail).await.expect("tail");
        let marker = event(
            id,
            3,
            SessionEventKind::ContextCompacted {
                summary: "final".into(),
                compacted_through_sequence: 0,
            },
        );
        let retirement = event(
            id,
            4,
            Checkpoint {
                version: 1,
                operation_key: "key".into(),
                host_payload: None,
            }
            .into_event_kind(0)
            .expect("kind"),
        );
        let mut request = crate::CompactionCheckpointCommit {
            diagnostic: None,
            operation_key: "key".into(),
            expected_checkpoint_sequence: 1,
            expected_prior_marker: None,
            source: vec![crate::compaction_event_identity(&source).expect("identity")],
            marker: marker.kind.clone(),
        };
        request.source[0].sha256 = "bad".into();
        assert!(
            db.commit_compaction_checkpoint(&request, &marker, &retirement)
                .await
                .is_err()
        );
        assert_eq!(db.last_event_sequence().await.expect("tail"), Some(2));
        request.source[0] = crate::compaction_event_identity(&source).expect("identity");
        let mut conflicting_retirement = retirement.clone();
        conflicting_retirement.sequence = marker.sequence;
        assert!(
            db.commit_compaction_checkpoint(&request, &marker, &conflicting_retirement)
                .await
                .is_err()
        );
        assert_eq!(
            db.last_event_sequence().await.expect("rollback tail"),
            Some(2)
        );
        db.commit_compaction_checkpoint(&request, &marker, &retirement)
            .await
            .expect("commit");
        assert_eq!(db.last_event_sequence().await.expect("tail"), Some(4));
        assert_compaction_committed(&db, marker, tail).await;
    }

    async fn assert_compaction_committed(db: &SessionDb, marker: SessionEvent, tail: SessionEvent) {
        use bcode_session_models::CompactionSynthesisCheckpoint as Checkpoint;
        let record = db
            .compaction_checkpoint("key")
            .await
            .expect("lookup")
            .expect("retirement");
        assert_eq!(record.sequence, 4);
        assert!(
            Checkpoint::from_event(&record)
                .expect("decode")
                .expect("record")
                .host_payload
                .is_none()
        );
        assert_eq!(
            db.model_context_events().await.expect("context"),
            vec![marker, tail]
        );
    }

    #[tokio::test]
    async fn exact_turn_evidence_survives_unrelated_history_and_restart() {
        let temp = tempfile::tempdir().expect("temp");
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, temp.path())
            .await
            .expect("open");
        db.append_event(&event(
            id,
            0,
            SessionEventKind::AssistantResponseSegment {
                turn_id: "target".into(),
                segment_id: "answer".into(),
                segment_order: 1,
                text: "exact output".into(),
            },
        ))
        .await
        .expect("output");
        db.append_event(&event(
            id,
            1,
            SessionEventKind::ModelTurnFinished {
                turn_id: "target".into(),
                outcome: bcode_session_models::ModelTurnOutcome::Completed,
                message: None,
            },
        ))
        .await
        .expect("terminal");
        for sequence in 2..302 {
            db.append_event(&event(
                id,
                sequence,
                SessionEventKind::ModelTurnFinished {
                    turn_id: format!("other-{sequence}"),
                    outcome: bcode_session_models::ModelTurnOutcome::Cancelled,
                    message: None,
                },
            ))
            .await
            .expect("unrelated terminal");
        }
        drop(db);
        let db = SessionDb::open_existing_turso_in_root(id, temp.path())
            .await
            .expect("reopen");
        let evidence = db.turn_evidence("target").await.expect("exact lookup");
        assert_eq!(
            evidence
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>(),
            vec![0, 1]
        );
        assert_eq!(
            db.turn_evidence("absent").await.expect("absent"),
            [] as [bcode_session_models::SessionEvent; 0]
        );
        switchy::database::schema::drop_index("idx_turn_evidence_sequence", "turn_evidence")
            .execute(db.database())
            .await
            .expect("remove index");
        assert!(matches!(
            db.turn_evidence("target").await,
            Err(SessionDbError::InvalidData(_))
        ));
        switchy::database::schema::create_index("idx_turn_evidence_sequence")
            .table("turn_evidence")
            .columns(vec!["turn_id", "evidence_kind", "event_seq"])
            .execute(db.database())
            .await
            .expect("restore fixture index");
        db.database()
            .delete("projection_checkpoints")
            .where_eq("projection_name", "turn_evidence")
            .execute(db.database())
            .await
            .expect("damage checkpoint");
        assert!(matches!(
            db.turn_evidence("target").await,
            Err(SessionDbError::ProjectionStale { .. })
        ));
    }

    #[tokio::test]
    async fn duplicate_turn_receipt_rolls_back_canonical_and_projection_updates() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        let admission = bcode_session_models::TurnAdmissionMetadata {
            origin: Some(bcode_session_models::TurnOrigin {
                producer: "test.producer".to_string(),
                correlation_id: None,
                display_label: None,
            }),
            idempotency_key: Some("same-key".to_string()),
            ..bcode_session_models::TurnAdmissionMetadata::default()
        };
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::UserMessage {
                client_id: ClientId::new(),
                text: "accepted".to_string(),
                admission: admission.clone(),
            },
        ))
        .await
        .expect("append accepted turn");

        db.append_event(&event(
            session_id,
            1,
            SessionEventKind::UserMessage {
                client_id: ClientId::new(),
                text: "duplicate".to_string(),
                admission,
            },
        ))
        .await
        .expect_err("duplicate receipt must roll back append");
        assert_eq!(
            db.last_event_sequence().await.expect("canonical tail"),
            Some(0)
        );
        let input_rows = db
            .database()
            .select("input_messages")
            .columns(&["event_seq"])
            .execute(db.database())
            .await
            .expect("input rows");
        assert_eq!(input_rows.len(), 1);
        for projection in MaterializedProjection::all() {
            assert_eq!(
                db.materialized_projection_checkpoint(*projection)
                    .await
                    .expect("projection checkpoint"),
                Some(0)
            );
        }
    }

    #[tokio::test]
    async fn invalid_compaction_does_not_advance_canonical_or_projected_state() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: Some("projection".to_string()),
                working_directory: temp_dir.path().to_path_buf(),
            },
        ))
        .await
        .expect("append projected event");
        let error = db
            .append_event(&event(
                session_id,
                1,
                SessionEventKind::ContextCompacted {
                    summary: "invalid".to_string(),
                    compacted_through_sequence: 2,
                },
            ))
            .await
            .expect_err("invalid compaction must roll back");
        assert!(matches!(
            error,
            SessionDbError::InvalidCompactionMarker { sequence: 1, .. }
        ));
        assert_eq!(db.last_event_sequence().await.expect("last"), Some(0));
        let state = db
            .database()
            .select("model_context_projection_state")
            .columns(&["last_event_seq"])
            .execute_first(db.database())
            .await
            .expect("projection state")
            .expect("projection state row");
        assert_eq!(required_i64(&state, "last_event_seq").expect("last"), 0);
    }

    #[tokio::test]
    async fn existing_open_and_reads_leave_database_and_sidecars_byte_identical() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("initialize session db");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: Some("read immutability".to_string()),
                working_directory: temp_dir.path().to_path_buf(),
            },
        ))
        .await
        .expect("append event");
        drop(db);
        let before = session_storage_files(temp_dir.path(), session_id);

        let reopened = SessionDb::open_existing_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open existing session");
        assert_eq!(reopened.last_event_sequence().await.expect("tail"), Some(0));
        assert_eq!(reopened.all_events().await.expect("history").len(), 1);
        assert_eq!(
            reopened
                .model_context_projection_status()
                .await
                .expect("projection status"),
            ModelContextProjectionStatus::Fresh { checkpoint: 0 }
        );
        drop(reopened);

        let after = session_storage_files(temp_dir.path(), session_id);
        assert_eq!(
            after, before,
            "existing open/read paths must not mutate DB or sidecars"
        );
    }

    #[tokio::test]
    async fn normal_existing_open_does_not_run_pending_projection_migrations() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("initialize session db");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::UserMessage {
                client_id: ClientId::new(),
                text: "projected".to_string(),
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
            },
        ))
        .await
        .expect("append projected event");
        db.database()
            .update("model_context_projection_state")
            .value("schema_version", DatabaseValue::Int64(1))
            .execute(db.database())
            .await
            .expect("set legacy projection version");
        drop(db);

        let reopened = SessionDb::open_existing_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open existing session without migration");
        assert_eq!(
            reopened
                .model_context_projection_status()
                .await
                .expect("projection status"),
            ModelContextProjectionStatus::Incompatible {
                actual: 1,
                expected: 3,
            }
        );
        let state = reopened
            .database()
            .select("model_context_projection_state")
            .columns(&["schema_version", "last_event_seq"])
            .where_eq("projection_id", MODEL_CONTEXT_PROJECTION_ID)
            .execute_first(reopened.database())
            .await
            .expect("projection query")
            .expect("projection row");
        assert_eq!(required_i64(&state, "schema_version").expect("schema"), 1);
        assert_eq!(required_i64(&state, "last_event_seq").expect("tail"), 0);
    }

    async fn create_legacy_crash_fixture(root: &Path) -> SessionId {
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, root)
            .await
            .expect("open crash fixture");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::AssistantMessage {
                text: "survives migration crash".to_owned(),
            },
        ))
        .await
        .expect("append crash fixture event");
        db.database()
            .update("session_storage_contract")
            .value(
                "writer_epoch",
                DatabaseValue::Int64(i64::from(LEGACY_SESSION_STORAGE_WRITER_EPOCH)),
            )
            .execute(db.database())
            .await
            .expect("downgrade crash fixture writer epoch");
        drop(db);
        session_id
    }

    fn run_migration_crash_child(root: &Path, session_id: SessionId, phase: &str) {
        let status =
            std::process::Command::new(std::env::current_exe().expect("current test binary"))
                .args([
                    "--exact",
                    "db::tests::migration_crash_helper",
                    "--ignored",
                    "--nocapture",
                ])
                .env("BCODE_MIGRATION_CRASH_ROOT", root)
                .env("BCODE_MIGRATION_CRASH_SESSION_ID", session_id.to_string())
                .env("BCODE_MIGRATION_CRASH_PHASE", phase)
                .status()
                .expect("run migration crash child");
        assert!(!status.success(), "crash helper must terminate abnormally");
    }

    #[tokio::test]
    #[ignore = "subprocess helper for migration_crash_boundaries_reclassify_durably"]
    async fn migration_crash_helper() {
        let root = std::env::var_os("BCODE_MIGRATION_CRASH_ROOT")
            .map(std::path::PathBuf::from)
            .expect("crash root");
        let session_id = std::env::var("BCODE_MIGRATION_CRASH_SESSION_ID")
            .expect("crash session id")
            .parse::<SessionId>()
            .expect("valid crash session id");
        let _phase = std::env::var("BCODE_MIGRATION_CRASH_PHASE").expect("crash phase");
        let maintenance = crate::lease::acquire_session_maintenance_guard(&root, session_id)
            .expect("maintenance guard");
        let write =
            crate::lease::acquire_maintenance_session_write_lock(&maintenance, &root, session_id)
                .expect("write guard");
        SessionDb::migrate_turso_in_root_observed(
            session_id,
            &root,
            &maintenance,
            &write,
            MetricsRegistry::disabled(),
            None,
        )
        .await
        .expect("migration crash phase must abort first");
    }

    #[tokio::test]
    async fn migration_crash_boundaries_reclassify_durably() {
        for phase in [
            "before_transaction",
            "transaction_start",
            "normalization",
            "projection_rebuild",
            "final_validation",
            "before_epoch_update",
            "after_epoch_update_before_commit",
            "during_transaction",
            "after_commit",
            "post_commit_checkpoint",
        ] {
            let temp_dir = tempfile::tempdir().expect("temp dir");
            let session_id = create_legacy_crash_fixture(temp_dir.path()).await;
            run_migration_crash_child(temp_dir.path(), session_id, phase);

            let reopened = SessionDb::open_existing_turso_in_root(session_id, temp_dir.path())
                .await
                .expect("reopen after migration crash");
            match phase {
                "before_transaction"
                | "transaction_start"
                | "normalization"
                | "projection_rebuild"
                | "final_validation"
                | "before_epoch_update"
                | "after_epoch_update_before_commit"
                | "during_transaction" => {
                    assert!(matches!(
                        reopened
                            .storage_compatibility()
                            .await
                            .expect("classify interrupted migration"),
                        SessionStorageCompatibility::KnownLegacy { .. }
                    ));
                    assert_eq!(
                        reopened.storage_writer_epoch().await.expect("writer epoch"),
                        u64::from(LEGACY_SESSION_STORAGE_WRITER_EPOCH)
                    );
                    drop(reopened);
                    let maintenance = crate::lease::acquire_session_maintenance_guard(
                        temp_dir.path(),
                        session_id,
                    )
                    .expect("retry maintenance guard");
                    let write = crate::lease::acquire_maintenance_session_write_lock(
                        &maintenance,
                        temp_dir.path(),
                        session_id,
                    )
                    .expect("retry write guard");
                    let retried = SessionDb::migrate_turso_in_root(
                        session_id,
                        temp_dir.path(),
                        &maintenance,
                        &write,
                    )
                    .await
                    .expect("retry interrupted migration");
                    retried
                        .validate_write_readiness()
                        .await
                        .expect("retried migration is write ready");
                }
                "after_commit" | "post_commit_checkpoint" => {
                    assert!(matches!(
                        reopened
                            .storage_compatibility()
                            .await
                            .expect("classify committed migration"),
                        SessionStorageCompatibility::Current { .. }
                    ));
                    reopened
                        .validate_write_readiness()
                        .await
                        .expect("committed migration remains write ready");
                }
                _ => unreachable!("fixed crash phase"),
            }
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn explicit_legacy_model_context_migration_is_atomic() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: None,
                working_directory: temp_dir.path().to_path_buf(),
            },
        ))
        .await
        .expect("append canonical session creation");
        db.append_event(&event(
            session_id,
            1,
            SessionEventKind::UserMessage {
                client_id: ClientId::new(),
                text: "projected".to_string(),
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
            },
        ))
        .await
        .expect("append projected event");
        db.database()
            .update("session_storage_contract")
            .value(
                "writer_epoch",
                DatabaseValue::Int64(i64::from(LEGACY_SESSION_STORAGE_WRITER_EPOCH)),
            )
            .where_eq("contract_id", SESSION_STORAGE_CONTRACT_ID)
            .execute(db.database())
            .await
            .expect("set legacy writer epoch");
        db.database()
            .update("model_context_projection_state")
            .value("schema_version", DatabaseValue::Int64(1))
            .execute(db.database())
            .await
            .expect("set legacy version");
        insert_event(
            db.database(),
            &event(
                session_id,
                2,
                SessionEventKind::AssistantMessage {
                    text: "canonical tail".to_string(),
                },
            ),
            None,
        )
        .await
        .expect("append canonical tail without model-context projection");
        let tail_event = event(
            session_id,
            2,
            SessionEventKind::AssistantMessage {
                text: "canonical tail".to_string(),
            },
        );
        project_event(db.database(), &tail_event, true)
            .await
            .expect("project non-model read models");
        project_context_occupancy_row(db.database(), &tail_event)
            .await
            .expect("project occupancy read model");
        upsert_projection_checkpoints(db.database(), MaterializedProjection::all(), &tail_event)
            .await
            .expect("checkpoint non-model read models");
        let canonical_columns = [
            "event_seq",
            "event_type",
            "schema_version",
            "created_at_ms",
            "causation_id",
            "correlation_id",
            "payload",
        ];
        let canonical_before = db
            .database()
            .select("events")
            .columns(&canonical_columns)
            .execute(db.database())
            .await
            .expect("canonical rows before migration");
        let payload_hashes_before = canonical_before
            .iter()
            .map(|row| {
                let payload = required_string(row, "payload").expect("canonical payload");
                hex::encode(sha2::Sha256::digest(payload.as_bytes()))
            })
            .collect::<Vec<_>>();
        drop(db);

        let maintenance =
            crate::lease::acquire_session_maintenance_guard(temp_dir.path(), session_id)
                .expect("maintenance guard");
        let write = crate::lease::acquire_maintenance_session_write_lock(
            &maintenance,
            temp_dir.path(),
            session_id,
        )
        .expect("write guard");
        let migrated =
            SessionDb::migrate_turso_in_root(session_id, temp_dir.path(), &maintenance, &write)
                .await
                .expect("explicitly migrate session db");
        assert_eq!(
            migrated
                .storage_writer_epoch()
                .await
                .expect("migrated writer epoch"),
            u64::from(CURRENT_SESSION_STORAGE_WRITER_EPOCH)
        );
        assert_eq!(
            migrated
                .model_context_projection_status()
                .await
                .expect("projection status"),
            ModelContextProjectionStatus::Fresh { checkpoint: 2 }
        );
        let context = migrated
            .model_context_events()
            .await
            .expect("migrated context");
        assert_eq!(context.len(), 2);
        assert_eq!(context[1].sequence, 2);
        let canonical_after = migrated
            .database()
            .select("events")
            .columns(&canonical_columns)
            .execute(migrated.database())
            .await
            .expect("canonical rows after migration");
        assert_eq!(canonical_after, canonical_before);
        let payload_hashes_after = canonical_after
            .iter()
            .map(|row| {
                let payload = required_string(row, "payload").expect("canonical payload");
                hex::encode(sha2::Sha256::digest(payload.as_bytes()))
            })
            .collect::<Vec<_>>();
        assert_eq!(payload_hashes_after, payload_hashes_before);
        validate_all_projection_checkpoints_at_tail(migrated.database(), Some(2))
            .await
            .expect("all projection checkpoints at canonical tail");

        drop(migrated);
        let reopened = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("reopen migrated session db");
        assert_eq!(
            reopened
                .model_context_projection_status()
                .await
                .expect("projection status after reopen"),
            ModelContextProjectionStatus::Fresh { checkpoint: 2 }
        );
    }

    #[tokio::test]
    async fn explicit_migration_refuses_malformed_canonical_history_without_mutation() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::UserMessage {
                client_id: ClientId::new(),
                text: "canonical".to_string(),
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
            },
        ))
        .await
        .expect("append canonical event");
        db.database()
            .update("session_storage_contract")
            .value(
                "writer_epoch",
                DatabaseValue::Int64(i64::from(LEGACY_SESSION_STORAGE_WRITER_EPOCH)),
            )
            .where_eq("contract_id", SESSION_STORAGE_CONTRACT_ID)
            .execute(db.database())
            .await
            .expect("set legacy writer epoch");
        db.database()
            .update("model_context_projection_state")
            .value("schema_version", DatabaseValue::Int64(1))
            .execute(db.database())
            .await
            .expect("set legacy projection schema");
        db.database()
            .update("events")
            .value("payload", "{not-valid-json")
            .where_eq("event_seq", seq_to_value(0))
            .execute(db.database())
            .await
            .expect("corrupt canonical payload");
        drop(db);

        let maintenance =
            crate::lease::acquire_session_maintenance_guard(temp_dir.path(), session_id)
                .expect("maintenance guard");
        let write = crate::lease::acquire_maintenance_session_write_lock(
            &maintenance,
            temp_dir.path(),
            session_id,
        )
        .expect("write guard");
        SessionDb::migrate_turso_in_root(session_id, temp_dir.path(), &maintenance, &write)
            .await
            .expect_err("malformed canonical history must reject migration");
        drop(write);
        drop(maintenance);

        let reopened = SessionDb::open_existing_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("reopen rejected migration");
        assert_eq!(
            reopened.storage_writer_epoch().await.expect("writer epoch"),
            u64::from(LEGACY_SESSION_STORAGE_WRITER_EPOCH)
        );
        assert!(matches!(
            reopened
                .model_context_projection_status()
                .await
                .expect("projection status"),
            ModelContextProjectionStatus::Incompatible { actual: 1, .. }
        ));
        reopened
            .all_events_strict()
            .await
            .expect_err("malformed canonical payload must remain visible");
    }

    #[tokio::test]
    async fn deterministic_migration_faults_roll_back_every_transaction_phase() {
        for fault in [
            MigrationFaultPhase::CanonicalDecode,
            MigrationFaultPhase::Projection,
            MigrationFaultPhase::FinalValidation,
            MigrationFaultPhase::Receipt,
            MigrationFaultPhase::WriterEpochFinalization,
        ] {
            let temp_dir = tempfile::tempdir().expect("temp dir");
            let session_id = SessionId::new();
            let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
                .await
                .expect("open session db");
            db.append_event(&event(
                session_id,
                0,
                SessionEventKind::AssistantMessage {
                    text: "fault fixture".to_owned(),
                },
            ))
            .await
            .expect("append fixture event");
            db.database()
                .update("session_storage_contract")
                .value(
                    "writer_epoch",
                    DatabaseValue::Int64(i64::from(LEGACY_SESSION_STORAGE_WRITER_EPOCH)),
                )
                .where_eq("contract_id", SESSION_STORAGE_CONTRACT_ID)
                .execute(db.database())
                .await
                .expect("set legacy writer epoch");
            drop(db);
            tokio::time::sleep(Duration::from_millis(50)).await;
            let storage_before = session_storage_files(temp_dir.path(), session_id);
            let maintenance =
                crate::lease::acquire_session_maintenance_guard(temp_dir.path(), session_id)
                    .expect("maintenance guard");
            let write = crate::lease::acquire_maintenance_session_write_lock(
                &maintenance,
                temp_dir.path(),
                session_id,
            )
            .expect("write guard");

            assert!(matches!(
                SessionDb::migrate_turso_in_root_observed_with_fault(
                    session_id,
                    temp_dir.path(),
                    &maintenance,
                    &write,
                    MetricsRegistry::disabled(),
                    None,
                    None,
                    test_migration_policy_callbacks(),
                    fault,
                )
                .await,
                Err(SessionDbError::MigrationHistoryIncompatible { ref reason })
                    if reason.contains("injected migration fault")
            ));
            // Check preservation at settlement, before releasing exclusive ownership.
            assert_eq!(
                session_storage_files(temp_dir.path(), session_id),
                storage_before,
                "fault {fault:?} must roll back every storage byte"
            );
            drop(write);
            drop(maintenance);
            let reopened = SessionDb::open_existing_turso_in_root(session_id, temp_dir.path())
                .await
                .expect("reopen rolled-back store");
            assert_eq!(
                reopened.storage_writer_epoch().await.expect("writer epoch"),
                u64::from(LEGACY_SESSION_STORAGE_WRITER_EPOCH),
                "fault {fault:?} must not finalize writer epoch"
            );
            assert!(
                reopened
                    .database()
                    .select("session_migration_receipts")
                    .columns(&["operation_id"])
                    .execute_first(reopened.database())
                    .await
                    .expect("receipt query")
                    .is_none(),
                "fault {fault:?} must not commit a receipt"
            );
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn failed_explicit_migration_preserves_projection_and_writer_contract() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: None,
                working_directory: temp_dir.path().to_path_buf(),
            },
        ))
        .await
        .expect("append canonical session creation");
        db.append_event(&event(
            session_id,
            1,
            SessionEventKind::UserMessage {
                client_id: ClientId::new(),
                text: "projected".to_string(),
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
            },
        ))
        .await
        .expect("append projected event");
        db.database()
            .update("session_storage_contract")
            .value(
                "writer_epoch",
                DatabaseValue::Int64(i64::from(LEGACY_SESSION_STORAGE_WRITER_EPOCH)),
            )
            .where_eq("contract_id", SESSION_STORAGE_CONTRACT_ID)
            .execute(db.database())
            .await
            .expect("set legacy writer epoch");
        db.database()
            .update("model_context_projection_state")
            .value("schema_version", DatabaseValue::Int64(1))
            .execute(db.database())
            .await
            .expect("set legacy projection schema");
        insert_event(
            db.database(),
            &event(
                session_id,
                3,
                SessionEventKind::AssistantMessage {
                    text: "gapped tail".to_string(),
                },
            ),
            None,
        )
        .await
        .expect("insert gapped canonical tail");
        drop(db);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let storage_before = session_storage_files(temp_dir.path(), session_id);

        let maintenance =
            crate::lease::acquire_session_maintenance_guard(temp_dir.path(), session_id)
                .expect("maintenance guard");
        let write = crate::lease::acquire_maintenance_session_write_lock(
            &maintenance,
            temp_dir.path(),
            session_id,
        )
        .expect("write guard");
        assert!(matches!(
            SessionDb::migrate_turso_in_root(session_id, temp_dir.path(), &maintenance, &write)
                .await
                .expect_err("gapped migration must fail"),
            SessionDbError::InvalidCanonicalSequence {
                expected: 2,
                actual: 3
            }
        ));
        assert_eq!(
            session_storage_files(temp_dir.path(), session_id),
            storage_before,
            "failed migration must preserve every session storage file byte-for-byte"
        );
        drop(write);
        drop(maintenance);

        let reopened = SessionDb::open_existing_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("reopen failed migration");
        assert_eq!(
            reopened.storage_writer_epoch().await.expect("writer epoch"),
            u64::from(LEGACY_SESSION_STORAGE_WRITER_EPOCH)
        );
        let state = reopened
            .database()
            .select("model_context_projection_state")
            .columns(&["schema_version", "last_event_seq"])
            .where_eq("projection_id", MODEL_CONTEXT_PROJECTION_ID)
            .execute_first(reopened.database())
            .await
            .expect("projection query")
            .expect("projection state");
        assert_eq!(required_i64(&state, "schema_version").expect("schema"), 1);
        assert_eq!(required_i64(&state, "last_event_seq").expect("tail"), 1);
        assert_eq!(
            reopened
                .all_events_strict()
                .await
                .expect("canonical history")
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>(),
            vec![0, 1, 3]
        );
        assert!(
            reopened
                .database()
                .select(SESSION_MIGRATIONS_TABLE)
                .columns(&["id"])
                .where_eq("id", "029_session_compatibility_issues")
                .execute_first(reopened.database())
                .await
                .expect("migration ledger query")
                .is_some(),
            "failed migration must preserve the prior migration ledger"
        );
    }

    #[tokio::test]
    async fn incompatible_or_corrupt_model_context_projection_is_visible() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::UserMessage {
                client_id: ClientId::new(),
                text: "projected".to_string(),
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
            },
        ))
        .await
        .expect("append projected event");

        db.database()
            .update("model_context_projection_state")
            .value("schema_version", DatabaseValue::Int64(1))
            .execute(db.database())
            .await
            .expect("set incompatible version");
        assert!(matches!(
            db.model_context_events()
                .await
                .expect_err("incompatible version must surface"),
            SessionDbError::ModelContextProjectionVersion {
                actual: 1,
                expected: 3,
            }
        ));

        db.database()
            .update("model_context_projection_state")
            .value(
                "schema_version",
                DatabaseValue::Int64(i64::from(MODEL_CONTEXT_PROJECTION_SCHEMA_VERSION)),
            )
            .execute(db.database())
            .await
            .expect("restore version");
        db.database()
            .update("model_context_entries")
            .value("event_type", "assistant_message")
            .where_eq("event_seq", seq_to_value(0))
            .execute(db.database())
            .await
            .expect("corrupt entry identity");
        assert!(matches!(
            db.model_context_events()
                .await
                .expect_err("corrupt entry must surface"),
            SessionDbError::InvalidRow { .. }
        ));
    }

    #[tokio::test]
    async fn stale_model_context_projection_is_visible_and_never_falls_back() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: Some("projection".to_string()),
                working_directory: temp_dir.path().to_path_buf(),
            },
        ))
        .await
        .expect("append projected event");
        insert_event(
            db.database(),
            &event(
                session_id,
                1,
                SessionEventKind::UserMessage {
                    client_id: ClientId::new(),
                    text: "unprojected tail".to_string(),
                    admission: bcode_session_models::TurnAdmissionMetadata::default(),
                },
            ),
            None,
        )
        .await
        .expect("append canonical tail only");

        let error = db
            .model_context_events()
            .await
            .expect_err("stale projection must be visible");
        assert!(matches!(
            error,
            SessionDbError::ModelContextProjectionStale {
                checkpoint: 0,
                expected: 1
            }
        ));
    }

    #[tokio::test]
    async fn uncompacted_model_context_is_not_limited_by_event_count_or_irrelevant_history() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        let tx = db.database().begin_transaction().await.expect("begin");

        for sequence in 0..513 {
            insert_event(
                &*tx,
                &event(
                    session_id,
                    sequence,
                    SessionEventKind::UserMessage {
                        client_id: ClientId::new(),
                        text: format!("semantic-{sequence}"),
                        admission: bcode_session_models::TurnAdmissionMetadata::default(),
                    },
                ),
                None,
            )
            .await
            .expect("insert semantic event");
        }
        for sequence in 513..8_706 {
            insert_event(
                &*tx,
                &event(
                    session_id,
                    sequence,
                    SessionEventKind::SessionCreated {
                        origin: None,
                        name: Some(format!("irrelevant-{sequence}")),
                        working_directory: temp_dir.path().to_path_buf(),
                    },
                ),
                None,
            )
            .await
            .expect("insert irrelevant event");
        }
        insert_event(
            &*tx,
            &event(
                session_id,
                8_706,
                SessionEventKind::AssistantMessage {
                    text: "newest semantic event".to_string(),
                },
            ),
            None,
        )
        .await
        .expect("insert newest semantic event");
        tx.commit().await.expect("commit");
        assert!(matches!(
            db.model_context_events()
                .await
                .expect_err("normal context read must not scan canonical events"),
            SessionDbError::ProjectionStale {
                projection: "model_context",
                checkpoint: None,
                expected: 8_706
            }
        ));

        assert_eq!(
            reindex_model_context_for_test(&db, temp_dir.path(), session_id).await,
            8_707
        );
        let events = db.model_context_events().await.expect("projected context");
        assert_eq!(events.len(), 514);
        assert_eq!(events.first().map(|event| event.sequence), Some(0));
        assert_eq!(events.last().map(|event| event.sequence), Some(8_706));
    }

    #[tokio::test]
    async fn context_occupancy_projection_reconciles_requests_and_boundaries() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");

        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::ModelChanged {
                provider: "provider".to_string(),
                model: "model".to_string(),
                selection_source: bcode_session_models::ModelSelectionSource::UserExplicit,
                external_auth_binding: None,
                account_reference: None,
                execution_fingerprint: None,
            },
        ))
        .await
        .expect("append model boundary");
        db.append_event(&request_context_event(session_id, 1))
            .await
            .expect("append estimate");
        let occupancy = db
            .current_context_occupancy()
            .await
            .expect("occupancy")
            .expect("estimate should project");
        assert_eq!(occupancy.observation_sequence, 1);

        db.append_event(&event(
            session_id,
            2,
            SessionEventKind::ContextCompacted {
                summary: "summary".to_string(),
                compacted_through_sequence: 1,
            },
        ))
        .await
        .expect("append compaction boundary");
        assert_eq!(
            db.current_context_occupancy().await.expect("occupancy"),
            None
        );
    }

    #[tokio::test]
    async fn explicit_schema_v3_context_occupancy_migration_resets_incompatible_derived_state() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::ModelChanged {
                provider: "provider".to_string(),
                model: "model".to_string(),
                selection_source: bcode_session_models::ModelSelectionSource::UserExplicit,
                external_auth_binding: None,
                account_reference: None,
                execution_fingerprint: None,
            },
        ))
        .await
        .expect("append model boundary");
        db.database()
            .update("context_occupancy_projection")
            .value("schema_version", DatabaseValue::Int32(3))
            .value(
                "occupancy_json",
                r#"{"context_epoch":0,"observation_sequence":1,"snapshot":{"invocation":{},"context_through_sequence":0}}"#,
            )
            .where_eq("projection_id", CONTEXT_OCCUPANCY_PROJECTION_ID)
            .execute(db.database())
            .await
            .expect("install schema v3 occupancy");
        db.database()
            .delete(SESSION_MIGRATIONS_TABLE)
            .where_eq("id", "024_reset_request_context_occupancy_projection")
            .execute(db.database())
            .await
            .expect("mark compatibility migration pending");
        drop(db);

        let maintenance =
            crate::lease::acquire_session_maintenance_guard(temp_dir.path(), session_id)
                .expect("maintenance guard");
        let write = crate::lease::acquire_maintenance_session_write_lock(
            &maintenance,
            temp_dir.path(),
            session_id,
        )
        .expect("write guard");
        let db =
            SessionDb::migrate_turso_in_root(session_id, temp_dir.path(), &maintenance, &write)
                .await
                .expect("explicitly migrate legacy session db");
        assert_eq!(db.current_context_epoch().await.expect("context epoch"), 0);
        assert_eq!(
            db.current_context_occupancy().await.expect("occupancy"),
            None
        );

        db.append_event(&request_context_event(session_id, 1))
            .await
            .expect("append current usage");
        assert!(
            db.current_context_occupancy()
                .await
                .expect("current occupancy")
                .is_some()
        );
    }

    #[tokio::test]
    async fn malformed_compaction_marker_surfaces_an_error_without_mutation() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        db.database()
            .insert("events")
            .value("event_seq", seq_to_value(0))
            .value("event_type", "context_compacted")
            .value(
                "schema_version",
                DatabaseValue::Int32(i32::from(CURRENT_SESSION_EVENT_SCHEMA_VERSION)),
            )
            .value("created_at_ms", seq_to_value(1))
            .value("payload", "{not valid json")
            .execute(db.database())
            .await
            .expect("insert malformed marker");

        let error = db
            .model_context_events()
            .await
            .expect_err("malformed marker must not be ignored");
        assert!(matches!(
            error,
            SessionDbError::ProjectionStale {
                projection: "model_context",
                checkpoint: None,
                expected: 0
            }
        ));
        assert_eq!(
            db.last_event_sequence().await.expect("last sequence"),
            Some(0)
        );
    }

    #[tokio::test]
    async fn model_context_read_uses_projection_without_replay_or_mutation() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::UserMessage {
                client_id: ClientId::new(),
                text: "projected context".to_string(),
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
            },
        ))
        .await
        .expect("append projected event");

        db.database()
            .update("events")
            .value("payload", "corrupt canonical payload")
            .where_eq("event_seq", seq_to_value(0))
            .execute(db.database())
            .await
            .expect("corrupt canonical payload after projection");
        let projection_state_before = db
            .database()
            .select("model_context_projection_state")
            .columns(&["schema_version", "last_event_seq"])
            .where_eq("projection_id", MODEL_CONTEXT_PROJECTION_ID)
            .execute_first(db.database())
            .await
            .expect("projection state query")
            .expect("projection state");
        let canonical_payload_before = db
            .database()
            .select("events")
            .columns(&["payload"])
            .where_eq("event_seq", seq_to_value(0))
            .execute_first(db.database())
            .await
            .expect("canonical event query")
            .expect("canonical event");

        let context = db.model_context_events().await.expect("projected context");

        assert!(context.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::UserMessage { text, .. } if text == "projected context"
        )));
        let projection_state_after = db
            .database()
            .select("model_context_projection_state")
            .columns(&["schema_version", "last_event_seq"])
            .where_eq("projection_id", MODEL_CONTEXT_PROJECTION_ID)
            .execute_first(db.database())
            .await
            .expect("projection state query")
            .expect("projection state");
        let canonical_payload_after = db
            .database()
            .select("events")
            .columns(&["payload"])
            .where_eq("event_seq", seq_to_value(0))
            .execute_first(db.database())
            .await
            .expect("canonical event query")
            .expect("canonical event");
        assert_eq!(projection_state_after, projection_state_before);
        assert_eq!(canonical_payload_after, canonical_payload_before);
    }

    #[tokio::test]
    async fn model_context_events_start_at_latest_compaction() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");

        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::UserMessage {
                client_id: ClientId::new(),
                text: "old".to_string(),
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
            },
        ))
        .await
        .expect("append old event");
        db.append_event(&event(
            session_id,
            1,
            SessionEventKind::ContextCompacted {
                summary: "summary".to_string(),
                compacted_through_sequence: 1,
            },
        ))
        .await
        .expect("append compaction");
        db.append_event(&event(
            session_id,
            2,
            SessionEventKind::UserMessage {
                client_id: ClientId::new(),
                text: "new".to_string(),
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
            },
        ))
        .await
        .expect("append new event");

        let events = db.model_context_events().await.expect("model context");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].sequence, 1);
        assert_eq!(events[1].sequence, 2);
    }

    #[tokio::test]
    async fn transcript_window_query_uses_bounded_latest_projection_rows() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");

        for sequence in 0..5 {
            db.append_event(&event(
                session_id,
                sequence,
                SessionEventKind::AssistantMessage {
                    text: format!("message {sequence}"),
                },
            ))
            .await
            .expect("append event");
        }

        let items = db
            .transcript_items_for_latest_window(2, 3, usize::MAX)
            .await
            .expect("transcript window items");
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].event_seq_start, 2);
        assert_eq!(items[1].event_seq_start, 3);
        assert_eq!(items[2].event_seq_start, 4);
        assert_eq!(
            db.first_event_sequence().await.expect("first sequence"),
            Some(0)
        );
        assert_eq!(
            db.last_event_sequence().await.expect("last sequence"),
            Some(4)
        );
    }

    #[tokio::test]
    async fn artifact_reference_updates_preserve_other_artifacts_and_keys() {
        let temp = tempfile::tempdir().expect("temp");
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, temp.path())
            .await
            .expect("open");
        let mut artifact = bcode_session_models::ToolArtifact {
            artifact_id: "first".to_owned(),
            producer_plugin_id: "fixture".to_owned(),
            schema: "fixture".to_owned(),
            schema_version: 1,
            tool_call_id: None,
            title: None,
            metadata: serde_json::Value::Null,
            refs: vec![bcode_session_models::ToolArtifactRef {
                key: "recording".to_owned(),
                storage_uri: Some("file:///first".to_owned()),
                content_type: None,
                byte_len: Some(10),
                metadata: None,
            }],
        };
        project_artifact_references(db.database(), 1, &artifact)
            .await
            .expect("first");
        artifact.refs[0].key = "clean".to_owned();
        project_artifact_references(db.database(), 2, &artifact)
            .await
            .expect("second key");
        artifact.artifact_id = "second".to_owned();
        project_artifact_references(db.database(), 3, &artifact)
            .await
            .expect("second artifact");
        artifact.refs[0].byte_len = Some(20);
        project_artifact_references(db.database(), 4, &artifact)
            .await
            .expect("update");
        let rows = db
            .database()
            .select("artifact_references")
            .execute(db.database())
            .await
            .expect("rows");
        assert_eq!(rows.len(), 3);
        drop(db);
        let reopened = SessionDb::open_turso_in_root(id, temp.path())
            .await
            .expect("reopen");
        let rows = reopened
            .database()
            .select("artifact_references")
            .execute(reopened.database())
            .await
            .expect("rows");
        assert_eq!(rows.len(), 3);
    }

    #[tokio::test]
    async fn artifact_sweep_high_water_excludes_new_finalizations() {
        let root = tempfile::tempdir().expect("root");
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, root.path())
            .await
            .expect("db");
        db.append_event(&event(
            id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: None,
                working_directory: root.path().to_path_buf(),
            },
        ))
        .await
        .expect("created");
        for sequence in 0..2 {
            if sequence == 1 {
                db.append_event(&event(
                    id,
                    1,
                    SessionEventKind::SystemMessage {
                        text: "later".into(),
                    },
                ))
                .await
                .expect("later");
            }
            db.database()
                .insert("artifact_references")
                .value("artifact_id", format!("artifact-{sequence}"))
                .value("reference_key", "recording")
                .value("producer_plugin_id", "fixture")
                .value("schema", "fixture")
                .value("schema_version", 1)
                .value("complete", true)
                .value("availability", "complete")
                .value("finalized_event_seq", sequence)
                .execute(db.database())
                .await
                .expect("reference");
        }
        let first = db
            .artifact_maintenance_page_through(None, 0)
            .await
            .expect("captured sweep");
        assert_eq!(first, vec![("artifact-0".into(), "recording".into())]);
        assert_eq!(
            db.artifact_maintenance_page_through(Some(("artifact-0", "recording")), 0)
                .await
                .expect("sweep done"),
            [] as [(std::string::String, std::string::String); 0]
        );
        assert_eq!(
            db.artifact_maintenance_page_through(None, 1)
                .await
                .expect("next sweep")
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn artifact_maintenance_pagination_covers_shared_ids_without_duplicates() {
        let root = tempfile::tempdir().expect("root");
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, root.path())
            .await
            .expect("database");
        db.append_event(&event(
            id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: None,
                working_directory: root.path().to_path_buf(),
            },
        ))
        .await
        .expect("created");
        for index in 0..40 {
            db.database()
                .insert("artifact_references")
                .value("artifact_id", format!("artifact-{}", index / 20))
                .value("reference_key", format!("ref-{index:03}"))
                .value("producer_plugin_id", "fixture")
                .value("schema", "fixture")
                .value("schema_version", 1)
                .value("complete", true)
                .value("availability", "complete")
                .value("finalized_event_seq", 0)
                .execute(db.database())
                .await
                .expect("reference");
        }
        let mut found = Vec::new();
        loop {
            let page = db
                .artifact_maintenance_page(
                    found
                        .last()
                        .map(|(a, r): &(String, String)| (a.as_str(), r.as_str())),
                )
                .await
                .expect("page");
            assert!(page.len() <= 16);
            if page.is_empty() {
                break;
            }
            found.extend(page);
        }
        assert_eq!(found.len(), 40);
        assert!(found.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[tokio::test]
    async fn finalized_artifact_lookup_rejects_unsupported_storage_before_projection_access() {
        let root = tempfile::tempdir().expect("root");
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, root.path())
            .await
            .expect("database");
        for epoch in [
            0,
            CURRENT_SESSION_STORAGE_WRITER_EPOCH - 1,
            CURRENT_SESSION_STORAGE_WRITER_EPOCH + 1,
        ] {
            db.database()
                .update("session_storage_contract")
                .value("writer_epoch", i64::from(epoch))
                .where_eq("contract_id", SESSION_STORAGE_CONTRACT_ID)
                .execute(db.database())
                .await
                .expect("fixture epoch");
            let error = db
                .finalized_artifact_reference("missing", "recording")
                .await
                .expect_err("unsupported");
            assert!(
                matches!(error, SessionDbError::WriterIncompatible { actual: Some(actual), .. } if actual == u64::from(epoch))
            );
            assert_eq!(
                db.storage_writer_epoch().await.expect("unchanged"),
                u64::from(epoch)
            );
        }
        db.database()
            .delete("session_storage_contract")
            .execute(db.database())
            .await
            .expect("remove fixture contract");
        assert!(matches!(
            db.finalized_artifact_reference("missing", "recording")
                .await,
            Err(SessionDbError::WriterIncompatible { .. })
        ));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn capability_artifact_compresses_through_verified_maintenance() {
        let root = tempfile::tempdir().expect("root");
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, root.path())
            .await
            .expect("database");
        let invocation = "a".repeat(64);
        let artifact = "b".repeat(64);
        let artifact_root = root.path().join("session-artifacts").join(id.to_string());
        let parent = artifact_root.join("invocation-artifacts").join(&invocation);
        std::fs::create_dir_all(&parent).expect("directory");
        let path = parent.join(format!("{artifact}.bin"));
        let bytes = b"terminal output\n".repeat(100_000);
        std::fs::write(&path, &bytes).expect("raw");
        db.append_event(&event(id, 0, SessionEventKind::ToolInvocationResultRecorded {
            record: bcode_session_models::ToolInvocationResultRecord {
                invocation_id: "fixture".into(), model_output: "done".into(), is_error: false,
                presentation: None, content: vec![], result: Some(bcode_session_models::ToolInvocationResult::Artifact {
                    artifact: Box::new(bcode_session_models::ToolArtifact {
                        artifact_id: "artifact".into(), producer_plugin_id: "fixture".into(), schema: "fixture".into(),
                        schema_version: 1, tool_call_id: None, title: None, metadata: serde_json::Value::Null,
                        refs: vec![bcode_session_models::ToolArtifactRef {
                            key: "recording".into(), content_type: None,
                            storage_uri: Some(format!("bcode-artifact://invocation/{invocation}/{artifact}")),
                            byte_len: Some(bytes.len() as u64),
                            metadata: Some(serde_json::json!({"complete": true, "availability": "complete", "checksum_sha256": "0".repeat(64)})),
                        }],
                    }),
                }),
            },
        })).await.expect("canonical artifact");
        // Simulate an existing projection produced before checksum scope was distinguished.
        db.database()
            .update("artifact_references")
            .value("checksum_sha256", "0".repeat(64))
            .execute(db.database())
            .await
            .expect("old projection");
        db.database()
            .update("events")
            .value("created_at_ms", 1_000_000_i64)
            .where_eq("event_seq", 0)
            .execute(db.database())
            .await
            .expect("finalization timestamp");
        db.database().close().await.expect("close");
        drop(db);
        let mut tracking = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(root.path().join(id.to_string()).join("storage-access.bin"))
            .expect("tracking");
        crate::storage_access::record_access(
            &mut tracking,
            crate::storage_access::StorageAccessKind::History,
            1,
        )
        .expect("old access");
        drop(tracking);
        let young = crate::artifact_storage::compress_finalized_artifact_with_age(
            root.path(),
            id,
            "artifact",
            "recording",
            crate::artifact_compression::ArtifactCompression::Light,
            4096,
            Some((1_000_010, 100)),
        )
        .await
        .expect("young artifact");
        assert_eq!(
            young,
            crate::artifact_storage::ArtifactStorageOutcome::Unchanged
        );
        assert!(path.is_file());
        let outcome = crate::artifact_storage::compress_finalized_artifact(
            root.path(),
            id,
            "artifact",
            "recording",
            crate::artifact_compression::ArtifactCompression::Light,
            4096,
        )
        .await
        .expect("compress");
        assert!(matches!(
            outcome,
            crate::artifact_storage::ArtifactStorageOutcome::Compressed { .. }
        ));
        assert!(path.is_dir());
        assert_eq!(
            crate::artifact_storage::read_artifact_range(&artifact_root, &path, 262_140, 80)
                .expect("read")
                .1,
            bytes[262_140..262_220]
        );
    }

    #[tokio::test]
    async fn history_compression_crash_child() {
        let Ok(root) = std::env::var("BCODE_HISTORY_CRASH_ROOT") else {
            return;
        };
        let id = std::env::var("BCODE_HISTORY_CRASH_ID")
            .expect("id")
            .parse()
            .expect("session id");
        let db = SessionDb::open_existing_turso_in_root(id, std::path::Path::new(&root))
            .await
            .expect("open");
        let mut checks = 0;
        db.compress_history_payload_page_checked(0, 1, None, || {
            checks += 1;
            if checks == 3 {
                // Exit without unwinding after the payload update, before transaction commit.
                std::process::exit(94);
            }
            Ok(())
        })
        .await
        .expect("compression");
        panic!("crash boundary not reached");
    }

    #[tokio::test]
    async fn process_crash_before_history_commit_preserves_history_and_retry() {
        let root = tempfile::tempdir().expect("root");
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, root.path())
            .await
            .expect("db");
        let original = event(
            id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: Some("crash history 世界".repeat(20_000)),
                working_directory: root.path().to_path_buf(),
            },
        );
        db.append_event(&original).await.expect("append");
        let before = db.canonical_rows_page(0, 1).await.expect("before")[0]
            .payload
            .clone();
        db.database().close().await.expect("close");
        drop(db);
        let status = std::process::Command::new(std::env::current_exe().expect("executable"))
            .args(["--exact", "db::tests::history_compression_crash_child"])
            .env("BCODE_HISTORY_CRASH_ROOT", root.path())
            .env("BCODE_HISTORY_CRASH_ID", id.to_string())
            .status()
            .expect("child");
        assert_eq!(status.code(), Some(94));
        let db = SessionDb::open_existing_turso_in_root(id, root.path())
            .await
            .expect("recover");
        assert_eq!(
            db.canonical_rows_page(0, 1).await.expect("recovered")[0].payload,
            before
        );
        assert_eq!(
            db.all_events_strict().await.expect("history"),
            vec![original.clone()]
        );
        assert!(
            db.compress_history_payload_page(0, 1)
                .await
                .expect("retry")
                .compressed
                > 0
        );
        assert_eq!(
            db.all_events_strict().await.expect("compressed history"),
            vec![original]
        );
        db.database().close().await.expect("close");
    }

    #[tokio::test]
    async fn cancellation_before_history_commit_rolls_back_compressed_payloads() {
        let root = tempfile::tempdir().expect("root");
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, root.path())
            .await
            .expect("db");
        let original = event(
            id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: Some("cancel".repeat(20_000)),
                working_directory: root.path().to_path_buf(),
            },
        );
        db.append_event(&original).await.expect("event");
        let before = db.canonical_rows_page(0, 1).await.expect("before")[0]
            .payload
            .clone();
        let mut checks = 0;
        let error = db
            .compress_history_payload_page_checked(0, 1, None, || {
                checks += 1;
                if checks == 3 {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "cancel before commit",
                    ))
                } else {
                    Ok(())
                }
            })
            .await
            .expect_err("cancelled");
        assert!(
            matches!(error, SessionDbError::Io(ref error) if error.kind() == std::io::ErrorKind::Interrupted)
        );
        let row = db
            .database()
            .select("events")
            .columns(&["payload"])
            .where_eq("event_seq", 0)
            .execute_first(db.database())
            .await
            .expect("row")
            .expect("exists");
        assert_eq!(
            required_string(&row, "payload").expect("unchanged physical bytes"),
            before
        );
        assert_eq!(
            db.all_events_strict().await.expect("history"),
            vec![original]
        );
    }

    #[tokio::test]
    async fn history_sweep_rejects_sequence_gaps_and_missing_captured_tail() {
        let root = tempfile::tempdir().expect("root");
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, root.path())
            .await
            .expect("db");
        db.append_event(&event(
            id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: Some("compressible".repeat(2000)),
                working_directory: root.path().to_path_buf(),
            },
        ))
        .await
        .expect("create");
        for sequence in 1..=2 {
            db.append_event(&event(
                id,
                sequence,
                SessionEventKind::SystemMessage {
                    text: "history".repeat(2000),
                },
            ))
            .await
            .expect("append");
        }
        let row = db
            .database()
            .select("events")
            .columns(&["payload"])
            .where_eq("event_seq", 0)
            .execute_first(db.database())
            .await
            .expect("query")
            .expect("row");
        let original = required_string(&row, "payload").expect("payload");
        db.database()
            .delete("events")
            .where_eq("event_seq", 1)
            .execute(db.database())
            .await
            .expect("fixture gap");
        assert!(matches!(
            db.compress_history_payload_page_through(0, 1, None, Some(2), || Ok(()))
                .await,
            Err(SessionDbError::InvalidCanonicalSequence {
                expected: 1,
                actual: 2
            })
        ));
        let row = db
            .database()
            .select("events")
            .columns(&["payload"])
            .where_eq("event_seq", 0)
            .execute_first(db.database())
            .await
            .expect("query")
            .expect("row");
        assert_eq!(
            required_string(&row, "payload").expect("rollback"),
            original
        );
        assert!(
            db.compress_history_payload_page_through(0, 1, None, Some(3), || Ok(()))
                .await
                .is_err()
        );
        db.database()
            .delete("events")
            .where_eq("event_seq", 2)
            .execute(db.database())
            .await
            .expect("fixture lost tail");
        assert!(
            db.compress_history_payload_page_through(1, 1, None, Some(2), || Ok(()))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn history_maintenance_rolls_back_page_on_corrupt_event() {
        let root = tempfile::tempdir().expect("root");
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, root.path())
            .await
            .expect("db");
        db.append_event(&event(
            id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: Some("rollback".repeat(10_000)),
                working_directory: root.path().to_path_buf(),
            },
        ))
        .await
        .expect("created");
        let before = db
            .database()
            .select("events")
            .columns(&["payload"])
            .where_eq("event_seq", 0)
            .execute_first(db.database())
            .await
            .expect("row")
            .expect("exists");
        let before = required_string(&before, "payload").expect("payload");
        db.database()
            .insert("events")
            .value("event_seq", 1)
            .value("event_type", "session_created")
            .value("schema_version", 47)
            .value("payload", "{}")
            .execute(db.database())
            .await
            .expect("corrupt fixture");
        assert!(db.compress_history_payload_page(0, 1).await.is_err());
        let after = db
            .database()
            .select("events")
            .columns(&["payload"])
            .where_eq("event_seq", 0)
            .execute_first(db.database())
            .await
            .expect("row")
            .expect("exists");
        assert_eq!(required_string(&after, "payload").expect("payload"), before);
    }

    #[tokio::test]
    async fn age_checked_history_preserves_recent_events_and_rechecks_access() {
        let root = tempfile::tempdir().expect("root");
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, root.path())
            .await
            .expect("db");
        let mut old = event(
            id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: Some("old".repeat(20_000)),
                working_directory: root.path().to_path_buf(),
            },
        );
        old.timestamp_ms = 1;
        db.append_event(&old).await.expect("old");
        let mut recent = event(
            id,
            1,
            SessionEventKind::SessionRenamed {
                name: Some("recent".repeat(20_000)),
            },
        );
        recent.timestamp_ms = 950;
        db.append_event(&recent).await.expect("recent");
        db.database().close().await.expect("close");
        drop(db);
        let path = root.path().join(id.to_string()).join("storage-access.bin");
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
            .expect("tracking");
        crate::storage_access::record_access(
            &mut file,
            crate::storage_access::StorageAccessKind::History,
            1,
        )
        .expect("old access");
        let page = crate::history_compression::compress_history_page_with_age(
            root.path(),
            id,
            0,
            1,
            Some((1000, 100)),
        )
        .await
        .expect("compress");
        assert_eq!(
            (page.inspected, page.compressed, page.next_sequence),
            (2, 1, Some(2))
        );
        crate::storage_access::record_access(
            &mut file,
            crate::storage_access::StorageAccessKind::History,
            2000,
        )
        .expect("new access");
        let page = crate::history_compression::compress_history_page_with_age(
            root.path(),
            id,
            0,
            12,
            Some((2050, 100)),
        )
        .await
        .expect("defer");
        assert_eq!(page.inspected, 0);
        let db = SessionDb::open_existing_turso_in_root(id, root.path())
            .await
            .expect("reopen");
        assert_eq!(
            db.all_events_strict().await.expect("unchanged history"),
            vec![old, recent]
        );
    }

    #[tokio::test]
    async fn history_maintenance_writes_lossless_compression_and_is_idempotent() {
        let root = tempfile::tempdir().expect("root");
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, root.path())
            .await
            .expect("db");
        let created = event(
            id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: Some("history".repeat(10_000)),
                working_directory: root.path().to_path_buf(),
            },
        );
        db.append_event(&created).await.expect("created");
        let logical = db.canonical_rows_page(0, 1).await.expect("logical")[0]
            .payload
            .clone();
        db.database().close().await.expect("close");
        drop(db);
        let report = crate::history_compression::compress_history_page(root.path(), id, 0, 1)
            .await
            .expect("compress");
        assert_eq!(report.compressed, 1);
        assert!(report.saved_bytes > 1000);
        assert_eq!(report.next_sequence, Some(1));
        let repeated = crate::history_compression::compress_history_page(root.path(), id, 0, 1)
            .await
            .expect("repeat");
        assert_eq!(repeated.compressed, 0);
        let end = crate::history_compression::compress_history_page(root.path(), id, 1, 1)
            .await
            .expect("end");
        assert_eq!(end.next_sequence, None);
        let db = SessionDb::open_existing_turso_in_root(id, root.path())
            .await
            .expect("reopen");
        assert_eq!(
            db.all_events_strict().await.expect("history"),
            vec![created]
        );
        assert_eq!(
            db.canonical_rows_page(0, 1).await.expect("json")[0].payload,
            logical
        );
        let next = event(
            id,
            1,
            SessionEventKind::SessionRenamed {
                name: Some("continued".into()),
            },
        );
        db.append_event(&next).await.expect("continue writing");
        assert_eq!(db.all_events_strict().await.expect("continued")[1], next);
    }

    #[tokio::test]
    async fn envelope_inventory_groups_orders_and_reports_truncation() {
        let root = tempfile::tempdir().expect("root");
        let db = SessionDb::open_turso_in_root(SessionId::new(), root.path())
            .await
            .expect("database");
        assert_eq!(
            db.event_envelope_inventory().await.expect("empty"),
            (vec![], false)
        );
        for sequence in 0..258_i64 {
            // Duplicate the last envelope at the tail; order must follow first sequence,
            // not the lexical ordering of the envelope names.
            let kind = format!("fixture-{}", 256 - sequence.min(256));
            db.database()
                .insert("events")
                .value("event_seq", sequence)
                .value("event_type", kind)
                .value("schema_version", 1)
                .value("payload", "{}")
                .execute(db.database())
                .await
                .expect("fixture");
            if sequence == 255 {
                let (inventory, truncated) = db.event_envelope_inventory().await.expect("full");
                assert_eq!(inventory.len(), 256);
                assert!(!truncated);
            }
        }
        let (inventory, truncated) = db.event_envelope_inventory().await.expect("truncated");
        assert!(truncated);
        assert_eq!(inventory.len(), 256);
        for (index, (version, kind)) in inventory.iter().enumerate() {
            assert_eq!(*version, 1);
            assert_eq!(*kind, format!("fixture-{}", 256 - index));
        }
    }

    #[tokio::test]
    async fn canonical_physical_budget_counts_utf8_and_embedded_nul() {
        let root = tempfile::tempdir().expect("root");
        let db = SessionDb::open_turso_in_root(SessionId::new(), root.path())
            .await
            .expect("database");
        let payload = format!("\0{}", "🦀".repeat(CANONICAL_PAGE_DECODED_BYTES / 8));
        for sequence in 0..2_i64 {
            db.database()
                .insert("events")
                .value("event_seq", sequence)
                .value("event_type", "fixture")
                .value("schema_version", 1)
                .value("payload", payload.clone())
                .execute(db.database())
                .await
                .expect("fixture");
        }
        assert_eq!(
            canonical_payload_fetch_limit(db.database(), 0, 2)
                .await
                .expect("bounded"),
            1
        );
        assert_eq!(
            canonical_payload_fetch_limit(db.database(), 1, 2)
                .await
                .expect("resume"),
            1
        );
        assert_eq!(
            canonical_payload_fetch_limit(db.database(), 0, 0)
                .await
                .expect("zero"),
            0
        );
        assert_eq!(
            canonical_payload_fetch_limit(db.database(), 2, 2)
                .await
                .expect("end"),
            0
        );
    }

    #[tokio::test]
    async fn canonical_page_cursor_past_sql_integer_range_does_not_repeat_tail() {
        let root = tempfile::tempdir().expect("root");
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, root.path())
            .await
            .expect("db");
        db.database()
            .insert("events")
            .value("event_seq", i64::MAX)
            .value("event_type", "fixture")
            .value("schema_version", 1)
            .value("payload", "{}")
            .execute(db.database())
            .await
            .expect("fixture");
        let page = db
            .canonical_rows_page(i64::MAX as u64, 3)
            .await
            .expect("tail");
        assert_eq!(page.len(), 1);
        assert_eq!(
            db.canonical_rows_page(i64::MAX as u64 + 1, 3)
                .await
                .expect("past tail"),
            [] as [bcode_session_migration_target::CanonicalRow; 0]
        );
        assert_eq!(
            db.canonical_rows_page(0, 0).await.expect("zero page"),
            [] as [bcode_session_migration_target::CanonicalRow; 0]
        );
    }

    #[tokio::test]
    async fn canonical_pages_stop_before_exceeding_decoded_budget_and_resume() {
        let root = tempfile::tempdir().expect("root");
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, root.path())
            .await
            .expect("database");
        let logical = serde_json::json!({"text": "x".repeat(12 * 1024 * 1024)}).to_string();
        let compressed =
            crate::event_compression::compress_event_payload(&logical, 1).expect("compress");
        for sequence in 0..3 {
            db.database()
                .insert("events")
                .value("event_seq", sequence)
                .value("event_type", "fixture")
                .value("schema_version", 1)
                .value("payload", compressed.clone())
                .execute(db.database())
                .await
                .expect("fixture");
        }
        let first = db.canonical_rows_page(0, 3).await.expect("first page");
        assert_eq!(first.len(), 2);
        assert!(
            first.iter().map(|row| row.payload.len()).sum::<usize>()
                <= CANONICAL_PAGE_DECODED_BYTES
        );
        let next = first.last().expect("last").sequence + 1;
        drop(first);
        let second = db.canonical_rows_page(next, 3).await.expect("second page");
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].sequence, 2);
        assert_eq!(second[0].payload, logical);
        assert_eq!(
            db.canonical_rows_page(3, 3).await.expect("end"),
            [] as [bcode_session_migration_target::CanonicalRow; 0]
        );
    }

    #[tokio::test]
    async fn migration_digest_is_storage_neutral_and_rejects_sequence_damage() {
        let root = tempfile::tempdir().expect("root");
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, root.path())
            .await
            .expect("db");
        let mut expected = Sha256::new();
        for sequence in 0..u64::try_from(MIGRATION_EVENT_PAGE_SIZE + 3).expect("bound") {
            let logical = serde_json::json!({"sequence": sequence, "private_evidence": "preserve all fields ".repeat(100)}).to_string();
            expected.update((logical.len() as u64).to_le_bytes());
            expected.update(logical.as_bytes());
            let payload = if sequence % 2 == 0 {
                crate::event_compression::compress_event_payload(&logical, 1).expect("compress")
            } else {
                logical
            };
            db.database()
                .insert("events")
                .value("event_seq", seq_to_value(sequence))
                .value("event_type", "fixture")
                .value("schema_version", 1)
                .value("payload", payload)
                .execute(db.database())
                .await
                .expect("fixture");
        }
        let (count, tail, actual) = migration_payload_digest(db.database())
            .await
            .expect("digest");
        assert_eq!(count, (MIGRATION_EVENT_PAGE_SIZE + 3) as u64);
        assert_eq!(tail, Some(count - 1));
        assert_eq!(actual, hex::encode(expected.finalize()));
        db.database()
            .delete("events")
            .where_eq("event_seq", 1)
            .execute(db.database())
            .await
            .expect("damage");
        assert!(matches!(
            migration_payload_digest(db.database()).await,
            Err(SessionDbError::InvalidCanonicalSequence {
                expected: 1,
                actual: 2
            })
        ));
    }

    #[tokio::test]
    async fn epoch_nine_upgrade_then_compression_preserves_history() {
        let root = tempfile::tempdir().expect("root");
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, root.path())
            .await
            .expect("db");
        let created = event(
            id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: None,
                working_directory: root.path().to_path_buf(),
            },
        );
        db.append_event(&created).await.expect("created");
        let message = event(
            id,
            1,
            SessionEventKind::SystemMessage {
                text: "migrated canonical history 世界 ".repeat(150_000),
            },
        );
        db.append_event(&message).await.expect("message");
        let expected = db.all_events_strict().await.expect("history");
        let json = db.canonical_rows_page(0, 16).await.expect("logical rows");
        db.database()
            .update("session_storage_contract")
            .value("writer_epoch", 9)
            .execute(db.database())
            .await
            .expect("epoch nine fixture");
        db.database().close().await.expect("close source");
        drop(db);
        let maintenance =
            crate::lease::acquire_session_maintenance_guard(root.path(), id).expect("maintenance");
        let write =
            crate::lease::acquire_maintenance_session_write_lock(&maintenance, root.path(), id)
                .expect("write");
        let migrated = SessionDb::migrate_turso_in_root(id, root.path(), &maintenance, &write)
            .await
            .expect("upgrade");
        assert_eq!(
            migrated.storage_writer_epoch().await.expect("writer"),
            u64::from(CURRENT_SESSION_STORAGE_WRITER_EPOCH)
        );
        assert_eq!(
            migrated
                .all_events_strict()
                .await
                .expect("migrated history"),
            expected
        );
        assert_eq!(
            migrated
                .canonical_rows_page(0, 16)
                .await
                .expect("migrated JSON")
                .iter()
                .map(|row| &row.payload)
                .collect::<Vec<_>>(),
            json.iter().map(|row| &row.payload).collect::<Vec<_>>()
        );
        migrated.database().close().await.expect("close migrated");
        drop(migrated);
        drop(write);
        drop(maintenance);
        let compressed = crate::history_compression::compress_history_page(root.path(), id, 0, 12)
            .await
            .expect("compress");
        assert!(compressed.saved_bytes > 1024 * 1024);
        let db = SessionDb::open_existing_turso_in_root(id, root.path())
            .await
            .expect("reopen");
        assert_eq!(
            db.all_events_strict().await.expect("final history"),
            expected
        );
        let next = event(
            id,
            2,
            SessionEventKind::SystemMessage {
                text: "continued".into(),
            },
        );
        db.append_event(&next)
            .await
            .expect("append after upgrade and compression");
        assert_eq!(
            db.all_events_strict().await.expect("continued").last(),
            Some(&next)
        );
    }

    #[tokio::test]
    async fn future_compressed_payload_is_rejected_without_rewriting_history() {
        let root = tempfile::tempdir().expect("root");
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, root.path())
            .await
            .expect("database");
        let created = event(
            id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: Some("future representation".repeat(1000)),
                working_directory: root.path().to_path_buf(),
            },
        );
        db.append_event(&created).await.expect("event");
        let logical = encode_session_event(&created).expect("json");
        let compressed =
            crate::event_compression::compress_event_payload(&logical, 1).expect("compressed");
        let future = compressed.replacen("bcode-event-zstd:1:", "bcode-event-zstd:2:", 1);
        assert_ne!(future, compressed);
        db.database()
            .update("events")
            .value("payload", future.clone())
            .where_eq("event_seq", 0)
            .execute(db.database())
            .await
            .expect("fixture");
        assert!(
            db.history_page(SessionHistoryQuery {
                cursor: None,
                limit: 1,
                direction: SessionHistoryDirection::Backward
            })
            .await
            .is_err()
        );
        assert!(db.all_events().await.is_err());
        assert!(db.canonical_rows_page(0, 1).await.is_err());
        let row = db
            .database()
            .select("events")
            .columns(&["payload"])
            .where_eq("event_seq", 0)
            .execute_first(db.database())
            .await
            .expect("query")
            .expect("row");
        assert_eq!(required_string(&row, "payload").expect("preserved"), future);
    }

    #[tokio::test]
    async fn compressed_canonical_payloads_preserve_bounded_history_and_migration_json() {
        let root = tempfile::tempdir().expect("root");
        let id = SessionId::new();
        let db = SessionDb::open_turso_in_root(id, root.path())
            .await
            .expect("database");
        let created = event(
            id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: None,
                working_directory: root.path().to_path_buf(),
            },
        );
        db.append_event(&created).await.expect("created");
        let message = event(
            id,
            1,
            SessionEventKind::UserMessage {
                text: "history payload 世界 ".repeat(10_000),
                client_id: ClientId::new(),
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
            },
        );
        db.append_event(&message).await.expect("message");
        let logical = encode_session_event(&message).expect("logical JSON");
        let compressed =
            crate::event_compression::compress_event_payload(&logical, 12).expect("compressed");
        assert!(compressed.len() < logical.len());
        // Explicit test fixture transformation: production writes remain migration-fenced.
        db.database()
            .update("events")
            .value("payload", compressed.clone())
            .where_eq("event_seq", 1)
            .execute(db.database())
            .await
            .expect("fixture payload");
        let page = db
            .history_page(SessionHistoryQuery {
                cursor: None,
                limit: 1,
                direction: SessionHistoryDirection::Backward,
            })
            .await
            .expect("history");
        assert_eq!(page.events, vec![message.clone()]);
        let window = db
            .history_around(bcode_session_models::SessionHistoryAroundQuery {
                sequence: 1,
                before: 1,
                after: 0,
            })
            .await
            .expect("around");
        assert!(window.events.contains(&message));
        let rows = db
            .canonical_rows_page(1, 1)
            .await
            .expect("logical canonical page");
        assert_eq!(rows[0].payload, logical);
        assert_eq!(rows[0].sequence, 1);
        let stored = db
            .database()
            .select("events")
            .columns(&["payload"])
            .where_eq("event_seq", 1)
            .execute_first(db.database())
            .await
            .expect("query")
            .expect("row");
        assert_eq!(
            required_string(&stored, "payload").expect("physical payload"),
            compressed
        );
    }

    #[tokio::test]
    async fn finalized_artifact_references_are_projected_for_bounded_lookup() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: Some("artifact projection".to_owned()),
                working_directory: std::path::PathBuf::from("/tmp"),
            },
        ))
        .await
        .expect("append session creation");
        db.append_event(&event(
            session_id,
            1,
            SessionEventKind::ToolInvocationResultRecorded {
                record: bcode_session_models::ToolInvocationResultRecord {
                    invocation_id: "call-1".to_owned(),
                    model_output: "done".to_owned(),
                    is_error: false,
                    presentation: None,
                    result: Some(ToolInvocationResult::Artifact {
                        artifact: Box::new(bcode_session_models::ToolArtifact {
                            artifact_id: "artifact-1".to_owned(),
                            producer_plugin_id: "fixture.plugin".to_owned(),
                            schema: "fixture.recording".to_owned(),
                            schema_version: 3,
                            tool_call_id: Some("call-1".to_owned()),
                            title: None,
                            metadata: serde_json::Value::Null,
                            refs: vec![bcode_session_models::ToolArtifactRef {
                                key: "recording".to_owned(),
                                content_type: Some("application/octet-stream".to_owned()),
                                storage_uri: Some("file:///tmp/recording".to_owned()),
                                byte_len: Some(42),
                                metadata: Some(serde_json::json!({
                                    "availability": "complete",
                                    "complete": true,
                                    "checksum_sha256": "abc123",
                                    "plugin_only": "must not be projected"
                                })),
                            }],
                        }),
                    }),
                    content: Vec::new(),
                },
            },
        ))
        .await
        .expect("append finalized artifact");

        let reference = db
            .finalized_artifact_reference("artifact-1", "recording")
            .await
            .expect("projected lookup")
            .expect("reference");
        assert_eq!(reference.producer_plugin_id, "fixture.plugin");
        assert_eq!(reference.schema, "fixture.recording");
        assert_eq!(reference.schema_version, 3);
        assert_eq!(reference.byte_len, Some(42));
        assert_eq!(reference.finalized_event_seq, 1);
        assert_eq!(reference.availability.as_deref(), Some("complete"));
        assert_eq!(reference.complete, Some(true));
        assert_eq!(reference.checksum_sha256, None);
        assert!(
            db.finalized_artifact_reference("artifact-1", "missing")
                .await
                .expect("missing lookup")
                .is_none()
        );
    }

    #[tokio::test]
    async fn corrupt_finalized_artifact_projection_row_is_rejected() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        db.append_event(&event(
            session_id,
            0,
            SessionEventKind::SessionCreated {
                origin: None,
                name: Some("artifact projection".to_owned()),
                working_directory: std::path::PathBuf::from("/tmp"),
            },
        ))
        .await
        .expect("append session creation");
        db.database()
            .insert("artifact_references")
            .value("artifact_id", "artifact")
            .value("reference_key", "recording")
            .value("producer_plugin_id", "plugin")
            .value("schema", "schema")
            .value(
                "schema_version",
                DatabaseValue::String("invalid".to_owned()),
            )
            .value("finalized_event_seq", seq_to_value(0))
            .execute(db.database())
            .await
            .expect("insert corrupt projection row");

        let error = db
            .finalized_artifact_reference("artifact", "recording")
            .await
            .expect_err("corrupt projection row must be rejected");
        assert!(matches!(error, SessionDbError::InvalidRow { .. }));
    }

    #[tokio::test]
    async fn legacy_session_rejects_append_before_creating_partial_artifact_projection() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        db.database()
            .insert("events")
            .value("event_seq", seq_to_value(0))
            .value("event_type", "session_created")
            .value(
                "schema_version",
                DatabaseValue::Int32(i32::from(CURRENT_SESSION_EVENT_SCHEMA_VERSION)),
            )
            .value("created_at_ms", seq_to_value(0))
            .value(
                "payload",
                encode_session_event(&event(
                    session_id,
                    0,
                    SessionEventKind::SessionCreated {
                        origin: None,
                        name: Some("legacy".to_owned()),
                        working_directory: std::path::PathBuf::from("/tmp"),
                    },
                ))
                .expect("encode legacy event"),
            )
            .execute(db.database())
            .await
            .expect("insert legacy canonical event");
        let error = db
            .append_event(&event(
                session_id,
                1,
                SessionEventKind::AssistantMessage {
                    text: "new tail".to_owned(),
                },
            ))
            .await
            .expect_err("append must reject incomplete legacy projections");
        assert!(matches!(
            error,
            SessionDbError::ProjectionStale {
                projection: "model_context",
                checkpoint: None,
                expected: 0
            }
        ));
        assert_eq!(
            db.last_event_sequence().await.expect("canonical tail"),
            Some(0)
        );
        assert_eq!(
            db.materialized_projection_checkpoint(MaterializedProjection::ArtifactReferences)
                .await
                .expect("artifact checkpoint"),
            None
        );
    }

    #[tokio::test]
    async fn structured_inspection_filters_failed_tools_with_bounded_candidates() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        for (sequence, is_error) in [(0, false), (1, true), (2, true)] {
            db.append_event(&event(
                session_id,
                sequence,
                SessionEventKind::ToolInvocationResultRecorded {
                    record: bcode_session_models::ToolInvocationResultRecord {
                        invocation_id: format!("call-{sequence}"),
                        model_output: format!("output {sequence}"),
                        is_error,
                        presentation: None,
                        result: None,
                        content: Vec::new(),
                    },
                },
            ))
            .await
            .expect("append tool result");
        }

        let page = db
            .inspection_page(SessionInspectionQuery {
                category: SessionInspectionCategory::FailedToolCalls,
                cursor: None,
                limit: 1,
                direction: SessionHistoryDirection::Forward,
            })
            .await
            .expect("inspection page");
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].sequence, 1);
        assert_eq!(page.scanned_events, 2);
        assert_eq!(page.next_cursor, Some(SessionHistoryCursor { sequence: 2 }));
        assert!(page.has_more);

        let next = db
            .inspection_page(SessionInspectionQuery {
                category: SessionInspectionCategory::FailedToolCalls,
                cursor: page.next_cursor,
                limit: 1,
                direction: SessionHistoryDirection::Forward,
            })
            .await
            .expect("next inspection page");
        assert_eq!(next.events.len(), 1);
        assert_eq!(next.events[0].sequence, 2);
        assert!(!next.has_more);
    }

    #[tokio::test]
    async fn structured_inspection_rejects_oversized_result_limit() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");
        let error = db
            .inspection_page(SessionInspectionQuery {
                category: SessionInspectionCategory::Permissions,
                cursor: None,
                limit: MAX_SESSION_INSPECTION_EVENTS + 1,
                direction: SessionHistoryDirection::Forward,
            })
            .await
            .expect_err("oversized inspection must fail");
        assert!(matches!(
            error,
            SessionDbError::HistoryReadLimitExceeded {
                maximum: MAX_SESSION_INSPECTION_EVENTS,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn history_around_reads_a_bounded_canonical_window() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");

        for sequence in 0..5 {
            db.append_event(&event(
                session_id,
                sequence,
                SessionEventKind::AssistantMessage {
                    text: format!("message {sequence}"),
                },
            ))
            .await
            .expect("append event");
        }

        let window = db
            .history_around(SessionHistoryAroundQuery {
                sequence: 2,
                before: 1,
                after: 1,
            })
            .await
            .expect("history window");
        assert_eq!(
            window
                .events
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert!(window.anchor_present);
        assert_eq!(window.first_available_sequence, Some(0));
        assert_eq!(window.last_available_sequence, Some(4));
    }

    #[tokio::test]
    async fn bounded_history_reads_reject_oversized_limits() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");

        let page_error = db
            .history_page(SessionHistoryQuery {
                cursor: None,
                direction: SessionHistoryDirection::Forward,
                limit: MAX_SESSION_HISTORY_READ_EVENTS + 1,
            })
            .await
            .expect_err("oversized page must fail");
        assert!(matches!(
            page_error,
            SessionDbError::HistoryReadLimitExceeded { .. }
        ));

        let window_error = db
            .history_around(SessionHistoryAroundQuery {
                sequence: 0,
                before: MAX_SESSION_HISTORY_READ_EVENTS,
                after: 0,
            })
            .await
            .expect_err("oversized window must fail");
        assert!(matches!(
            window_error,
            SessionDbError::HistoryReadLimitExceeded { .. }
        ));
    }

    #[tokio::test]
    async fn events_range_reads_canonical_db_events() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let session_id = SessionId::new();
        let db = SessionDb::open_turso_in_root(session_id, temp_dir.path())
            .await
            .expect("open session db");

        for sequence in 0..3 {
            db.append_event(&event(
                session_id,
                sequence,
                SessionEventKind::AssistantMessage {
                    text: format!("message {sequence}"),
                },
            ))
            .await
            .expect("append event");
        }

        let events = db.events_range(1, 2, 10).await.expect("events range");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].sequence, 1);
        assert_eq!(events[1].sequence, 2);
    }
}

#[cfg(test)]
#[path = "db_migration_records_tests.rs"]
mod migration_records_tests;
