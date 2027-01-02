#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Shared session models for Bcode.
//!
//! Compaction snapshots are durable replacement-context boundaries. Their event sequence orders
//! competing boundaries; `compacted_through_sequence` names the canonical prefix replaced by the
//! snapshot. Provider snapshots contain opaque messages that may be replayed only when provider,
//! model, auth profile, format version, and compatibility key match. The portable summary is the
//! required fallback for every other surface.

pub mod compaction_diagnostic;
/// Canonical typed managed external session evidence and bounded indexed query contracts.
pub mod external_backend;
/// Canonical actor-backed native operation claims, completion and cursor commits.
pub mod managed_tool;
pub use managed_tool::*;

pub mod external_harness;
pub use external_backend::{
    ExternalBackendEnvelope, ExternalBackendPage, ExternalBackendQuery, ExternalBackendRecord,
};
pub use external_harness::*;
/// Canonical accounting facts for usage reported by managed native harnesses.
pub mod native_harness_usage;
pub use native_harness_usage::*;

/// Bounded, secret-safe compaction diagnostics and host observation contracts.
pub mod compaction_inspection;
pub use compaction_diagnostic::{CompactionDiagnostic, CompactionResponseDiagnostic};
pub use compaction_inspection::{
    COMPACTION_PROGRESS_OBSERVATION_EVENT, CompactionInspectionBlocker,
    CompactionInspectionBudgets, CompactionInspectionCount, CompactionInspectionPhase,
    CompactionInspectionResume, CompactionProgressObservation, CompactionRejectionDiagnostic,
    MAX_COMPACTION_INSPECTION_CANDIDATES, MAX_COMPACTION_PROGRESS_OBSERVATION_BYTES,
    SessionCompactionInspectionEntry, SessionCompactionInspectionPage,
    SessionCompactionInspectionQuery,
};

/// Versioned operational compaction evidence.
pub mod compaction_checkpoint;
pub use compaction_checkpoint::{
    COMPACTION_SYNTHESIS_CHECKPOINT_EVENT, CompactionSynthesisCheckpoint,
    MAX_COMPACTION_CHECKPOINT_KEY_BYTES, MAX_COMPACTION_CHECKPOINT_PAYLOAD_BYTES,
};

/// Explicit bounded authorization to supersede a failed unpublished compaction operation.
pub mod compaction_restart;
pub use compaction_restart::{
    SessionCompactionRecoveryBlocker, SessionCompactionRecoveryPreparation,
    SessionCompactionRecoveryPreparationApplication, SessionCompactionRecoveryPrepareRequest,
    SessionCompactionRestartApplication, SessionCompactionRestartBudget,
    SessionCompactionRestartMarker, SessionCompactionRestartRequest,
};

/// Read-only discovery of a bounded candidate for explicit compaction recovery.
/// Preparing a candidate never admits provider work or resets existing allowances.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionCompactionRecoveryDiscoveryRequest {
    /// 1 requires proven settlement; 2 prepares explicit unresolved-response abandonment.
    pub version: u32,
    /// Canonical session in the selected state location.
    pub session_id: SessionId,
    /// Caller-retained identity of the proposed replacement operation.
    pub operation_id: uuid::Uuid,
    /// Explicit allowances to bind into the candidate, not permission to spend them.
    pub budget: SessionCompactionRestartBudget,
}

/// Read-only preparation is separate from authorizing replacement provider work.
pub trait SessionCompactionRecoveryDiscoveryApplication: Sync {
    /// Inspect bounded canonical evidence and prepare an exact restart candidate.
    ///
    /// # Errors
    /// Returns an error for invalid input, unavailable ownership/location, or failed reads.
    /// Unsupported or incomplete evidence is returned as a preparation blocker.
    fn prepare_session_compaction_recovery(
        &self,
        request: SessionCompactionRecoveryDiscoveryRequest,
    ) -> impl std::future::Future<
        Output = Result<SessionCompactionRecoveryPreparation, SessionApplicationFailure>,
    > + Send;
}

/// Durable session-storage writer epoch shared by runtime and daemon compatibility handshakes.
///
/// Epoch 23 indexes managed claim identity directly on canonical event rows, fencing the
/// incomplete epoch-22 projection. Epoch 25 fences selected-model managed operations (schema 57).
/// Epoch 26 fences managed native-parity records (schema 58): reasoning, native tool results,
/// native usage, mid-session configuration requests, and later published recovery records.
/// Epoch 27 (schema 58) folds native harness usage into the required session usage projection;
/// an epoch-26 writer would append native usage without maintaining that projection.
/// Epoch 28 (schema 59) fences explicit account references and their required state projection.
/// Epoch 29 (schema 60) fences native delegation intents in child creation and the
/// `always_ask` turn permission mode, which older writers would misread or drop.
/// Epoch 30 (schema 61) fences host approval decisions committed with observation pages and
/// reasons given with approval answers, which older writers would drop.
/// Epoch 31 (schema 61) starts the feature era and is the last writer epoch: it adds per-session
/// storage feature records and additive schema steps. Later storage
/// changes are storage features, never writer epochs.
pub const CURRENT_SESSION_STORAGE_WRITER_EPOCH: u32 = 31;

/// Identifies retained turn observations in the existing system-message text contract.
///
/// These messages remain model context but are omitted from conversational presentation.
/// Keep this prefix stable so previously retained snapshots have the same presentation.
pub const TURN_ENVIRONMENT_SNAPSHOT_PREFIX: &str = "Turn environment snapshot (historical observations, not enduring instructions). Later snapshots and tool observations supersede these facts.\n\n";

/// Explicit, bounded reconstruction of a stale compaction summary from canonical history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummaryRebuildRequest {
    /// Canonical session in the selected state location.
    pub session_id: SessionId,
    /// Exact latest compaction marker the caller intends to replace.
    pub expected_marker: u64,
    /// Explicit resource and provider-work allowance for this operation.
    pub budget: SessionSummaryRebuildBudget,
}

/// Hard-bounded work allowance; exhaustion leaves the existing summary unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummaryRebuildBudget {
    /// Maximum canonical events examined, including excluded lifecycle records.
    pub max_events: u32,
    /// Maximum pages examined.
    pub max_pages: u32,
    /// Aggregate admitted canonical decoded bytes.
    pub max_decoded_bytes: u32,
    /// Upper bound on summary requests, including bounded repair attempts.
    pub max_provider_requests: u32,
    /// Maximum elapsed operation time in milliseconds.
    pub timeout_ms: u32,
}

impl Default for SessionSummaryRebuildBudget {
    fn default() -> Self {
        Self {
            max_events: 8_192,
            max_pages: 128,
            max_decoded_bytes: 8 * 1_024 * 1_024,
            max_provider_requests: 512,
            timeout_ms: 300_000,
        }
    }
}

impl SessionSummaryRebuildBudget {
    /// Check explicit allowances against the supported operation ceilings.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        self.max_events > 0
            && self.max_events <= 65_536
            && self.max_pages > 0
            && self.max_pages <= 1_024
            && self.max_decoded_bytes > 0
            && self.max_decoded_bytes <= 64 * 1_024 * 1_024
            && self.max_provider_requests > 0
            && self.max_provider_requests <= 2_048
            && self.timeout_ms > 0
            && self.timeout_ms <= 600_000
    }
}

pub mod turn_continuation;
pub use turn_continuation::*;

pub mod turn_rounds;
pub use turn_rounds::*;

pub mod durable_interaction;
pub use durable_interaction::*;

/// Maximum distinct session ids carried by one catalog delta.
pub const MAX_SESSION_CATALOG_DELTA_IDS: usize = 64;

/// Sessions whose catalog rows may have changed between two catalog revisions.
///
/// A delta is conservative: it may name sessions the receiver already refreshed, and a named
/// session may have been removed. When changes cannot be attributed to individual sessions,
/// or more than [`MAX_SESSION_CATALOG_DELTA_IDS`] sessions changed, no delta is sent and the
/// receiver refreshes from the revision alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCatalogDelta {
    /// Exclusive lower revision; the delta covers changes after it, through the event revision.
    pub from_revision: u64,
    /// Distinct changed sessions in id order.
    pub changed: Vec<SessionId>,
}

/// Bounded non-owning activity and child-window watches.
pub mod activity_watch;
pub use activity_watch::*;

/// Bounded card-band session glances.
pub mod glance;
pub use glance::*;
pub mod status;
pub use status::*;

/// Multiplexed connection-owned session subscriptions.
pub mod subscription;
pub use subscription::*;

pub mod application;
pub use application::*;

/// Background jobs of a session as a person sees them.
pub mod background_job;
pub use background_job::*;

pub mod progress;
pub use progress::*;

pub mod spawning;
pub use spawning::*;

pub mod delegation;
pub mod delegation_queue;
pub mod delegation_wire;
pub mod outcome_ledger;

/// The native delegation contract generated from `bpdl/native-delegation.bpdl`; the domain
/// types it carries live in [`delegation`], [`delegation_queue`] and [`outcome_ledger`], and
/// [`delegation_wire`] converts.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod native_delegation_bpdl {
    include!(concat!(env!("OUT_DIR"), "/native_delegation.rs"));
}

pub mod observation;

/// Lightweight structural resource accounting for session observation.
pub mod retention;
pub use retention::{
    ObservationRetentionExceeded, ObservationRetentionLimits, ObservationRetentionUsage,
    SessionObservationSourceLimits,
};

/// Borrowed structural inspection of durable and live observation sources.
pub mod retention_events;
pub use observation::*;
pub use retention_events::{
    inspect_activity_presentation, inspect_durable, inspect_live, inspect_prompt_submission,
    inspect_reasoning_activity, inspect_reasoning_event, inspect_text_stream,
    inspect_tool_artifact,
};

mod milestone;
pub use milestone::*;

use bcode_skill_models::{SkillActivationMode, SkillContextResponse, SkillId, SkillSource};
pub use bcode_tool_models::{
    ToolContributionArtifact, ToolContributionEnvelope, ToolContributionEvent,
    ToolContributionOperation, ToolContributionPersistence, ToolContributionPlacement,
    ToolExchangeRequest, ToolExchangeResolution, ToolExchangeResolutionEvent,
    ToolExchangeResponsePolicy, ToolInvocationLifecycleEvent, ToolInvocationLifecycleStage,
    ToolPresentationIdentity, ToolPresentationRetention, ToolPresentationScopeState,
    ToolPresentationUpdate, ToolPresentationUpdateError, ToolPresentationUpdateScope,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::{Display, Formatter};
use std::path::PathBuf;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

mod judgement_context;
pub use judgement_context::{
    ContextSelectionRequest, ContextSelectionResponse, JudgementContextCandidate,
    JudgementContextSource,
};

mod categorization;
pub use categorization::{
    MAX_CATEGORIZATION_REQUEST_BYTES, MAX_CATEGORIZATION_SOURCE_BYTES, SessionCategorization,
};

mod permission_control;
pub use permission_control::*;

mod submission;
pub use submission::*;

mod child;
pub use child::*;

mod activity;
pub use activity::{
    ACTIVITY_PRESENTATION_VERSION, ActivityPresentation, MAX_ACTIVITY_PRESENTATION_BYTES,
};

pub mod context_generation;
mod storage_admission;
pub use context_generation::{PrepareContextGeneration, PreparedContextGeneration};

pub mod working_document;
pub use working_document::{
    MAX_WORKING_DOCUMENT_BYTES, SessionWorkingDocument, SessionWorkingDocumentRequest,
};

pub use storage_admission::StorageAdmissionReport;
mod trace_export;
pub use trace_export::*;

mod storage_compression;
pub use storage_compression::*;
pub mod storage_features;
pub use storage_features::*;
mod storage;
pub use storage::{SessionStorageBytes, SessionStorageUsage, StorageMaintenanceStatus};

/// Provider output types generated from `bpdl/provider-output.bpdl`, shared with the
/// model-provider contract.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/provider_output.rs"));
}
pub use bpdl::provider_output::{
    ReasoningActivityEvent, ReasoningActivityStatus, ReasoningContentKind, ReasoningContentRole,
};

mod original_usage;
pub use original_usage::{
    MAX_ORIGINAL_USAGE_BYTES, MAX_ORIGINAL_USAGE_REPORTS, OriginalUsage, OriginalUsageReport,
    UsageCaptureIssue,
};

mod usage_query;
pub use usage_query::{
    MAX_SESSION_USAGE_PAGE_SIZE, SessionUsageEntry, SessionUsageEvidence, SessionUsageGeneration,
    SessionUsagePage, SessionUsageQuery,
};
mod cost;
pub use cost::{SessionCostRange, SessionRepriceReport, SessionUsageSource, SessionUsageValuation};

mod context_management;
pub use context_management::{
    LocalContextEstimate, ModelRequestIdentity, ProviderContextSnapshot,
    ProviderContextSnapshotOrigin, RequestContextObservation, RequestContextOccupancy,
    RequestContextTokenCount,
};

/// Context blocks an application supplies with one submission.
pub mod turn_context;
pub use turn_context::{
    MAX_TURN_CONTEXT_BLOCKS, MAX_TURN_CONTEXT_BYTES, MAX_TURN_CONTEXT_LABEL_BYTES, TurnContext,
    TurnContextBlock, TurnContextError, render_turn_context_blocks,
};

/// Descriptive record of the application that created a session.
pub mod origin;
pub use origin::{
    MAX_SESSION_ORIGIN_APP_ID_BYTES, MAX_SESSION_ORIGIN_CONTEXT_ENTRIES,
    MAX_SESSION_ORIGIN_CONTEXT_KEY_BYTES, MAX_SESSION_ORIGIN_CONTEXT_VALUE_BYTES,
    MAX_SESSION_ORIGIN_DISPLAY_NAME_BYTES, SESSION_ORIGIN_VERSION, SessionOrigin,
    SessionOriginError, SessionOriginFilter,
};

/// Read-only discovery selection; does not change session execution context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionDiscoveryScope {
    /// Include sessions and imports in this directory.
    ///
    /// [`SessionApplication::session_catalog_page`] leaves out imports that are not native sessions
    /// yet, and reports the page as degraded.
    WorkingDirectory(PathBuf),
    /// Native Bcode sessions across configured readable locations.
    AllWorkingDirectories,
}

/// Catalog filtering, applied to bounded candidate pages.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCatalogQuery {
    /// Case-insensitive title or working-directory substring.
    pub text: Option<String>,
    /// Only sessions whose recorded origin matches. Sessions without a readable origin never
    /// match and are counted as unclassified on the page.
    #[serde(default)]
    pub origin: Option<SessionOriginFilter>,
}

/// Stable activity-order boundary for bounded catalog pagination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCatalogPosition {
    /// Most recent activity timestamp.
    pub updated_at_ms: u64,
    /// Creation timestamp, used to break activity ties.
    pub created_at_ms: u64,
    /// Final deterministic identity tie-breaker.
    pub id: SessionId,
}

impl SessionCatalogPosition {
    /// The position of a session with this summary.
    #[must_use]
    pub const fn of(summary: &SessionSummary) -> Self {
        Self {
            updated_at_ms: summary.updated_at_ms,
            created_at_ms: summary.created_at_ms,
            id: summary.id,
        }
    }

    /// Ordering shared by catalog queries and cross-location merges.
    #[must_use]
    pub const fn sort_key(self) -> (std::cmp::Reverse<u64>, std::cmp::Reverse<u64>, SessionId) {
        (
            std::cmp::Reverse(self.updated_at_ms),
            std::cmp::Reverse(self.created_at_ms),
            self.id,
        )
    }
}

/// Restartable catalog continuation, not a durable snapshot or authority token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCatalogCursor {
    /// Selection that produced this cursor.
    pub scope: SessionDiscoveryScope,
    /// Filter that produced this cursor.
    pub query: SessionCatalogQuery,
    /// Revision observed when reading the page; updates do not invalidate the ordering boundary.
    pub revision: u64,
    /// Location index breaking ties between identical candidate keys.
    pub location_index: usize,
    /// Last examined activity-order boundary, including filtered or damaged candidates.
    pub after: Option<SessionCatalogPosition>,
}

/// One bounded catalog candidate window, ordered by most recent activity across locations.
/// Empty results may still have a continuation. Concurrent updates do not form a snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCatalogPage {
    /// Visible session summaries; never more than the requested bounded limit.
    pub sessions: Vec<SessionSummary>,
    /// Discovery degradation remains visible.
    pub catalog_status: SessionCatalogStatus,
    /// Per-location discovery status.
    pub catalog_sources: Vec<SessionCatalogSourceStatus>,
    /// Revision for invalidation, not durable snapshot isolation.
    pub catalog_revision: u64,
    /// Continue, or restart with no cursor. No total-result ceiling is imposed.
    pub next_cursor: Option<SessionCatalogCursor>,
    /// Examined candidates that an origin filter could not classify because their origin cache
    /// was unreadable. Zero when the query has no origin filter.
    #[serde(default)]
    pub unclassified_origin_count: usize,
}

/// Session catalog discovery status, versioned by the enclosing application protocol.
///
/// This describes derived discovery state, not canonical session validity or authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SessionCatalogStatus {
    /// Discovery has not started.
    #[default]
    NotStarted,
    /// Discovery is in progress.
    Loading,
    /// Discovery completed successfully.
    Loaded,
    /// Discovery returned partial results with a diagnostic.
    Degraded(String),
    /// Discovery failed with a diagnostic.
    Failed(String),
}

/// Per-source catalog discovery state, versioned by the enclosing application protocol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCatalogSourceStatus {
    /// Stable discovery source identifier.
    pub source_id: String,
    /// Human-readable discovery source name.
    pub display_name: String,
    /// Current discovery state.
    pub status: SessionCatalogStatus,
    /// Last update in milliseconds since the Unix epoch; zero when unavailable.
    #[serde(default)]
    pub updated_at_ms: u64,
}

/// Runtime selections restored from a session, versioned by the enclosing application protocol.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRuntimeSelection {
    /// Exact account reference accompanying an explicit model selection.
    #[serde(default)]
    pub account_reference: Option<String>,
    /// Selected agent profile.
    #[serde(default)]
    pub agent_id: Option<String>,
    /// Selected provider plugin.
    #[serde(default)]
    pub provider_plugin_id: Option<String>,
    /// User-facing requested model identifier.
    #[serde(default)]
    pub requested_model_id: Option<String>,
    /// Concrete effective model identifier when known.
    #[serde(default)]
    pub effective_model_id: Option<String>,
    /// Compatibility model field retained for existing callers and serialized payloads.
    #[serde(default)]
    pub model_id: Option<String>,
    /// Selected reasoning effort.
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// Selected reasoning-summary mode.
    #[serde(default)]
    pub reasoning_summary: Option<String>,
}

/// Maximum byte count accepted by a single session artifact range read.
pub const MAX_SESSION_ARTIFACT_RANGE_BYTES: u32 = 1024 * 1024;

/// Bounded session artifact byte range, versioned by the enclosing application protocol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionArtifactRange {
    /// Artifact identity within the session.
    pub artifact_id: String,
    /// Canonical artifact reference key.
    pub reference_key: String,
    /// Declared media type, when available.
    pub content_type: Option<String>,
    /// Starting byte offset of this range.
    pub offset: u64,
    /// Current artifact length.
    pub total_bytes: u64,
    /// Length declared by the artifact reference.
    pub reference_bytes: Option<u64>,
    /// Revision of the artifact reference.
    pub reference_revision: u64,
    /// Whether the artifact reference is finalized.
    pub finalized: bool,
    /// Event sequence finalizing the reference.
    pub finalized_event_seq: Option<u64>,
    /// Reported artifact availability.
    pub availability: Option<String>,
    /// Whether the producer reports the artifact complete.
    pub complete: Option<bool>,
    /// Declared SHA-256 checksum, when available.
    pub checksum_sha256: Option<String>,
    /// Bytes in the requested bounded range.
    pub bytes: Vec<u8>,
}

impl SessionArtifactRange {
    /// Return the offset immediately after this response.
    #[must_use]
    pub fn next_offset(&self) -> u64 {
        self.offset
            .saturating_add(u64::try_from(self.bytes.len()).unwrap_or(u64::MAX))
    }

    /// Return whether this response reaches the current artifact EOF.
    #[must_use]
    pub fn is_eof(&self) -> bool {
        self.next_offset() >= self.total_bytes
    }
}

/// Scope for durable composer draft persistence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComposerDraftScope {
    /// Draft belongs to a persisted session.
    Session { session_id: SessionId },
    /// Draft belongs to the unsaved draft session for the launch working directory.
    DraftSession { launch_working_directory: PathBuf },
}

/// Placement behavior for submitted user prompts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptPlacement {
    /// Steer the active turn: the prompt is delivered at the turn's next safe boundary (before
    /// its next model request, or when the model would otherwise end the turn).
    ///
    /// When no compatible turn is running the prompt is accepted as a follow-up instead, and
    /// the accepted submission's target says so. Steering whose turn ends before delivering it
    /// is carried forward as a follow-up.
    #[default]
    Steering,
    /// Queue the prompt to run as a follow-up turn after the active turn finishes.
    FollowUp,
}

impl PromptPlacement {
    /// Return whether this placement is the wire-compatible default.
    #[must_use]
    pub const fn is_steering(placement: &Self) -> bool {
        matches!(placement, Self::Steering)
    }
}

/// Disposition for an accepted user prompt or skill invocation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageAcceptanceDisposition {
    /// Accepted as a new turn that can start immediately.
    #[default]
    StartedTurn,
    /// Accepted as steering for the active turn; delivered at its next safe boundary, not yet.
    AppliedSteering,
    /// Accepted as a follow-up requested for after the active turn.
    QueuedFollowUp,
    /// Accepted behind already queued session work.
    QueuedTurn,
}

impl MessageAcceptanceDisposition {
    /// Return whether the disposition is the wire-compatible default.
    #[must_use]
    pub const fn is_default(disposition: &Self) -> bool {
        matches!(disposition, Self::StartedTurn)
    }
}

/// Result returned after a user message or skill invocation is accepted.
///
/// This reports placement and queue state, not a durable turn receipt or completion.
/// Callers requiring canonical admission identity should use [`TurnAdmission`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageAcceptance {
    /// Whether the accepted message was queued.
    pub queued: bool,
    /// Reported position in the queue, when available.
    pub queue_position: Option<u32>,
    /// Reported placement of the accepted message.
    pub disposition: MessageAcceptanceDisposition,
}

impl MessageAcceptance {
    /// Acceptance for compatibility responses that only report message delivery.
    ///
    /// The default disposition does not establish a durable turn identity or outcome.
    #[must_use]
    pub const fn sent() -> Self {
        Self {
            queued: false,
            queue_position: None,
            disposition: MessageAcceptanceDisposition::StartedTurn,
        }
    }
}

/// Pending permission checkpoint observation, not an authorization decision.
///
/// The checkpoint may resolve after inspection. Tool arguments are untrusted input;
/// authorization remains owned by the permission policy and resolution operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionSummary {
    /// Identity of the pending checkpoint.
    pub permission_id: String,
    /// Host-authenticated notification destination; the source session remains authoritative.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interaction_route: Option<ExecutionInteractionRoute>,
    /// Canonical session requesting permission.
    pub session_id: SessionId,
    /// Tool invocation requesting permission.
    pub tool_call_id: String,
    /// Reported tool name.
    pub tool_name: String,
    /// Serialized tool arguments for inspection.
    pub arguments_json: String,
    /// Complete-batch correlation for grouped permission consumers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<PermissionBatchCorrelation>,
    /// Agent profile associated with the request.
    pub agent_id: String,
    /// Policy source reported by the permission owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_source: Option<String>,
    /// Policy explanation reported by the permission owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_reason: Option<String>,
    /// Whether the permission owner supports remembering this decision.
    #[serde(default)]
    pub can_remember_policy: bool,
    /// Resources the request reaches (URLs it fetches), from the policy's operation facts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resources: Vec<String>,
    /// Choices that approve the request and remember it as permission rules.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remember_options: Vec<PermissionRememberOption>,
    /// What asks, when it is not a tool call ([`Self::tool_call_id`] is then empty).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<PermissionOwner>,
    /// The native agent's own request this stands for, when a harness asks rather than a Bcode
    /// tool ([`Self::tool_call_id`] is then empty). Views of the session that already present its
    /// native requests leave this one out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_request: Option<NativeRequestIdentity>,
}

/// Identity of a native agent's request within its session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeRequestIdentity {
    /// Ownership generation of the native conversation that asked.
    pub generation: u64,
    /// Id the harness gave the request.
    pub request_id: String,
}

/// What a permission request belongs to when it is not a tool call.
///
/// Tool-call requests carry no owner (their [`PermissionSummary::tool_call_id`] names the
/// call). Other owners leave the tool call id empty.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PermissionOwner {
    /// The external resources of a `page` fence in an assistant message.
    Page {
        /// Page identity.
        page_id: String,
        /// SHA-256 (hex) of the fence's sanitized HTML, identifying the fence version.
        source_digest: String,
        /// Canonical sequence of the message that holds the fence.
        message_sequence: u64,
    },
}

pub use bcode_page_models::PageResourceIssue;

/// Host (with port) a browser connects to for `url`: without user information, and with tabs,
/// line breaks and backslashes read as browsers read them. Text without a scheme starts with
/// the host.
fn url_host(url: &str) -> String {
    let url: String = url
        .trim_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    let rest = match url.split_once(':') {
        Some((scheme, rest))
            if ["http", "https"]
                .iter()
                .any(|web| scheme.eq_ignore_ascii_case(web)) =>
        {
            rest.trim_start_matches(['/', '\\'])
        }
        _ => url.split_once("://").map_or(url.as_str(), |(_, rest)| rest),
    };
    let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or_default();
    authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host)
        .to_owned()
}

/// Hosts (with ports, without user information) of `urls`, in order, without repeats.
#[must_use]
pub fn url_hosts(urls: &[String]) -> Vec<String> {
    let mut hosts: Vec<String> = Vec::new();
    for url in urls {
        let host = url_host(url);
        if !host.is_empty() && !hosts.contains(&host) {
            hosts.push(host);
        }
    }
    hosts
}

impl PermissionOwner {
    /// What the request asks, in the owner's words, for approval surfaces
    /// (`This page wants to load 1 external resource from cdn.jsdelivr.net`). `resources` are
    /// the URLs the request reaches.
    #[must_use]
    pub fn headline(&self, resources: &[String]) -> String {
        match self {
            Self::Page { .. } => {
                let count = resources.len();
                let hosts = url_hosts(resources);
                let mut text = format!(
                    "This page wants to load {count} external resource{}",
                    if count == 1 { "" } else { "s" }
                );
                if !hosts.is_empty() {
                    text.push_str(" from ");
                    text.push_str(&hosts.join(", "));
                }
                text
            }
        }
    }

    /// Short name of what asks (`page builds`), where a surface names the requester.
    #[must_use]
    pub fn subject(&self) -> String {
        match self {
            Self::Page { page_id, .. } => format!("page {page_id}"),
        }
    }
}

/// What a remembered permission choice covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionRememberScope {
    /// Exactly the URLs of the request.
    ExactUrls,
    /// Every URL on the hosts of the request.
    Hosts,
}

/// One permission rule a remembered choice adds, in the policy owner's own pattern syntax.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRuleProposal {
    /// Permission category (`web`, `read`, ...).
    pub category: String,
    /// Rule pattern.
    pub pattern: String,
    /// Rule action (`allow`, `ask` or `deny`).
    pub action: String,
}

/// A choice that approves a request and remembers it as permission rules of the requesting
/// agent. Proposed by the permission policy from the request's operation facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRememberOption {
    /// What the choice covers.
    pub scope: PermissionRememberScope,
    /// The rules it adds.
    pub rules: Vec<PermissionRuleProposal>,
}

impl PermissionRememberScope {
    /// Stable wire name (its serialized form).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExactUrls => "exact_urls",
            Self::Hosts => "hosts",
        }
    }
}

impl PermissionRememberOption {
    /// The choice's label on an approval surface.
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match (self.scope, self.rules.len() > 1) {
            (PermissionRememberScope::Hosts, false) => "always allow this host",
            (PermissionRememberScope::Hosts, true) => "always allow these hosts",
            (PermissionRememberScope::ExactUrls, false) => "always allow this URL",
            (PermissionRememberScope::ExactUrls, true) => "always allow these URLs",
        }
    }
}

/// Explicit destination for execution interaction notifications.
///
/// Routing grants no permission to decide requests and does not copy canonical history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionInteractionRoute {
    /// Route contract version; currently 1.
    pub version: u32,
    /// Session whose authorized clients should see requests from this execution.
    pub destination_session_id: SessionId,
}

/// Pending renderer-neutral permission checkpoint.
impl PermissionSummary {
    /// Whether this canonical request is addressed to a session's interaction view.
    #[must_use]
    pub fn is_addressed_to(&self, session_id: SessionId) -> bool {
        self.session_id == session_id
            || self.interaction_route.as_ref().is_some_and(|route| {
                route.version == 1 && route.destination_session_id == session_id
            })
    }
}

/// Pending renderer-neutral invocation exchange associated with a canonical session.
///
/// This is an observation, not a reservation or durable resume token. The exchange may
/// be resolved or cancelled after it is listed. Consumers must interpret the request
/// using its producer-owned schema identity; observing a schema version does not imply
/// support for that version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingToolExchangeSummary {
    /// Host-validated notification destination; resolution remains source-owned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interaction_route: Option<ExecutionInteractionRoute>,
    /// Canonical session containing the pending exchange.
    pub session_id: SessionId,
    /// Producer-owned request, including its schema identity and payload.
    pub request: ToolExchangeRequest,
    /// Whether the session owns the exchange: the invocation that asked went on without an
    /// answer, so nothing waits for one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
    /// The native agent's own request this stands for, when a harness asks rather than a Bcode
    /// tool. Views of the session that already present its native requests leave this one out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_request: Option<NativeRequestIdentity>,
}

impl PendingToolExchangeSummary {
    /// Whether a session should present this source-owned request.
    #[must_use]
    pub fn is_addressed_to(&self, session_id: SessionId) -> bool {
        self.session_id == session_id
            || self.interaction_route.as_ref().is_some_and(|route| {
                route.version == 1 && route.destination_session_id == session_id
            })
    }
}

/// Stable zero-based position of one semantic output unit within a provider round.
///
/// The host rebases provider-round positions into the application turn's ordering domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TurnOutputPosition(u64);

impl TurnOutputPosition {
    /// Create a turn output position.
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Return the zero-based position.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Renderer-neutral state for one tool invocation reconstructed from raw session events.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolInvocationProjection {
    /// Provider tool call identifier.
    pub tool_call_id: String,
    /// Plugin that produced/owns the tool, when known.
    pub producer_plugin_id: Option<String>,
    /// Tool name requested by the model.
    pub tool_name: Option<String>,
    /// Raw JSON arguments requested by the model.
    pub arguments_json: Option<String>,
    /// Working directory captured for this invocation.
    pub working_directory: Option<PathBuf>,
    /// Current lifecycle status.
    pub status: ToolInvocationProjectionStatus,
    /// Raw final text result returned by the tool, when finished.
    pub result_text: Option<String>,
    /// Whether the final tool result was an error.
    pub is_error: Option<bool>,
    /// Raw semantic result returned by the tool.
    pub raw_result: Option<ToolInvocationResult>,
    /// Latest retained plugin-owned presentation at the terminal boundary.
    pub presentation: Option<bcode_tool_models::ToolPresentationUpdate>,
    /// Tool start time as UNIX epoch milliseconds, when known.
    pub started_at_ms: Option<u64>,
    /// Tool finish time as UNIX epoch milliseconds, when known.
    pub finished_at_ms: Option<u64>,
    /// Authoritative terminal duration in milliseconds, when known.
    pub duration_ms: Option<u64>,
}

/// Renderer-neutral tool invocation lifecycle status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ToolInvocationProjectionStatus {
    /// Request was observed but no stream/final result has been seen.
    #[default]
    Requested,
    /// Canonical invocation lifecycle reported the tool as running.
    Running,
    /// The invocation is active but waiting for external input or a resource.
    Waiting,
    /// The invocation completed successfully or produced a final result.
    Finished,
    /// The owning invocation or turn was cancelled.
    Cancelled,
    /// The invocation lifecycle completed with an error.
    Failed,
}

/// Build renderer-neutral tool invocation projections from chronological session events.
///
/// The result is ordered by tool call id, not by time.
#[must_use]
pub fn build_tool_invocation_projections(events: &[SessionEvent]) -> Vec<ToolInvocationProjection> {
    let mut projections = BTreeMap::new();
    let mut working_directory = None;
    for event in events {
        match &event.kind {
            SessionEventKind::SessionCreated {
                working_directory: created_working_directory,
                ..
            } if !created_working_directory.as_os_str().is_empty() => {
                working_directory = Some(created_working_directory.clone());
            }
            SessionEventKind::WorkingDirectoryChanged {
                new_working_directory,
                ..
            } => working_directory = Some(new_working_directory.clone()),
            _ => {}
        }
        apply_tool_invocation_projection_event(&mut projections, event);
        if let SessionEventKind::ToolCallRequested { tool_call_id, .. } = &event.kind
            && let Some(projection) = projections.get_mut(tool_call_id)
            && projection.working_directory.is_none()
        {
            projection.working_directory.clone_from(&working_directory);
        }
    }
    projections.into_values().collect()
}

/// Apply a tool projection event after caller-owned allocation admission.
///
/// The admission callback borrows both the existing aggregates and the event,
/// and runs before this function inserts, clones, or changes projection state.
/// An admission error leaves the projections unchanged. Accepted events use
/// exactly the same semantic implementation as the unguarded projection API.
///
/// This hook does not itself calculate a growth bound. In particular, approving
/// only the event's serialized length or inspecting a cloned candidate is not
/// sufficient admission for a capacity-bounded observation. The caller must
/// admit all affected retained and transient copies using the owning nested
/// type utilities and the allocation policy of the projection implementation.
///
/// # Errors
/// Returns the admission callback's error before applying the event.
pub fn try_apply_tool_invocation_projection_event<E>(
    projections: &mut BTreeMap<String, ToolInvocationProjection>,
    event: &SessionEvent,
    admit: impl FnOnce(&BTreeMap<String, ToolInvocationProjection>, &SessionEvent) -> Result<(), E>,
) -> Result<(), E> {
    admit(projections, event)?;
    apply_tool_invocation_projection_event(projections, event);
    Ok(())
}

/// Inspect a tool projection map without cloning keys or nested projections.
///
/// The root is depth one and copies are zero; callers charge their enclosing
/// state copy separately. Each map entry charges its key, slot and projection.
///
/// # Errors
/// Returns an error on resource exhaustion or checked counter overflow.
pub fn inspect_tool_projection_map(
    projections: &BTreeMap<String, ToolInvocationProjection>,
    limits: &retention::ObservationRetentionLimits,
) -> Result<retention::ObservationRetentionUsage, retention::ObservationRetentionExceeded> {
    let mut usage = retention::ObservationRetentionUsage::collection(0, 1);
    usage.check(*limits)?;
    for (key, projection) in projections {
        usage.try_add(
            tool_projection_entry_usage(key, projection, limits)?,
            *limits,
        )?;
    }
    Ok(usage)
}

fn tool_projection_entry_usage(
    key: &String,
    projection: &ToolInvocationProjection,
    limits: &retention::ObservationRetentionLimits,
) -> Result<retention::ObservationRetentionUsage, retention::ObservationRetentionExceeded> {
    let mut nested_limits = *limits;
    nested_limits.depth = limits
        .depth
        .checked_sub(1)
        .ok_or(retention::ObservationRetentionExceeded)?;
    let mut usage = retention_events::inspect_tool_projection(projection, &nested_limits)?;
    usage.depth = usage
        .depth
        .checked_add(1)
        .ok_or(retention::ObservationRetentionExceeded)?;
    usage.try_add(
        retention::ObservationRetentionUsage::string(key, 2),
        *limits,
    )?;
    usage.try_add(
        retention::ObservationRetentionUsage {
            collection_entries: 1,
            ..retention::ObservationRetentionUsage::default()
        },
        *limits,
    )?;
    Ok(usage)
}

const fn tool_projection_event_key(event: &SessionEvent) -> Option<&String> {
    match &event.kind {
        SessionEventKind::ToolCallRequested { tool_call_id, .. }
        | SessionEventKind::PositionedToolCallRequested { tool_call_id, .. } => Some(tool_call_id),
        SessionEventKind::ToolInvocationLifecycle { event } => Some(&event.invocation_id),
        SessionEventKind::ToolInvocationResultRecorded { record } => Some(&record.invocation_id),
        _ => None,
    }
}

fn tool_projection_peak_usage(
    projections: &BTreeMap<String, ToolInvocationProjection>,
    event: &SessionEvent,
    key: &String,
    limits: &retention::ObservationRetentionLimits,
) -> Result<
    (
        retention::ObservationRetentionUsage,
        retention::ObservationRetentionUsage,
    ),
    retention::ObservationRetentionExceeded,
> {
    let old = projections.get_key_value(key).map_or_else(
        || Ok(retention::ObservationRetentionUsage::default()),
        |(key, projection)| tool_projection_entry_usage(key, projection, limits),
    )?;
    let source_limits = retention::SessionObservationSourceLimits {
        max_scalar_capacity_bytes: limits.scalar_capacity_bytes,
        max_collection_entries: limits.collection_entries,
        max_value_nodes: limits.value_nodes,
        max_depth: limits.depth,
        max_queued_events: limits.copies,
        max_in_flight_events: 0,
    };
    let mut input = retention_events::inspect_durable(event, &source_limits)?;
    input.copies = 0;
    // The original entry remains charged in the ledger. Reserve one cloned
    // candidate entry and one incoming event payload: checked replacement uses
    // fresh clones, never clone_from's amortized growth. While replacing a
    // field its old candidate value and fresh incoming value coexist.
    let mut peak = retention::ObservationRetentionUsage::collection(0, 1);
    peak.copies = 1;
    peak.check(*limits)?;
    peak.try_add(old, *limits)?;
    peak.try_add(input, *limits)?;
    if !projections.contains_key(key) {
        // New map slot, default projection fields, and its invocation-id copy.
        peak.try_add(
            tool_projection_entry_usage(key, &ToolInvocationProjection::default(), limits)?,
            *limits,
        )?;
        peak.try_add(
            retention::ObservationRetentionUsage::string(key, 2),
            *limits,
        )?;
    }
    // The ordinary entry lookup constructs a transient owned key even when
    // the candidate already contains the invocation.
    peak.try_add(
        retention::ObservationRetentionUsage::string(key, 2),
        *limits,
    )?;
    Ok((peak, old))
}

/// Atomically apply an observation tool projection with pre-allocation admission.
///
/// `ledger` must already include this map's usage (as returned by
/// [`inspect_tool_projection_map`]) plus any other caller-owned retained values.
/// A conservative peak covers a one-entry candidate, cloned keys, nested
/// replacements and retained/temporary overlap before any allocation. The
/// ordinary reducer remains the semantic implementation; unrelated events are
/// no-ops. Successful commit releases the temporary reservation and replaced
/// entry only after their owned values have been dropped.
///
/// # Errors
/// Rejects a non-current schema, structural exhaustion, arithmetic overflow,
/// or an inconsistent caller ledger. Failure leaves the map and ledger unchanged.
pub fn apply_tool_invocation_projection_event_bounded(
    projections: &mut BTreeMap<String, ToolInvocationProjection>,
    event: &SessionEvent,
    ledger: &mut retention::ObservationRetentionUsage,
    limits: &retention::ObservationRetentionLimits,
) -> Result<(), retention::ObservationRetentionExceeded> {
    if event.schema_version != CURRENT_SESSION_EVENT_SCHEMA_VERSION {
        return Err(retention::ObservationRetentionExceeded);
    }
    let Some(key) = tool_projection_event_key(event) else {
        return Ok(());
    };
    let (peak, old) = tool_projection_peak_usage(projections, event, key, limits)?;
    let original = *ledger;
    let mut reserved = original;
    reserved.try_add(peak, *limits)?;
    *ledger = reserved;
    let transaction = (|| {
        let mut candidate = BTreeMap::new();
        if let Some((old_key, projection)) = projections.get_key_value(key) {
            candidate.insert(old_key.clone(), projection.clone());
        }
        apply_tool_invocation_projection_event_with_policy(&mut candidate, event, false);
        let Some((new_key, projection)) = candidate.into_iter().next() else {
            return Err(retention::ObservationRetentionExceeded);
        };
        // This is reconciliation of pre-admitted storage, not admission after
        // construction. The conservative peak is still held during commit.
        // BTreeMap::insert preserves the existing key, including spare capacity.
        let retained_key = projections
            .get_key_value(key)
            .map_or(&new_key, |(key, _)| key);
        let retained = tool_projection_entry_usage(retained_key, &projection, limits)?;
        let mut committed = original;
        committed.try_release(old)?;
        committed.try_add(retained, *limits)?;
        Ok((new_key, projection, committed))
    })();
    match transaction {
        Ok((key, projection, committed)) => {
            drop(projections.insert(key, projection));
            *ledger = committed;
            Ok(())
        }
        Err(error) => {
            *ledger = original;
            Err(error)
        }
    }
}

/// Apply one session event to a renderer-neutral tool invocation projection map.
pub fn apply_tool_invocation_projection_event(
    projections: &mut BTreeMap<String, ToolInvocationProjection>,
    event: &SessionEvent,
) {
    apply_tool_invocation_projection_event_with_policy(projections, event, true);
}

fn replace_projection_value<T: Clone>(target: &mut T, source: &T, reuse_capacity: bool) {
    if reuse_capacity {
        target.clone_from(source);
    } else {
        *target = source.clone();
    }
}

fn apply_tool_invocation_projection_event_with_policy(
    projections: &mut BTreeMap<String, ToolInvocationProjection>,
    event: &SessionEvent,
    reuse_capacity: bool,
) {
    match &event.kind {
        SessionEventKind::ToolCallRequested {
            tool_call_id,
            producer_plugin_id,
            tool_name,
            arguments_json,
            working_directory,
            ..
        }
        | SessionEventKind::PositionedToolCallRequested {
            tool_call_id,
            producer_plugin_id,
            tool_name,
            arguments_json,
            working_directory,
            ..
        } => {
            let projection = tool_invocation_projection_mut(projections, tool_call_id);
            replace_projection_value(
                &mut projection.producer_plugin_id,
                producer_plugin_id,
                reuse_capacity,
            );
            projection.tool_name = Some(tool_name.clone());
            projection.arguments_json = Some(arguments_json.clone());
            replace_projection_value(
                &mut projection.working_directory,
                working_directory,
                reuse_capacity,
            );
            projection.started_at_ms.get_or_insert(event.timestamp_ms);
        }
        SessionEventKind::ToolInvocationLifecycle { event: lifecycle } => {
            let projection = tool_invocation_projection_mut(projections, &lifecycle.invocation_id);
            if is_terminal_projection_status(projection.status) {
                return;
            }
            match lifecycle.stage {
                ToolInvocationLifecycleStage::Started => {
                    projection.status = ToolInvocationProjectionStatus::Running;
                    projection.started_at_ms = Some(event.timestamp_ms);
                }
                ToolInvocationLifecycleStage::Progress => {
                    projection.status = ToolInvocationProjectionStatus::Running;
                    projection.started_at_ms.get_or_insert(event.timestamp_ms);
                }
                ToolInvocationLifecycleStage::Waiting => {
                    projection.status = ToolInvocationProjectionStatus::Waiting;
                    projection.started_at_ms.get_or_insert(event.timestamp_ms);
                }
                ToolInvocationLifecycleStage::Completed => {
                    projection.status = ToolInvocationProjectionStatus::Finished;
                    apply_projection_terminal_timing(projection, lifecycle, event.timestamp_ms);
                }
                ToolInvocationLifecycleStage::Cancelled => {
                    projection.status = ToolInvocationProjectionStatus::Cancelled;
                    apply_projection_terminal_timing(projection, lifecycle, event.timestamp_ms);
                }
                ToolInvocationLifecycleStage::Failed => {
                    projection.status = ToolInvocationProjectionStatus::Failed;
                    projection.is_error = Some(true);
                    apply_projection_terminal_timing(projection, lifecycle, event.timestamp_ms);
                }
            }
        }
        SessionEventKind::ToolInvocationResultRecorded { record } => {
            let projection = tool_invocation_projection_mut(projections, &record.invocation_id);
            apply_projection_result(projection, record, event.timestamp_ms, reuse_capacity);
        }
        _ => {}
    }
}

// A terminal lifecycle owns status and finish time. The first result can enrich
// its missing payload, but repeated results cannot replace an accepted result.
fn apply_projection_result(
    projection: &mut ToolInvocationProjection,
    record: &ToolInvocationResultRecord,
    timestamp_ms: u64,
    reuse_capacity: bool,
) {
    if is_terminal_projection_status(projection.status) {
        if projection.result_text.is_none() {
            projection.result_text = Some(record.model_output.clone());
            projection.is_error.get_or_insert(record.is_error);
            if projection.raw_result.is_none() {
                replace_projection_value(
                    &mut projection.raw_result,
                    &record.result,
                    reuse_capacity,
                );
            }
            replace_projection_value(
                &mut projection.presentation,
                &record.presentation,
                reuse_capacity,
            );
            if projection.duration_ms.is_none() {
                projection.duration_ms = record
                    .result
                    .as_ref()
                    .and_then(tool_result_duration_ms)
                    .or_else(|| projection_wall_duration_ms(projection, timestamp_ms));
            }
        }
        return;
    }
    projection.status = ToolInvocationProjectionStatus::Finished;
    projection.result_text = Some(record.model_output.clone());
    projection.is_error = Some(record.is_error);
    replace_projection_value(&mut projection.raw_result, &record.result, reuse_capacity);
    replace_projection_value(
        &mut projection.presentation,
        &record.presentation,
        reuse_capacity,
    );
    projection.finished_at_ms = Some(timestamp_ms);
    projection.duration_ms = record
        .result
        .as_ref()
        .and_then(tool_result_duration_ms)
        .or_else(|| projection_wall_duration_ms(projection, timestamp_ms));
}

const fn is_terminal_projection_status(status: ToolInvocationProjectionStatus) -> bool {
    matches!(
        status,
        ToolInvocationProjectionStatus::Finished
            | ToolInvocationProjectionStatus::Cancelled
            | ToolInvocationProjectionStatus::Failed
    )
}

fn apply_projection_terminal_timing(
    projection: &mut ToolInvocationProjection,
    lifecycle: &ToolInvocationLifecycleEvent,
    timestamp_ms: u64,
) {
    projection.finished_at_ms = Some(timestamp_ms);
    projection.duration_ms = lifecycle
        .metadata
        .get("duration_ms")
        .and_then(serde_json::Value::as_u64)
        .or_else(|| projection_wall_duration_ms(projection, timestamp_ms));
}

fn projection_wall_duration_ms(
    projection: &ToolInvocationProjection,
    finished_at_ms: u64,
) -> Option<u64> {
    projection
        .started_at_ms
        .map(|started_at_ms| finished_at_ms.saturating_sub(started_at_ms))
}

fn tool_result_duration_ms(result: &ToolInvocationResult) -> Option<u64> {
    let ToolInvocationResult::Artifact { artifact } = result else {
        return None;
    };
    artifact
        .metadata
        .get("duration_ms")
        .and_then(serde_json::Value::as_u64)
}

fn tool_invocation_projection_mut<'a>(
    projections: &'a mut BTreeMap<String, ToolInvocationProjection>,
    tool_call_id: &str,
) -> &'a mut ToolInvocationProjection {
    projections
        .entry(tool_call_id.to_owned())
        .or_insert_with(|| ToolInvocationProjection {
            tool_call_id: tool_call_id.to_owned(),
            ..ToolInvocationProjection::default()
        })
}

/// Stable execution-checkpoint marker carried by canonical provider events.
/// Its detail is a versioned host-owned retry checkpoint, or `None` when retired.
pub const PROVIDER_RETRY_CHECKPOINT_EVENT: &str = "provider_retry_checkpoint_v1";

#[cfg(test)]
mod checked_tool_projection_tests {
    use super::*;

    fn policy() -> retention::ObservationRetentionLimits {
        retention::ObservationRetentionLimits {
            scalar_capacity_bytes: 16384,
            collection_entries: 256,
            value_nodes: 4096,
            depth: 32,
            copies: 4,
        }
    }

    fn request(key: String, arguments: String) -> SessionEvent {
        SessionEvent {
            schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: 1,
            timestamp_ms: 12,
            session_id: SessionId::new(),
            provenance: None,
            kind: SessionEventKind::ToolCallRequested {
                tool_call_id: key,
                producer_plugin_id: None,
                tool_name: "tool".into(),
                arguments_json: arguments,
                working_directory: None,
            },
        }
    }

    #[test]
    fn bounded_projection_matches_ordinary_and_reconciles_replaced_entry() {
        let event = request("call".into(), "{}".into());
        let mut projections = BTreeMap::new();
        let mut ledger = inspect_tool_projection_map(&projections, &policy()).unwrap();
        apply_tool_invocation_projection_event_bounded(
            &mut projections,
            &event,
            &mut ledger,
            &policy(),
        )
        .unwrap();
        let mut ordinary = BTreeMap::new();
        apply_tool_invocation_projection_event(&mut ordinary, &event);
        assert_eq!(projections, ordinary);
        assert_eq!(ledger.copies, 0);
        assert_eq!(
            ledger,
            inspect_tool_projection_map(&projections, &policy()).unwrap()
        );
        let replacement = request("call".into(), "replacement".into());
        apply_tool_invocation_projection_event_bounded(
            &mut projections,
            &replacement,
            &mut ledger,
            &policy(),
        )
        .unwrap();
        apply_tool_invocation_projection_event(&mut ordinary, &replacement);
        assert_eq!(projections, ordinary);
        assert_eq!(
            ledger,
            inspect_tool_projection_map(&projections, &policy()).unwrap()
        );
    }

    #[test]
    fn bounded_projection_rejects_key_capacity_and_nested_peak_atomically() {
        let event = request("call".into(), "{}".into());
        let mut projections = BTreeMap::new();
        let mut ledger = inspect_tool_projection_map(&projections, &policy()).unwrap();
        apply_tool_invocation_projection_event_bounded(
            &mut projections,
            &event,
            &mut ledger,
            &policy(),
        )
        .unwrap();
        let before = projections.clone();
        let original = ledger;
        let mut key = String::with_capacity(32768);
        key.push_str("call");
        let oversized = request(key, "{}".into());
        assert_eq!(
            apply_tool_invocation_projection_event_bounded(
                &mut projections,
                &oversized,
                &mut ledger,
                &policy()
            ),
            Err(ObservationRetentionExceeded)
        );
        assert_eq!(projections, before);
        assert_eq!(ledger, original);
        let mut constrained = policy();
        constrained.scalar_capacity_bytes = original.scalar_capacity_bytes + 8;
        let replacement = request("call".into(), String::with_capacity(1024));
        assert_eq!(
            apply_tool_invocation_projection_event_bounded(
                &mut projections,
                &replacement,
                &mut ledger,
                &constrained
            ),
            Err(ObservationRetentionExceeded)
        );
        assert_eq!(projections, before);
        assert_eq!(ledger, original);
    }

    #[test]
    fn bounded_projection_rejects_artifact_spare_slots_and_future_schema() {
        let mut projections = BTreeMap::new();
        let mut ledger = inspect_tool_projection_map(&projections, &policy()).unwrap();
        let original = ledger;
        let mut event = request("call".into(), String::new());
        event.kind = SessionEventKind::ToolInvocationResultRecorded {
            record: ToolInvocationResultRecord {
                invocation_id: "call".into(),
                model_output: String::new(),
                is_error: false,
                content: Vec::with_capacity(1024),
                presentation: None,
                result: None,
            },
        };
        assert_eq!(
            apply_tool_invocation_projection_event_bounded(
                &mut projections,
                &event,
                &mut ledger,
                &policy()
            ),
            Err(ObservationRetentionExceeded)
        );
        assert!(projections.is_empty());
        assert_eq!(ledger, original);
        event = request("call".into(), String::new());
        event.schema_version += 1;
        assert_eq!(
            apply_tool_invocation_projection_event_bounded(
                &mut projections,
                &event,
                &mut ledger,
                &policy()
            ),
            Err(ObservationRetentionExceeded)
        );
        assert!(projections.is_empty());
        assert_eq!(ledger, original);
    }

    #[test]
    fn existing_spare_capacity_key_is_preserved_and_charged_on_replacement() {
        let mut key = String::with_capacity(1024);
        key.push('x');
        let mut projections = BTreeMap::from([(
            key,
            ToolInvocationProjection {
                tool_call_id: "x".into(),
                ..ToolInvocationProjection::default()
            },
        )]);
        let event = request("x".into(), "{}".into());
        let mut ledger = inspect_tool_projection_map(&projections, &policy()).unwrap();
        apply_tool_invocation_projection_event_bounded(
            &mut projections,
            &event,
            &mut ledger,
            &policy(),
        )
        .unwrap();
        assert_eq!(projections.first_key_value().unwrap().0.capacity(), 1024);
        assert_eq!(
            ledger,
            inspect_tool_projection_map(&projections, &policy()).unwrap()
        );
    }

    #[test]
    fn tiny_replacements_do_not_use_amortized_clone_from_growth() {
        let mut projections = BTreeMap::from([(
            "x".into(),
            ToolInvocationProjection {
                tool_call_id: "x".into(),
                producer_plugin_id: Some(String::new()),
                working_directory: Some(PathBuf::new()),
                ..ToolInvocationProjection::default()
            },
        )]);
        let mut event = request("x".into(), String::new());
        if let SessionEventKind::ToolCallRequested {
            producer_plugin_id,
            working_directory,
            ..
        } = &mut event.kind
        {
            *producer_plugin_id = Some("p".into());
            *working_directory = Some(PathBuf::from("w"));
        }
        let original = inspect_tool_projection_map(&projections, &policy()).unwrap();
        let (peak, _) =
            tool_projection_peak_usage(&projections, &event, &"x".into(), &policy()).unwrap();
        let mut limits = policy();
        limits.scalar_capacity_bytes = original.scalar_capacity_bytes + peak.scalar_capacity_bytes;
        let mut ledger = original;
        let mut ordinary = projections.clone();
        apply_tool_invocation_projection_event(&mut ordinary, &event);
        apply_tool_invocation_projection_event_bounded(
            &mut projections,
            &event,
            &mut ledger,
            &limits,
        )
        .unwrap();
        assert_eq!(projections, ordinary);
        assert_eq!(
            projections["x"]
                .producer_plugin_id
                .as_ref()
                .unwrap()
                .capacity(),
            1
        );
        assert_eq!(
            projections["x"]
                .working_directory
                .as_ref()
                .unwrap()
                .capacity(),
            1
        );
        assert_eq!(
            ledger,
            inspect_tool_projection_map(&projections, &limits).unwrap()
        );
    }

    #[test]
    fn terminal_lifecycle_update_preserves_projection() {
        let mut projections = BTreeMap::from([(
            "x".into(),
            ToolInvocationProjection {
                tool_call_id: "x".into(),
                status: ToolInvocationProjectionStatus::Finished,
                ..ToolInvocationProjection::default()
            },
        )]);
        let mut event = request("x".into(), String::new());
        event.kind = SessionEventKind::ToolInvocationLifecycle {
            event: ToolInvocationLifecycleEvent {
                invocation_id: "x".into(),
                sequence: 1,
                stage: ToolInvocationLifecycleStage::Started,
                message: None,
                metadata: serde_json::Value::Null,
            },
        };
        let before = projections.clone();
        let mut ledger = inspect_tool_projection_map(&projections, &policy()).unwrap();
        let original = ledger;
        apply_tool_invocation_projection_event_bounded(
            &mut projections,
            &event,
            &mut ledger,
            &policy(),
        )
        .unwrap();
        assert_eq!(projections, before);
        assert_eq!(ledger, original);
    }

    #[test]
    fn nested_replacement_overlap_is_admitted_before_mutation() {
        let mut projections = BTreeMap::from([(
            "x".into(),
            ToolInvocationProjection {
                tool_call_id: "x".into(),
                result_text: Some("old result".into()),
                raw_result: Some(ToolInvocationResult::Json {
                    value: serde_json::json!({"old": ["retained"]}).to_string(),
                }),
                ..ToolInvocationProjection::default()
            },
        )]);
        let mut event = request("x".into(), String::new());
        event.kind = SessionEventKind::ToolInvocationResultRecorded {
            record: ToolInvocationResultRecord {
                invocation_id: "x".into(),
                model_output: "new result".into(),
                is_error: false,
                content: Vec::new(),
                presentation: None,
                result: Some(ToolInvocationResult::Json {
                    value: serde_json::json!({"new": ["replacement"]}).to_string(),
                }),
            },
        };
        let mut ledger = inspect_tool_projection_map(&projections, &policy()).unwrap();
        let original = ledger;
        let before = projections.clone();
        let (peak, _) =
            tool_projection_peak_usage(&projections, &event, &"x".into(), &policy()).unwrap();
        let mut limits = policy();
        limits.scalar_capacity_bytes =
            original.scalar_capacity_bytes + peak.scalar_capacity_bytes - 1;
        assert_eq!(
            apply_tool_invocation_projection_event_bounded(
                &mut projections,
                &event,
                &mut ledger,
                &limits
            ),
            Err(ObservationRetentionExceeded)
        );
        assert_eq!(projections, before);
        assert_eq!(ledger, original);
        limits.scalar_capacity_bytes += 1;
        apply_tool_invocation_projection_event_bounded(
            &mut projections,
            &event,
            &mut ledger,
            &limits,
        )
        .unwrap();
        let mut ordinary = before;
        apply_tool_invocation_projection_event(&mut ordinary, &event);
        assert_eq!(projections, ordinary);
        assert_eq!(
            ledger,
            inspect_tool_projection_map(&projections, &limits).unwrap()
        );
    }

    #[test]
    fn rejected_admission_precedes_all_projection_changes() {
        let event = SessionEvent {
            schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: 1,
            timestamp_ms: 12,
            session_id: SessionId::new(),
            provenance: None,
            kind: SessionEventKind::ToolCallRequested {
                tool_call_id: "call".into(),
                producer_plugin_id: None,
                tool_name: "tool".into(),
                arguments_json: "{}".into(),
                working_directory: None,
            },
        };
        let mut projections = BTreeMap::new();
        let result = try_apply_tool_invocation_projection_event(
            &mut projections,
            &event,
            |existing, borrowed| {
                assert!(existing.is_empty());
                assert_eq!(borrowed, &event);
                Err(ObservationRetentionExceeded)
            },
        );
        assert_eq!(result, Err(ObservationRetentionExceeded));
        assert!(projections.is_empty());
        try_apply_tool_invocation_projection_event(&mut projections, &event, |_, _| {
            Ok::<(), ObservationRetentionExceeded>(())
        })
        .unwrap();
        let mut ordinary = BTreeMap::new();
        apply_tool_invocation_projection_event(&mut ordinary, &event);
        assert_eq!(projections, ordinary);
        let before = projections.clone();
        assert!(
            try_apply_tool_invocation_projection_event(&mut projections, &event, |_, _| Err(
                ObservationRetentionExceeded
            ))
            .is_err()
        );
        assert_eq!(projections, before);
    }
}

/// Current persisted session event schema version.
///
/// Schema 59 persists the exact account reference accompanying an explicit model selection.
/// Schema 60 retains native delegation intents in child creation and admits the `always_ask`
/// turn permission mode.
/// Schema 61 retains host approval decisions committed with managed observation pages and the
/// reason given with an approval answer.
pub const CURRENT_SESSION_EVENT_SCHEMA_VERSION: u16 = 61;

/// Generates the persisted names of the event kinds from one exhaustive table, so that the
/// compiler refuses a kind without a name and no list can miss one.
macro_rules! persisted_session_event_kinds {
    ($($variant:ident => $name:literal,)+) => {
        /// Stable persisted event kinds emitted by the current session schema.
        ///
        /// Historical schema ranges and conversion policy remain migration-owned. This list is the
        /// policy-free current-format capability inventory used to prevent migration
        /// classification drift.
        pub const CURRENT_PERSISTED_SESSION_EVENT_KINDS: &[&str] = &[$($name),+];

        /// Return the stable persisted kind name for a current session event.
        #[must_use]
        pub const fn persisted_session_event_kind_name(kind: &SessionEventKind) -> &'static str {
            match kind {
                $(SessionEventKind::$variant { .. } => $name,)+
            }
        }
    };
}

persisted_session_event_kinds! {
    TurnContinuationCommitted => "turn_continuation_committed",
    DurableInteractionCommitted => "durable_interaction_committed",
    ExternalHarnessOperation => "external_harness_operation",
    ExternalBackendBound => "external_backend_bound",
    ExternalSubmissionAccepted => "external_submission_accepted",
    ExternalDeliveryObserved => "external_delivery_observed",
    ExternalObservationRecorded => "external_observation_recorded",
    ExternalInteractionResponded => "external_interaction_responded",
    SessionCreated => "session_created",
    ClientAttached => "client_attached",
    ClientDetached => "client_detached",
    SubmissionAccepted => "submission_accepted",
    SubmissionActivated => "submission_activated",
    SubmissionCancelled => "submission_cancelled",
    SubmissionRecoveryAuthorized => "submission_recovery_authorized",
    SubmissionPendingCancelled => "submission_pending_cancelled",
    SubmissionContextObserved => "submission_context_observed",
    UserMessage => "user_message",
    AssistantDelta => "assistant_delta",
    AssistantMessage => "assistant_message",
    AssistantReasoningDelta => "assistant_reasoning_delta",
    AssistantReasoningMessage => "assistant_reasoning_message",
    AssistantResponseSegment => "assistant_response_segment",
    PositionedAssistantResponseSegment => "positioned_assistant_response_segment",
    PositionedAssistantReasoningActivity => "positioned_assistant_reasoning_activity",
    PositionedToolCallRequested => "positioned_tool_call_requested",
    ToolCallRequested => "tool_call_requested",
    PermissionRequested => "permission_requested",
    PermissionResolved => "permission_resolved",
    PageResourcesResolved => "page_resources_resolved",
    DelegationQueueChanged => "delegation_queue_changed",
    OutcomeLedgerChanged => "outcome_ledger_changed",
    WorkSubmissionChanged => "work_submission_changed",
    TurnRoundChanged => "turn_round_changed",
    ModelChanged => "model_changed",
    ReasoningChanged => "reasoning_changed",
    SystemMessage => "system_message",
    AgentChanged => "agent_changed",
    ModelTurnStarted => "model_turn_started",
    ModelFeatureFidelityNegotiated => "model_feature_fidelity_negotiated",
    ModelTurnFinished => "model_turn_finished",
    ModelUsage => "model_usage",
    ContextCompacted => "context_compacted",
    ProviderContextCompacted => "provider_context_compacted",
    RequestContextObserved => "request_context_observed",
    MilestoneEvaluationRequested => "milestone_evaluation_requested",
    MilestonePublicationRequested => "milestone_publication_requested",
    MilestonePublished => "milestone_published",
    MilestoneEvaluationCompleted => "milestone_evaluation_completed",
    AutomaticTitleUpdated => "automatic_title_updated",
    SessionRenamed => "session_renamed",
    TraceEvent => "trace_event",
    SkillInvoked => "skill_invoked",
    SkillSuggested => "skill_suggested",
    SkillActivated => "skill_activated",
    SkillDeactivated => "skill_deactivated",
    SkillContextLoaded => "skill_context_loaded",
    SkillInvocationFailed => "skill_invocation_failed",
    RuntimeWorkStarted => "runtime_work_started",
    RuntimeWorkFinished => "runtime_work_finished",
    RuntimeWorkProgress => "runtime_work_progress",
    RuntimeWorkCancelRequested => "runtime_work_cancel_requested",
    ModelTurnCancelRequested => "model_turn_cancel_requested",
    ToolInvocationLifecycle => "tool_invocation_lifecycle",
    ToolInvocationResultRecorded => "tool_invocation_result_recorded",
    ToolContribution => "tool_contribution",
    ToolContributionPlaced => "tool_contribution_placed",
    ToolExchangeRequested => "tool_exchange_requested",
    ToolExchangeResolved => "tool_exchange_resolved",
    WorkingDirectoryChanged => "working_directory_changed",
    SessionImported => "session_imported",
    SessionDerived => "session_derived",
    SessionChildrenReconciled => "session_children_reconciled",
    SessionChildLinked => "session_child_linked",
    SessionChildPublished => "session_child_published",
    ChildSessionCreated => "child_session_created",
    ExecutionSessionCreated => "execution_session_created",
    AssistantReasoningActivity => "assistant_reasoning_activity",
    RalphLifecycle => "ralph_lifecycle",
    PluginStatusNote => "plugin_status_note",
    InertHistory => "inert_history",
}

/// Return the current Unix timestamp in milliseconds.
#[must_use]
pub fn current_unix_timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Unique session identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(pub Uuid);

impl SessionId {
    /// Generate a new random session identifier.
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for SessionId {
    fn default() -> Self {
        Self::new()
    }
}

impl Display for SessionId {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        Display::fmt(&self.0, f)
    }
}

impl FromStr for SessionId {
    type Err = uuid::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(value).map(Self)
    }
}

impl Serialize for SessionId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        if serializer.is_human_readable() {
            self.0.serialize(serializer)
        } else {
            serializer.serialize_str(&self.0.to_string())
        }
    }
}

impl From<SessionId> for switchy_uuid::Uuid {
    fn from(id: SessionId) -> Self {
        id.0.into()
    }
}

impl From<switchy_uuid::Uuid> for SessionId {
    fn from(id: switchy_uuid::Uuid) -> Self {
        Self(id.into())
    }
}

impl<'de> Deserialize<'de> for SessionId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        if deserializer.is_human_readable() {
            Uuid::deserialize(deserializer).map(Self)
        } else {
            let value = String::deserialize(deserializer)?;
            Uuid::parse_str(&value)
                .map(Self)
                .map_err(serde::de::Error::custom)
        }
    }
}

/// Unique session-open preparation operation identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionOpenOperationId(pub Uuid);

impl SessionOpenOperationId {
    /// Generate a new operation identifier.
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for SessionOpenOperationId {
    fn default() -> Self {
        Self::new()
    }
}

impl Display for SessionOpenOperationId {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        Display::fmt(&self.0, f)
    }
}

impl Serialize for SessionOpenOperationId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        if serializer.is_human_readable() {
            self.0.serialize(serializer)
        } else {
            serializer.serialize_str(&self.0.to_string())
        }
    }
}

impl<'de> Deserialize<'de> for SessionOpenOperationId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        if deserializer.is_human_readable() {
            Uuid::deserialize(deserializer).map(Self)
        } else {
            let value = String::deserialize(deserializer)?;
            Uuid::parse_str(&value)
                .map(Self)
                .map_err(serde::de::Error::custom)
        }
    }
}

/// Ordered stage of legacy storage preparation for session open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionMigrationStage {
    /// Waiting to acquire exclusive session maintenance ownership.
    WaitingForOwnership,
    /// Reading bounded storage-contract metadata.
    InspectingStorage,
    /// Enumerating files and bytes for a retained backup.
    PlanningBackup,
    /// Copying the retained backup.
    CopyingBackup,
    /// Verifying copied backup bytes.
    VerifyingBackup,
    /// Applying database schema migrations before projection replay.
    PreparingSchema,
    /// Reading and decoding canonical history.
    ReadingCanonicalHistory,
    /// Rebuilding all derived projections from canonical history.
    RebuildingProjections,
    /// Validating projection schemas and canonical-tail checkpoints.
    ValidatingProjections,
    /// Committing the atomic migration transaction.
    Committing,
    /// Validating post-commit write readiness.
    ValidatingWriteReadiness,
    /// Performing the final bounded session open.
    OpeningSession,
    /// Preparation completed successfully.
    Complete,
    /// Preparation terminated with a classified failure.
    Failed,
}

/// Natural unit for one determinate migration stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionMigrationProgressUnit {
    /// Files discovered or processed.
    Files,
    /// File bytes copied or verified.
    Bytes,
    /// Canonical events decoded or projected.
    Events,
}

/// Stable classification for a terminal session-open preparation failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionOpenFailureKind {
    /// Another daemon owns the session.
    OwnedByOtherDaemon,
    /// The durable writer contract is incompatible with this build.
    WriterIncompatible,
    /// A required projection is stale or incompatible.
    ProjectionStale,
    /// Canonical or derived storage requires explicit repair.
    RepairRequired,
    /// A retained pre-migration backup could not be verified.
    BackupFailed,
    /// Migration failed after ownership and backup preconditions succeeded.
    MigrationFailed,
    /// Session storage disappeared before preparation completed.
    NotFound,
    /// The session uses storage features this build cannot read.
    RequiresStorageFeatures,
}

/// Progress within the current session migration stage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMigrationProgress {
    /// Current ordered migration stage.
    pub stage: SessionMigrationStage,
    /// Completed natural units for a determinate stage.
    #[serde(default)]
    pub completed_units: Option<u64>,
    /// Total natural units for a determinate stage.
    #[serde(default)]
    pub total_units: Option<u64>,
    /// Natural unit associated with completed and total values.
    #[serde(default)]
    pub unit: Option<SessionMigrationProgressUnit>,
    /// Stable user-facing description of the current work.
    pub message: String,
}

/// Terminal outcome of a session-open preparation operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionOpenTerminalOutcome {
    /// Session storage is current and writable.
    Ready,
    /// Session is inspectable but this build may not write it: it contains unsupported semantic
    /// history, or uses storage features this build lacks for writing (named in `reason`).
    DegradedReadOnly {
        issue_count: u64,
        #[serde(default)]
        reason: Option<String>,
    },
    /// Storage was written by an incompatible writer contract.
    WriterIncompatible { actual: Option<u64>, expected: u64 },
    /// Storage requires explicit repair before normal open.
    RepairRequired { reason: String },
    /// Preparation failed with a stable classification.
    Failed {
        kind: SessionOpenFailureKind,
        message: String,
        #[serde(default)]
        backup_path: Option<PathBuf>,
    },
}

/// Reconnectable point-in-time snapshot of one session-open operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOpenOperationSnapshot {
    /// Stable operation identity.
    pub operation_id: SessionOpenOperationId,
    /// Monotonic operation-local revision.
    pub revision: u64,
    /// Session being prepared.
    pub session_id: SessionId,
    /// Legacy writer epoch being migrated, when migration is required.
    #[serde(default)]
    pub source_writer_epoch: Option<u64>,
    /// Writer epoch expected by the current build.
    pub target_writer_epoch: u64,
    /// Latest stage-local progress.
    pub progress: SessionMigrationProgress,
    /// Terminal outcome, present only after operation completion.
    #[serde(default)]
    pub outcome: Option<SessionOpenTerminalOutcome>,
    /// Verified retained backup path, present only after verification succeeds.
    #[serde(default)]
    pub backup_path: Option<PathBuf>,
}

/// Unique connected-client identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ClientId(pub Uuid);

impl ClientId {
    /// Generate a new random client identifier.
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for ClientId {
    fn default() -> Self {
        Self::new()
    }
}

impl Display for ClientId {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        Display::fmt(&self.0, f)
    }
}

impl Serialize for ClientId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        if serializer.is_human_readable() {
            self.0.serialize(serializer)
        } else {
            serializer.serialize_str(&self.0.to_string())
        }
    }
}

impl<'de> Deserialize<'de> for ClientId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        if deserializer.is_human_readable() {
            Uuid::deserialize(deserializer).map(Self)
        } else {
            let value = String::deserialize(deserializer)?;
            Uuid::parse_str(&value)
                .map(Self)
                .map_err(serde::de::Error::custom)
        }
    }
}

/// Source used to determine a session's display title.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionTitleSource {
    /// No user-visible title is available.
    #[default]
    EmptyDraft,
    /// Title was explicitly set by creation or rename.
    Explicit,
    /// Title was derived from the first user prompt.
    FirstUserMessage,
    /// Title generated from a settled milestone source.
    AutomaticMilestone,
    /// Title came from an external imported session.
    Imported,
}

/// Visibility of a session in normal interactive pickers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionVisibility {
    /// Normal user-created interactive session.
    #[default]
    Visible,
    /// Background execution session hidden from normal pickers but directly inspectable.
    Background,
}

/// Context initialization mode for a background execution session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionSessionContextMode {
    /// Start with no copied transcript history.
    FreshIsolated,
    /// Copy the parent transcript at one exact durable generation.
    FixedGenerationFork,
    /// Reuse the parent transcript; hosts must serialize this mode.
    SharedSequential,
}

/// Current execution-session provenance contract version.
pub const EXECUTION_SESSION_PROVENANCE_VERSION: u32 = 2;

/// Generic durable provenance for a background execution session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionSessionProvenance {
    /// Provenance contract version.
    pub version: u32,
    /// Domain owner that created the execution session.
    pub owner: String,
    /// Stable owner-defined run identity.
    pub run_id: String,
    /// Stable owner-defined node/unit identity.
    pub node_id: String,
    /// Exact owner-defined activation identity when the owner schedules repeatable units.
    ///
    /// This is optional for owners whose execution model has no activation concept. Workflow-owned
    /// sessions always set it so distinct activations of one node cannot share a transcript.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activation_id: Option<String>,
    /// Positive attempt number.
    pub attempt: u32,
    /// Interactive parent session.
    pub parent_session_id: SessionId,
    /// Context initialization mode.
    pub context_mode: ExecutionSessionContextMode,
    /// Immutable repository/worktree snapshot identity supplied by its owning domain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_snapshot: Option<String>,
    /// Fixed parent generation for `fixed_generation_fork`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_generation: Option<u64>,
}

/// Compact background-execution metadata attached to a session summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionSessionSummary {
    pub provenance: ExecutionSessionProvenance,
    pub visibility: SessionVisibility,
}

/// Origin of a session within aggregated multi-location discovery.
///
/// Aggregated discovery confers no authority: this identifies which state location owns a
/// session's canonical storage so a renderer can label it and so callers can refuse
/// cross-location mutation. It intentionally carries a stable identity and an optional
/// human label rather than an absolute host path, so public frontend contracts do not leak
/// filesystem layout.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLocationSummary {
    /// Stable identity of the owning state location.
    #[serde(default)]
    pub location_id: String,
    /// Configured profile name, when the location came from a named profile.
    #[serde(default)]
    pub profile: Option<String>,
    /// Whether this location is the primary write location for this process.
    #[serde(default)]
    pub primary: bool,
    /// Whether more than one readable location claims this session ID.
    ///
    /// An ambiguous session is listed for visibility but must not be opened as
    /// authoritative until an explicit maintenance operation resolves the conflict.
    #[serde(default)]
    pub ambiguous: bool,
}

/// Session summary used by list/select flows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    /// Immutable direct parent; independent of workflow provenance and derivation.
    #[serde(default)]
    pub parent_id: Option<SessionId>,
    pub id: SessionId,
    /// Legacy name; prefer [`Self::title`] over reading individual title fields.
    pub name: Option<String>,
    /// Explicit name; takes precedence over every other title.
    #[serde(default)]
    pub explicit_name: Option<String>,
    /// Title derived from the first prompt.
    #[serde(default)]
    pub derived_title: Option<String>,
    /// Latest generated display title; never an explicit name.
    #[serde(default)]
    pub automatic_title: Option<String>,
    /// Canonical automatic-title publication sequence.
    #[serde(default)]
    pub automatic_title_source_sequence: Option<u64>,
    #[serde(default)]
    pub title_source: SessionTitleSource,
    pub client_count: usize,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default)]
    pub working_directory: PathBuf,
    #[serde(default)]
    pub import: Option<SessionImportSummary>,
    #[serde(default)]
    pub execution: Option<Box<ExecutionSessionSummary>>,
    /// Owning state location, when aggregated discovery spans more than one location.
    #[serde(default)]
    pub location: Option<SessionLocationSummary>,
    /// Application that created the session, when one was recorded. Display and filter data
    /// only; it never confers authority.
    #[serde(default)]
    pub origin: Option<SessionOrigin>,
}

impl SessionSummary {
    /// Return the resolved display title for this session, if any.
    ///
    /// This is the canonical source of truth for a session's user-visible name.
    /// Callers should prefer this over inspecting individual title fields.
    /// Precedence: explicit name → automatic title → legacy name → first-prompt title.
    #[must_use]
    pub fn title(&self) -> Option<&str> {
        self.explicit_name
            .as_deref()
            .or(self.automatic_title.as_deref())
            .or(self.name.as_deref())
            .or(self.derived_title.as_deref())
    }

    /// Return whether this session belongs in normal interactive pickers.
    #[must_use]
    pub fn is_picker_visible(&self) -> bool {
        self.execution
            .as_ref()
            .is_none_or(|execution| matches!(execution.visibility, SessionVisibility::Visible))
            && self
                .origin
                .as_ref()
                .is_none_or(|origin| matches!(origin.visibility, SessionVisibility::Visible))
    }

    /// Return the best user-visible title for this session.
    #[must_use]
    pub fn display_title(&self) -> &str {
        self.title().unwrap_or("empty draft")
    }
}

/// Display/provenance metadata for imported sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionImportSummary {
    pub source_id: String,
    pub source_display_name: String,
    pub external_session_id: String,
    pub imported_at_ms: u64,
    /// Digest of the imported source content, when the importer records one. Importing the
    /// same external session again with a different digest is a conflict, never a merge.
    #[serde(default)]
    pub content_digest: Option<String>,
}

/// Current portable session-derivation contract version.
pub const SESSION_DERIVATION_CONTRACT_VERSION: u32 = 1;
/// Maximum UTF-8 bytes accepted for a derivation producer namespace.
pub const MAX_SESSION_DERIVATION_PRODUCER_BYTES: usize = 128;
/// Maximum UTF-8 bytes accepted for a derivation operation kind.
pub const MAX_SESSION_DERIVATION_KIND_BYTES: usize = 128;
/// Maximum UTF-8 bytes accepted for a derivation idempotency key.
pub const MAX_SESSION_DERIVATION_IDEMPOTENCY_KEY_BYTES: usize = 256;
/// Maximum UTF-8 bytes accepted for an initial destination composer draft.
pub const MAX_SESSION_DERIVATION_DRAFT_BYTES: usize = 1024 * 1024;
/// Maximum prompt candidates returned by one bounded query.
pub const MAX_SESSION_DERIVATION_PROMPT_CANDIDATES: usize = 200;
/// Maximum UTF-8 bytes retained in one prompt candidate preview.
pub const MAX_SESSION_DERIVATION_PROMPT_PREVIEW_BYTES: usize = 8 * 1024;

/// Unique identity of one retry-safe session-derivation operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionDerivationOperationId(pub Uuid);

impl SessionDerivationOperationId {
    /// Generate a new operation identifier.
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for SessionDerivationOperationId {
    fn default() -> Self {
        Self::new()
    }
}

impl Display for SessionDerivationOperationId {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        Display::fmt(&self.0, formatter)
    }
}

/// Stable bounded snapshot of a source session used to pin derivation semantics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDerivationSourceSnapshot {
    /// Contract version used to interpret this snapshot.
    pub version: u32,
    /// Source session identity.
    pub session_id: SessionId,
    /// Opaque current-format source generation.
    pub generation: u64,
    /// Latest canonical event sequence included by this snapshot, or zero for no events.
    pub latest_sequence: u64,
    /// Source display title captured for optional presentation and lineage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Canonical source working directory.
    pub working_directory: PathBuf,
}

/// Producer-owned, renderer-neutral lineage attached to a derived session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDerivationLineage {
    /// Stable producer namespace, such as a plugin id.
    pub producer: String,
    /// Namespaced producer-owned operation kind. Core stores but does not interpret this value.
    pub operation_kind: String,
    /// Optional source event selected by the producer for its workflow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_source_sequence: Option<u64>,
}

/// Source consistency policy for one derivation request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionDerivationSourcePolicy {
    /// The canonical source tail must remain exactly equal to the captured generation.
    #[default]
    ExactGeneration,
    /// The selected immutable prefix must exist; later append-only source events are permitted.
    StablePrefix,
}

/// Request to derive one destination session from a stable source snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDerivationRequest {
    /// Contract version used to interpret this request.
    pub version: u32,
    /// Stable operation identity used for status, cancellation, and duplicate delivery.
    pub operation_id: SessionDerivationOperationId,
    /// Producer-scoped idempotency key. Retries must also repeat `operation_id`: identical ones
    /// return the same terminal operation, and conflicting payloads fail closed.
    pub idempotency_key: String,
    /// Exact source snapshot selected by the caller.
    pub source: SessionDerivationSourceSnapshot,
    /// Source consistency policy.
    #[serde(default)]
    pub source_policy: SessionDerivationSourcePolicy,
    /// Inclusive source sequence copied into the destination, or zero for an empty prefix.
    pub cutoff_sequence: u64,
    /// Optional destination working directory override authorized by the calling application.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_working_directory: Option<PathBuf>,
    /// Optional destination display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_name: Option<String>,
    /// Optional authoritative initial composer draft for the destination.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_draft: Option<String>,
    /// Portable producer-owned lineage.
    pub lineage: SessionDerivationLineage,
}

/// Stable validation failures for portable derivation requests.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SessionDerivationRequestError {
    /// The contract version is not supported by this build.
    #[error("unsupported session derivation contract version {actual}; expected {expected}")]
    UnsupportedVersion { actual: u32, expected: u32 },
    /// A required bounded string is empty.
    #[error("session derivation {field} must not be empty")]
    Empty { field: &'static str },
    /// A bounded string exceeds its contract limit.
    #[error("session derivation {field} contains {actual} bytes; maximum is {maximum}")]
    TooLarge {
        field: &'static str,
        actual: usize,
        maximum: usize,
    },
    /// The requested cutoff is outside the selected source snapshot.
    #[error("session derivation cutoff {cutoff} exceeds source snapshot sequence {latest}")]
    CutoffAfterSnapshot { cutoff: u64, latest: u64 },
    /// A producer-selected source event lies outside the selected source snapshot.
    #[error("selected source sequence {selected} exceeds source snapshot sequence {latest}")]
    SelectedSequenceAfterSnapshot { selected: u64, latest: u64 },
}

impl SessionDerivationRequest {
    /// Validate version, bounds, and source/cutoff consistency before side effects.
    ///
    /// # Errors
    ///
    /// Returns a stable error for unsupported versions, invalid bounds, or inconsistent source
    /// sequences.
    pub fn validate(&self) -> Result<(), SessionDerivationRequestError> {
        if self.version != SESSION_DERIVATION_CONTRACT_VERSION {
            return Err(SessionDerivationRequestError::UnsupportedVersion {
                actual: self.version,
                expected: SESSION_DERIVATION_CONTRACT_VERSION,
            });
        }
        if self.source.version != SESSION_DERIVATION_CONTRACT_VERSION {
            return Err(SessionDerivationRequestError::UnsupportedVersion {
                actual: self.source.version,
                expected: SESSION_DERIVATION_CONTRACT_VERSION,
            });
        }
        validate_derivation_string(
            "idempotency key",
            &self.idempotency_key,
            MAX_SESSION_DERIVATION_IDEMPOTENCY_KEY_BYTES,
        )?;
        validate_derivation_string(
            "lineage producer",
            &self.lineage.producer,
            MAX_SESSION_DERIVATION_PRODUCER_BYTES,
        )?;
        validate_derivation_string(
            "lineage operation kind",
            &self.lineage.operation_kind,
            MAX_SESSION_DERIVATION_KIND_BYTES,
        )?;
        if let Some(draft) = &self.initial_draft
            && draft.len() > MAX_SESSION_DERIVATION_DRAFT_BYTES
        {
            return Err(SessionDerivationRequestError::TooLarge {
                field: "initial draft",
                actual: draft.len(),
                maximum: MAX_SESSION_DERIVATION_DRAFT_BYTES,
            });
        }
        if self.cutoff_sequence > self.source.latest_sequence {
            return Err(SessionDerivationRequestError::CutoffAfterSnapshot {
                cutoff: self.cutoff_sequence,
                latest: self.source.latest_sequence,
            });
        }
        if let Some(selected) = self.lineage.selected_source_sequence
            && selected > self.source.latest_sequence
        {
            return Err(
                SessionDerivationRequestError::SelectedSequenceAfterSnapshot {
                    selected,
                    latest: self.source.latest_sequence,
                },
            );
        }
        Ok(())
    }
}

const fn validate_derivation_string(
    field: &'static str,
    value: &str,
    maximum: usize,
) -> Result<(), SessionDerivationRequestError> {
    if value.is_empty() {
        return Err(SessionDerivationRequestError::Empty { field });
    }
    if value.len() > maximum {
        return Err(SessionDerivationRequestError::TooLarge {
            field,
            actual: value.len(),
            maximum,
        });
    }
    Ok(())
}

/// One selected prompt and where a session that starts right before it cuts the source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDerivationPromptPosition {
    /// Complete prompt text.
    pub text: String,
    /// Inclusive cutoff that ends right before the prompt entered the conversation.
    pub cutoff_sequence: u64,
}

/// Bounded query for user prompt candidates in a stable source snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDerivationPromptQuery {
    /// Source snapshot generation the result must still match.
    pub generation: u64,
    /// Return candidates strictly before this sequence when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_sequence: Option<u64>,
    /// Maximum candidates requested, bounded by `MAX_SESSION_DERIVATION_PROMPT_CANDIDATES`.
    pub limit: usize,
}

/// One bounded user prompt candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDerivationPromptCandidate {
    /// Canonical user-message event sequence.
    pub sequence: u64,
    /// Canonical event timestamp.
    pub timestamp_ms: u64,
    /// Bounded UTF-8 prompt preview.
    pub preview: String,
    /// Whether the preview omits source text.
    pub truncated: bool,
}

/// One bounded page of user prompt candidates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDerivationPromptPage {
    pub session_id: SessionId,
    pub generation: u64,
    pub candidates: Vec<SessionDerivationPromptCandidate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before_sequence: Option<u64>,
    pub has_more: bool,
}

/// Durable derivation operation phase exposed to application clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionDerivationPhase {
    Validating,
    Copying,
    Finalizing,
    Publishing,
}

/// Bounded monotonic progress for one derivation operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDerivationProgress {
    pub phase: SessionDerivationPhase,
    pub copied_events: u64,
    pub copied_bytes: u64,
    pub source_cutoff_sequence: u64,
}

/// Stable terminal result for one derivation operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SessionDerivationTerminalOutcome {
    Succeeded { session: Box<SessionSummary> },
    Cancelled,
    Failed { code: String, message: String },
}

/// Point-in-time status of one retry-safe derivation operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDerivationOperationSnapshot {
    pub version: u32,
    pub operation_id: SessionDerivationOperationId,
    /// Monotonic operation-local revision used to reject stale updates.
    pub revision: u64,
    pub progress: SessionDerivationProgress,
    /// Once present, this authoritative terminal outcome never changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<SessionDerivationTerminalOutcome>,
}

/// Direction for paged session history reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionHistoryDirection {
    Forward,
    Backward,
}

/// Cursor for paged session history reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHistoryCursor {
    /// Canonical event sequence; inclusive.
    pub sequence: u64,
}

/// Maximum events returned by one normal bounded session-history read.
pub const MAX_SESSION_HISTORY_READ_EVENTS: usize = 1_000;

/// Query for a bounded page of session history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHistoryQuery {
    #[serde(default)]
    pub cursor: Option<SessionHistoryCursor>,
    /// At most [`MAX_SESSION_HISTORY_READ_EVENTS`]; zero reads as one.
    pub limit: usize,
    pub direction: SessionHistoryDirection,
}

/// Query for a bounded canonical history window around one event sequence.
///
/// [`Self::event_limit`] must not exceed [`MAX_SESSION_HISTORY_READ_EVENTS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHistoryAroundQuery {
    /// Canonical sequence at the center of the requested window.
    pub sequence: u64,
    /// Maximum events requested before `sequence`.
    pub before: usize,
    /// Maximum events requested after `sequence`.
    pub after: usize,
}

impl SessionHistoryAroundQuery {
    /// Return the maximum number of events in this window, including the anchor.
    #[must_use]
    pub const fn event_limit(self) -> usize {
        self.before.saturating_add(self.after).saturating_add(1)
    }
}

/// Bounded canonical history window around one requested event sequence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHistoryWindow {
    pub session_id: SessionId,
    pub requested_sequence: u64,
    pub events: Vec<SessionEvent>,
    /// Whether the requested canonical sequence was present in the returned window.
    pub anchor_present: bool,
    /// First canonical event sequence currently available for the session.
    pub first_available_sequence: Option<u64>,
    /// Last canonical event sequence currently available for the session.
    pub last_available_sequence: Option<u64>,
    /// Opaque-event diagnostics for events present in this window.
    #[serde(default)]
    pub compatibility_issues: Vec<SessionEventCompatibilityIssue>,
}

/// Maximum matching events returned by one structured session inspection read.
pub const MAX_SESSION_INSPECTION_EVENTS: usize = 200;

/// High-value semantic event category for bounded session investigation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionInspectionCategory {
    /// Failed terminal tool invocation records and lifecycle events.
    FailedToolCalls,
    /// Permission requests and their resolutions.
    Permissions,
    /// Model, reasoning, agent, and working-directory selection changes.
    SelectionChanges,
    /// Durable runtime-work lifecycle and progress events.
    RuntimeWork,
    /// Local and provider-native context compaction boundaries.
    Compactions,
    /// Durable model-turn, tool-invocation, and runtime-work terminal outcomes.
    TerminalOutcomes,
}

/// Query for one bounded structured session investigation page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInspectionQuery {
    pub category: SessionInspectionCategory,
    #[serde(default)]
    pub cursor: Option<SessionHistoryCursor>,
    /// At most [`MAX_SESSION_INSPECTION_EVENTS`]; zero reads as one.
    pub limit: usize,
    pub direction: SessionHistoryDirection,
}

/// Bounded page of canonical events matching a structured investigation category.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInspectionPage {
    pub session_id: SessionId,
    pub category: SessionInspectionCategory,
    pub events: Vec<SessionEvent>,
    /// Number of bounded canonical candidate events decoded for this page.
    pub scanned_events: usize,
    /// Opaque-event diagnostics for events present in this page.
    #[serde(default)]
    pub compatibility_issues: Vec<SessionEventCompatibilityIssue>,
    /// Cursor for continuing through canonical candidates in the requested direction.
    #[serde(default)]
    pub next_cursor: Option<SessionHistoryCursor>,
    /// Whether additional canonical candidates may remain after this page.
    pub has_more: bool,
}

/// Compatibility classification for a canonical event that remains inspectable
/// but is not semantically understood by the current build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionEventCompatibilityKind {
    /// The event kind is not known to the current build.
    UnknownEventKind,
    /// The event schema is newer than the current build supports.
    FutureSchema,
}

/// Structured compatibility diagnostic for one opaque canonical history event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEventCompatibilityIssue {
    /// Canonical sequence occupied by the opaque event.
    pub sequence: u64,
    /// Persisted event-kind name retained from the canonical payload.
    pub event_kind: String,
    /// Persisted event schema version.
    pub schema_version: u16,
    /// Why the event is opaque to the current build.
    pub compatibility: SessionEventCompatibilityKind,
    /// Actionable user-facing remediation.
    pub remediation: String,
}

/// Bounded page of replayable session history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHistoryPage {
    pub session_id: SessionId,
    pub events: Vec<SessionEvent>,
    /// Opaque-event diagnostics for events present in this page.
    #[serde(default)]
    pub compatibility_issues: Vec<SessionEventCompatibilityIssue>,
    #[serde(default)]
    pub next_cursor: Option<SessionHistoryCursor>,
    pub has_more: bool,
}

/// User-submitted prompt entry used for composer input-history navigation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInputHistoryEntry {
    pub sequence: u64,
    #[serde(default)]
    pub timestamp_ms: u64,
    pub text: String,
}

/// Most prompts in one [`SessionInputHistoryPage`], and in the attachment to a session.
pub const SESSION_INPUT_HISTORY_PAGE_ENTRIES: usize = 100;
/// Most bytes of prompt text in one [`SessionInputHistoryPage`], and in the attachment to a
/// session. A page holds at least one prompt, also when that is longer.
pub const SESSION_INPUT_HISTORY_PAGE_BYTES: usize = 64 * 1024;

/// Consecutive prompts of a session's input history.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInputHistoryPage {
    /// Prompts, oldest first.
    pub entries: Vec<SessionInputHistoryEntry>,
    /// The next older prompts come before this sequence. `None` if there are none.
    #[serde(default)]
    pub older_before: Option<u64>,
}

/// Generic optional origin attached to an ordinary accepted turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnOrigin {
    /// Stable producer namespace. Core stores but does not interpret this value.
    pub producer: String,
    /// Optional producer-owned correlation identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correlation_id: Option<String>,
    /// Optional presentation label supplied by the producer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_label: Option<String>,
}

/// Stable identifier for one admitted model turn.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TurnId(pub String);

impl TurnId {
    /// Derive the canonical turn identity from its accepted user-message event.
    #[must_use]
    pub fn from_accepted_event(session_id: SessionId, accepted_event_sequence: u64) -> Self {
        Self(format!("{session_id}-{accepted_event_sequence}"))
    }
}

impl Display for TurnId {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Durable receipt returned after a turn is admitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnReceipt {
    pub work_id: WorkId,
    pub turn_id: TurnId,
    pub accepted_event_sequence: u64,
}

impl TurnReceipt {
    /// Derive the canonical receipt from an accepted user-message event.
    #[must_use]
    pub fn from_accepted_event(session_id: SessionId, accepted_event_sequence: u64) -> Self {
        let turn_id = TurnId::from_accepted_event(session_id, accepted_event_sequence);
        Self {
            work_id: WorkId::new(format!("model_{turn_id}")),
            turn_id,
            accepted_event_sequence,
        }
    }
}

/// Persisted fidelity of one negotiated model feature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelFeatureFidelity {
    /// Stable schema version for this record.
    pub version: u32,
    /// Provider-neutral requested feature family.
    pub family: String,
    /// Provider-neutral requested feature value.
    pub feature: String,
    /// Native or adapter-mediated implementation mechanism.
    pub mechanism: String,
    /// Exact or reduced portable-contract fidelity.
    pub fidelity: String,
    /// Direct or constrained provider-round execution shape.
    #[serde(default = "default_model_feature_execution")]
    pub execution: String,
}

fn default_model_feature_execution() -> String {
    "direct".to_string()
}

/// Generic scheduling priority for an admitted turn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnPriority {
    #[default]
    Interactive,
    Background,
}

/// Generic tool availability for one turn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnToolPolicy {
    #[default]
    Enabled,
    /// Expose only tools whose generic authorization metadata declares them read-only.
    ReadOnly,
    Disabled,
}

/// Generic correlation for one externally orchestrated execution unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnExecutionCorrelation {
    /// Stable owner-defined execution identity, such as a run ID.
    pub execution_id: String,
    /// Stable owner-defined unit identity within the execution.
    pub unit_id: String,
    /// Owner-defined attempt number for this unit.
    pub attempt: u32,
}

/// Persisted provider-neutral structured-output request for one admitted turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnStructuredOutputRequest {
    /// Provider-portable output object name containing only ASCII letters, digits, underscores,
    /// and hyphens.
    pub name: String,
    /// JSON schema the provider should satisfy.
    pub schema: serde_json::Value,
    /// Whether provider-native strict validation should be requested where supported.
    #[serde(default)]
    pub strict: bool,
    /// Maximum result-only correction rounds after canonical JSON Schema validation fails.
    #[serde(default)]
    pub max_corrections: u32,
}

/// Provider-neutral reasoning request overrides applied to one admitted turn.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnReasoningOptions {
    /// Immutable provider-native effort label selected from advertised model capabilities.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Immutable provider-native reasoning summary label selected from advertised capabilities.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// Permission authorization behavior for one admitted turn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnPermissionMode {
    /// Evaluate configured agent and skill permission policy normally.
    #[default]
    Enforce,
    /// Bypass discretionary agent and skill permission policy after structural authorization.
    Bypass,
    /// Ask before every action that requires permission, ignoring discretionary allowances
    /// such as agent preauthorizations and remembered skill decisions. Denials still apply.
    AlwaysAsk,
}

/// Exact same-session canonical history reference for optional request-only evidence.
/// No content, provider preview, or filesystem locator is accepted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoricalContextReference {
    /// Must equal the consuming session; checked by the application before reads.
    pub session_id: SessionId,
    /// Exact earlier canonical event sequence; never interpreted as a range.
    pub sequence: u64,
}

/// Generic execution options applied to one admitted turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnExecutionOptions {
    /// Persisted execution-options schema version.
    #[serde(default = "turn_execution_options_schema_version")]
    pub schema_version: u32,
    /// Opt-in supplemental canonical history, bounded to 16 exact same-session references.
    /// Requires execution-options v8; absent on older options means no retrieval prerequisite.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub historical_context: Vec<HistoricalContextReference>,
    /// Whether tools declaring `ask_user` may be exposed or executed.
    #[serde(default = "default_allow_user_questions")]
    pub allow_user_questions: bool,
    /// Explicit interaction destination, validated by the application at admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interaction_route: Option<ExecutionInteractionRoute>,
    #[serde(default)]
    pub tools: TurnToolPolicy,
    /// Permission authorization behavior captured immutably for this turn.
    #[serde(default)]
    pub permission_mode: TurnPermissionMode,
    /// Optional generic external-execution correlation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correlation: Option<TurnExecutionCorrelation>,
    /// Immutable agent/profile override for this turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_profile: Option<String>,
    /// Exact tool names available to this turn, intersected with profile and generic tool policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_allowlist: Option<Vec<String>>,
    /// Immutable model-provider plugin override for this turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_plugin_id: Option<String>,
    /// Immutable provider-neutral requested model identifier for this turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    /// Immutable provider-neutral reasoning request overrides for this turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Box<TurnReasoningOptions>>,
    /// Request-only context capability. Missing daemon memory fails closed on resume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_context_id: Option<String>,
    /// Optional provider-neutral structured-output request for this turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<TurnStructuredOutputRequest>,
    /// Exact bounded skill contexts resolved for this turn before external dispatch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skill_contexts: Vec<SkillContextResponse>,
    /// Exact tool names a person pre-approved for this turn when they launched the work that
    /// admitted it (for example a workflow run's agent steps).
    ///
    /// A pre-approval answers only a permission prompt the agent policy itself would show for a
    /// call of the named tool: it never overrides a policy or skill denial, an uncertain shell
    /// analysis, a skill's own prompt, an `always_ask` turn, read-only or disabled turn tool
    /// policy, or any structural check, and it never puts the turn in bypass. It is fixed at
    /// admission and recorded with the turn, so a resumed turn keeps exactly it and no other
    /// turn gains it.
    ///
    /// Compatibility: additive and safe to ignore. A build that does not know the field drops
    /// it and asks as before, so it needs no execution-options version of its own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pre_approved_tools: Vec<String>,
}

/// Earliest persisted turn execution-options schema version accepted by this build.
pub const MIN_TURN_EXECUTION_OPTIONS_SCHEMA_VERSION: u32 = 1;
/// Current persisted turn execution-options schema version.
pub const TURN_EXECUTION_OPTIONS_SCHEMA_VERSION: u32 = 8;

const fn default_allow_user_questions() -> bool {
    true
}

const fn turn_execution_options_schema_version() -> u32 {
    TURN_EXECUTION_OPTIONS_SCHEMA_VERSION
}

impl Default for TurnExecutionOptions {
    fn default() -> Self {
        Self {
            schema_version: TURN_EXECUTION_OPTIONS_SCHEMA_VERSION,
            historical_context: Vec::new(),
            allow_user_questions: true,
            interaction_route: None,
            tools: TurnToolPolicy::default(),
            permission_mode: TurnPermissionMode::default(),
            correlation: None,
            agent_profile: None,
            tool_allowlist: None,
            provider_plugin_id: None,
            model_id: None,
            reasoning: None,
            request_context_id: None,
            structured_output: None,
            skill_contexts: Vec::new(),
            pre_approved_tools: Vec::new(),
        }
    }
}

/// Generic metadata carried by an ordinary admitted turn.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnAdmissionMetadata {
    /// Host-associated display projection; never used to construct model input or authorize work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<Box<crate::ActivityPresentation>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<TurnOrigin>,
    #[serde(default)]
    pub priority: TurnPriority,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub execution: TurnExecutionOptions,
    /// Context blocks supplied with the submission; omitted from durable JSON when empty.
    #[serde(default, skip_serializing_if = "TurnContext::is_empty")]
    pub context: TurnContext,
    /// Request-only execution recipe for a caller without its own runtime context, such as a
    /// workflow step acting for the client that launched its run.
    ///
    /// The application rebuilds the model selection and credentials from the recipe's
    /// verified configuration references and profile names for this turn only, and consumes
    /// it before anything is persisted; the turn's own execution descriptor records what ran.
    /// Secret-free: it names configuration sources and profiles, never credentials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_recipe: Option<Box<SubmissionExecutionDescriptor>>,
}

const MAX_TURN_PRODUCER_BYTES: usize = 256;
const MAX_TURN_IDEMPOTENCY_KEY_BYTES: usize = 512;
const MAX_TURN_EXECUTION_ID_BYTES: usize = 512;
const MAX_TURN_EXECUTION_UNIT_ID_BYTES: usize = 512;
const MAX_TURN_AGENT_PROFILE_BYTES: usize = 256;
const MAX_TURN_PROVIDER_PLUGIN_ID_BYTES: usize = 256;
const MAX_TURN_MODEL_ID_BYTES: usize = 512;
const MAX_TURN_REASONING_VALUE_BYTES: usize = 128;
const MAX_TURN_TOOL_ALLOWLIST_ENTRIES: usize = 256;
const MAX_TURN_TOOL_NAME_BYTES: usize = 256;
const MAX_TURN_SKILL_CONTEXTS: usize = 32;
const MAX_TURN_SKILL_ID_BYTES: usize = 256;
/// Maximum bytes in a provider-portable structured-output name.
pub const MAX_TURN_STRUCTURED_OUTPUT_NAME_BYTES: usize = 64;
const MAX_TURN_STRUCTURED_OUTPUT_SCHEMA_BYTES: usize = 256 * 1024;

/// Return whether a structured-output name is portable across supported providers.
#[must_use]
pub fn is_valid_structured_output_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_TURN_STRUCTURED_OUTPUT_NAME_BYTES
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// Derive a bounded provider-portable structured-output name from a diagnostic identity.
#[must_use]
pub fn structured_output_name(identity: &str) -> String {
    let mut normalized = String::with_capacity(identity.len());
    for character in identity.chars() {
        normalized.push(
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '-') {
                character
            } else {
                '_'
            },
        );
    }
    if normalized.is_empty() {
        return "structured_output".to_string();
    }
    if normalized.len() <= MAX_TURN_STRUCTURED_OUTPUT_NAME_BYTES {
        return normalized;
    }
    let hash = identity
        .as_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            hash.wrapping_mul(0x0000_0100_0000_01b3) ^ u64::from(*byte)
        });
    let suffix = format!("_{hash:016x}");
    normalized.truncate(MAX_TURN_STRUCTURED_OUTPUT_NAME_BYTES - suffix.len());
    normalized.push_str(&suffix);
    normalized
}

/// Generic turn-admission metadata validation error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnAdmissionMetadataError {
    MissingIdempotencyProducer,
    ProducerTooLong,
    IdempotencyKeyTooLong,
    EmptyIdempotencyKey,
    EmptyAgentProfile,
    AgentProfileTooLong,
    TooManyAllowedTools,
    EmptyAllowedTool,
    AllowedToolTooLong,
    DuplicateAllowedTool,
    InvalidHistoricalContext,
    UnsupportedExecutionOptionsVersion,
    EmptyExecutionId,
    ExecutionIdTooLong,
    EmptyExecutionUnitId,
    ExecutionUnitIdTooLong,
    InvalidExecutionAttempt,
    EmptyProviderPluginId,
    ProviderPluginIdTooLong,
    EmptyModelId,
    ModelIdTooLong,
    EmptyReasoningEffort,
    ReasoningEffortTooLong,
    EmptyReasoningSummary,
    ReasoningSummaryTooLong,
    EmptyStructuredOutputName,
    InvalidStructuredOutputName,
    StructuredOutputNameTooLong,
    StructuredOutputSchemaTooLarge,
    InvalidStructuredOutputSchema,
    TooManySkillContexts,
    EmptySkillId,
    SkillIdTooLong,
    DuplicateSkillContext,
    InvalidSkillContextLength,
    EmptySkillContext,
    TruncatedSkillContext,
    /// Supplied turn context is out of bounds.
    InvalidContext(TurnContextError),
    /// Request-only context reached durable admission instead of daemon memory.
    UnretainedRequestOnlyContext,
    /// The daemon no longer holds the turn's request-only context.
    RequestOnlyContextUnavailable,
    /// The selected agent profile is contributed by an application that is not connected.
    AgentProfileUnavailable(String),
    /// A pre-approved tool entry is empty, too long, duplicated or a pattern rather than an
    /// exact tool name, or there are too many.
    InvalidPreApprovedTools,
    /// The execution recipe's configuration sources or named credentials cannot be read now.
    ExecutionRecipeUnavailable,
    /// The execution recipe's configuration changed, or it is a version this build cannot use.
    ExecutionRecipeIncompatible,
}

impl Display for TurnAdmissionMetadataError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::MissingIdempotencyProducer => {
                "idempotency key requires a non-empty origin producer"
            }
            Self::ProducerTooLong => "turn origin producer is too long",
            Self::IdempotencyKeyTooLong => "turn idempotency key is too long",
            Self::EmptyIdempotencyKey => "turn idempotency key must not be empty",
            Self::EmptyAgentProfile => "turn agent profile must not be empty",
            Self::AgentProfileTooLong => "turn agent profile is too long",
            Self::TooManyAllowedTools => "turn tool allowlist has too many entries",
            Self::EmptyAllowedTool => "turn tool allowlist entries must not be empty",
            Self::AllowedToolTooLong => "turn tool allowlist entry is too long",
            Self::DuplicateAllowedTool => "turn tool allowlist contains a duplicate entry",
            Self::InvalidHistoricalContext => {
                "historical context requires at most 16 unique nonzero exact references"
            }
            Self::UnsupportedExecutionOptionsVersion => {
                "turn execution options schema version is unsupported"
            }
            Self::EmptyExecutionId => "turn execution correlation ID must not be empty",
            Self::ExecutionIdTooLong => "turn execution correlation ID is too long",
            Self::EmptyExecutionUnitId => "turn execution unit ID must not be empty",
            Self::ExecutionUnitIdTooLong => "turn execution unit ID is too long",
            Self::InvalidExecutionAttempt => "turn execution attempt must be greater than zero",
            Self::EmptyProviderPluginId => "turn provider plugin ID must not be empty",
            Self::ProviderPluginIdTooLong => "turn provider plugin ID is too long",
            Self::EmptyModelId => "turn model ID must not be empty",
            Self::ModelIdTooLong => "turn model ID is too long",
            Self::EmptyReasoningEffort => "turn reasoning effort must not be empty",
            Self::ReasoningEffortTooLong => "turn reasoning effort is too long",
            Self::EmptyReasoningSummary => "turn reasoning summary must not be empty",
            Self::ReasoningSummaryTooLong => "turn reasoning summary is too long",
            Self::EmptyStructuredOutputName => "turn structured-output name must not be empty",
            Self::InvalidStructuredOutputName => {
                "turn structured-output name may contain only ASCII letters, digits, underscores, and hyphens"
            }
            Self::StructuredOutputNameTooLong => "turn structured-output name is too long",
            Self::StructuredOutputSchemaTooLarge => "turn structured-output schema is too large",
            Self::InvalidStructuredOutputSchema => {
                "turn structured-output schema must be a JSON object"
            }
            Self::TooManySkillContexts => "turn has too many resolved skill contexts",
            Self::EmptySkillId => "turn skill context ID must not be empty",
            Self::SkillIdTooLong => "turn skill context ID is too long",
            Self::DuplicateSkillContext => "turn has a duplicate resolved skill context",
            Self::InvalidSkillContextLength => {
                "turn skill context byte count does not match its content"
            }
            Self::EmptySkillContext => "turn skill context must contain at least one byte",
            Self::TruncatedSkillContext => {
                "turn skill context must be complete rather than truncated"
            }
            Self::InvalidContext(error) => return Display::fmt(error, f),
            Self::UnretainedRequestOnlyContext => {
                "request-only turn context must be retained by the daemon, never persisted"
            }
            Self::RequestOnlyContextUnavailable => {
                "the turn's request-only context is no longer available; submit it again"
            }
            Self::AgentProfileUnavailable(profile) => {
                return write!(
                    f,
                    "agent profile `{profile}` is unavailable: the application that provides it is not connected; choose another agent"
                );
            }
            Self::InvalidPreApprovedTools => {
                "turn pre-approved tools must be at most 256 distinct exact tool names"
            }
            Self::ExecutionRecipeUnavailable => {
                "the launching client's model selection cannot be restored: a configuration file it loaded is missing or unreadable, or its auth profile or pool has no usable credential; check `bcode auth status`"
            }
            Self::ExecutionRecipeIncompatible => {
                "the launching client's model selection cannot be restored: a configuration file it loaded has changed since launch, or this build does not support the recorded selection; start the work again"
            }
        })
    }
}

impl std::error::Error for TurnAdmissionMetadataError {}

fn validate_structured_output_request(
    request: &TurnStructuredOutputRequest,
) -> Result<(), TurnAdmissionMetadataError> {
    if request.name.is_empty() {
        return Err(TurnAdmissionMetadataError::EmptyStructuredOutputName);
    }
    if request.name.len() > MAX_TURN_STRUCTURED_OUTPUT_NAME_BYTES {
        return Err(TurnAdmissionMetadataError::StructuredOutputNameTooLong);
    }
    if !is_valid_structured_output_name(&request.name) {
        return Err(TurnAdmissionMetadataError::InvalidStructuredOutputName);
    }
    let schema_bytes = serde_json::to_vec(&request.schema)
        .map_err(|_| TurnAdmissionMetadataError::InvalidStructuredOutputSchema)?;
    if schema_bytes.len() > MAX_TURN_STRUCTURED_OUTPUT_SCHEMA_BYTES {
        return Err(TurnAdmissionMetadataError::StructuredOutputSchemaTooLarge);
    }
    if !request.schema.is_object() {
        return Err(TurnAdmissionMetadataError::InvalidStructuredOutputSchema);
    }
    Ok(())
}

fn validate_skill_contexts(
    contexts: &[SkillContextResponse],
) -> Result<(), TurnAdmissionMetadataError> {
    if contexts.len() > MAX_TURN_SKILL_CONTEXTS {
        return Err(TurnAdmissionMetadataError::TooManySkillContexts);
    }
    let mut skill_ids = std::collections::BTreeSet::new();
    for skill in contexts {
        if skill.skill_id.as_str().is_empty() {
            return Err(TurnAdmissionMetadataError::EmptySkillId);
        }
        if skill.skill_id.as_str().len() > MAX_TURN_SKILL_ID_BYTES {
            return Err(TurnAdmissionMetadataError::SkillIdTooLong);
        }
        if !skill_ids.insert(skill.skill_id.as_str()) {
            return Err(TurnAdmissionMetadataError::DuplicateSkillContext);
        }
        if skill.bytes_loaded == 0 || skill.context.is_empty() {
            return Err(TurnAdmissionMetadataError::EmptySkillContext);
        }
        if skill.bytes_loaded != skill.context.len() {
            return Err(TurnAdmissionMetadataError::InvalidSkillContextLength);
        }
        if skill.truncated {
            return Err(TurnAdmissionMetadataError::TruncatedSkillContext);
        }
    }
    Ok(())
}

/// Whether `tool` can name exactly one tool: not empty, bounded, and free of whitespace and
/// pattern characters, so a pre-approval never reads as a glob.
fn is_exact_tool_name(tool: &str) -> bool {
    !tool.is_empty()
        && tool.len() <= MAX_TURN_TOOL_NAME_BYTES
        && !tool.chars().any(|character| {
            character.is_whitespace() || matches!(character, '*' | '?' | '[' | ']' | '{' | '}')
        })
}

/// Whether `tools` is an acceptable [`TurnExecutionOptions::pre_approved_tools`] list.
///
/// That is at most 256 distinct exact tool names. Launchers check it before recording a
/// pre-approval, so a list a turn admission would refuse is refused when it is chosen.
#[must_use]
pub fn valid_pre_approved_tools(tools: &[String]) -> bool {
    validate_pre_approved_tools(tools).is_ok()
}

fn validate_pre_approved_tools(tools: &[String]) -> Result<(), TurnAdmissionMetadataError> {
    if tools.len() > MAX_TURN_TOOL_ALLOWLIST_ENTRIES {
        return Err(TurnAdmissionMetadataError::InvalidPreApprovedTools);
    }
    let mut unique = std::collections::BTreeSet::new();
    for tool in tools {
        if !is_exact_tool_name(tool) || !unique.insert(tool.as_str()) {
            return Err(TurnAdmissionMetadataError::InvalidPreApprovedTools);
        }
    }
    Ok(())
}

impl TurnAdmissionMetadata {
    /// Validate bounded generic admission metadata.
    ///
    /// # Errors
    ///
    /// Returns an error when:
    ///
    /// * the execution-options schema version is unsupported, or too old for a field in use;
    /// * the producer is too long, the idempotency key is empty or too long, or a key has no
    ///   non-empty producer;
    /// * execution correlation, agent, provider, model or reasoning values are empty, too long
    ///   or otherwise invalid;
    /// * the historical context, tool allowlist, pre-approved tools, structured output request,
    ///   skill contexts or turn context are malformed or out of bounds.
    #[allow(clippy::too_many_lines)]
    pub fn validate(&self) -> Result<(), TurnAdmissionMetadataError> {
        if !(MIN_TURN_EXECUTION_OPTIONS_SCHEMA_VERSION..=TURN_EXECUTION_OPTIONS_SCHEMA_VERSION)
            .contains(&self.execution.schema_version)
        {
            return Err(TurnAdmissionMetadataError::UnsupportedExecutionOptionsVersion);
        }
        if !self.execution.historical_context.is_empty() && self.execution.schema_version < 8 {
            return Err(TurnAdmissionMetadataError::UnsupportedExecutionOptionsVersion);
        }
        let references = &self.execution.historical_context;
        if references.len() > 16
            || references.iter().any(|reference| reference.sequence == 0)
            || references
                .iter()
                .map(|reference| (reference.session_id, reference.sequence))
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                != references.len()
        {
            return Err(TurnAdmissionMetadataError::InvalidHistoricalContext);
        }
        if let Some(route) = &self.execution.interaction_route
            && (self.execution.schema_version < 7 || route.version != 1)
        {
            return Err(TurnAdmissionMetadataError::UnsupportedExecutionOptionsVersion);
        }
        if !self.execution.allow_user_questions && self.execution.schema_version < 6 {
            return Err(TurnAdmissionMetadataError::UnsupportedExecutionOptionsVersion);
        }
        if self.execution.request_context_id.is_some() && self.execution.schema_version < 5 {
            return Err(TurnAdmissionMetadataError::UnsupportedExecutionOptionsVersion);
        }
        if self.execution.schema_version < 2 && self.execution.reasoning.is_some() {
            return Err(TurnAdmissionMetadataError::UnsupportedExecutionOptionsVersion);
        }
        if self.execution.schema_version < 4
            && self.execution.permission_mode != TurnPermissionMode::Enforce
        {
            return Err(TurnAdmissionMetadataError::UnsupportedExecutionOptionsVersion);
        }
        if self.execution.schema_version < 3
            && self
                .execution
                .structured_output
                .as_ref()
                .is_some_and(|request| request.max_corrections > 0)
        {
            return Err(TurnAdmissionMetadataError::UnsupportedExecutionOptionsVersion);
        }
        if self
            .origin
            .as_ref()
            .is_some_and(|origin| origin.producer.len() > MAX_TURN_PRODUCER_BYTES)
        {
            return Err(TurnAdmissionMetadataError::ProducerTooLong);
        }
        if let Some(key) = &self.idempotency_key {
            if key.is_empty() {
                return Err(TurnAdmissionMetadataError::EmptyIdempotencyKey);
            }
            if key.len() > MAX_TURN_IDEMPOTENCY_KEY_BYTES {
                return Err(TurnAdmissionMetadataError::IdempotencyKeyTooLong);
            }
            if self
                .origin
                .as_ref()
                .is_none_or(|origin| origin.producer.is_empty())
            {
                return Err(TurnAdmissionMetadataError::MissingIdempotencyProducer);
            }
        }
        if let Some(correlation) = &self.execution.correlation {
            if correlation.execution_id.is_empty() {
                return Err(TurnAdmissionMetadataError::EmptyExecutionId);
            }
            if correlation.execution_id.len() > MAX_TURN_EXECUTION_ID_BYTES {
                return Err(TurnAdmissionMetadataError::ExecutionIdTooLong);
            }
            if correlation.unit_id.is_empty() {
                return Err(TurnAdmissionMetadataError::EmptyExecutionUnitId);
            }
            if correlation.unit_id.len() > MAX_TURN_EXECUTION_UNIT_ID_BYTES {
                return Err(TurnAdmissionMetadataError::ExecutionUnitIdTooLong);
            }
            if correlation.attempt == 0 {
                return Err(TurnAdmissionMetadataError::InvalidExecutionAttempt);
            }
        }
        if let Some(profile) = &self.execution.agent_profile {
            if profile.is_empty() {
                return Err(TurnAdmissionMetadataError::EmptyAgentProfile);
            }
            if profile.len() > MAX_TURN_AGENT_PROFILE_BYTES {
                return Err(TurnAdmissionMetadataError::AgentProfileTooLong);
            }
        }
        if let Some(tools) = &self.execution.tool_allowlist {
            if tools.len() > MAX_TURN_TOOL_ALLOWLIST_ENTRIES {
                return Err(TurnAdmissionMetadataError::TooManyAllowedTools);
            }
            let mut unique = std::collections::BTreeSet::new();
            for tool in tools {
                if tool.is_empty() {
                    return Err(TurnAdmissionMetadataError::EmptyAllowedTool);
                }
                if tool.len() > MAX_TURN_TOOL_NAME_BYTES {
                    return Err(TurnAdmissionMetadataError::AllowedToolTooLong);
                }
                if !unique.insert(tool) {
                    return Err(TurnAdmissionMetadataError::DuplicateAllowedTool);
                }
            }
        }
        validate_pre_approved_tools(&self.execution.pre_approved_tools)?;
        if let Some(provider) = &self.execution.provider_plugin_id {
            if provider.is_empty() {
                return Err(TurnAdmissionMetadataError::EmptyProviderPluginId);
            }
            if provider.len() > MAX_TURN_PROVIDER_PLUGIN_ID_BYTES {
                return Err(TurnAdmissionMetadataError::ProviderPluginIdTooLong);
            }
        }
        if let Some(model) = &self.execution.model_id {
            if model.is_empty() {
                return Err(TurnAdmissionMetadataError::EmptyModelId);
            }
            if model.len() > MAX_TURN_MODEL_ID_BYTES {
                return Err(TurnAdmissionMetadataError::ModelIdTooLong);
            }
        }
        if let Some(reasoning) = &self.execution.reasoning {
            if let Some(effort) = &reasoning.effort {
                if effort.is_empty() {
                    return Err(TurnAdmissionMetadataError::EmptyReasoningEffort);
                }
                if effort.len() > MAX_TURN_REASONING_VALUE_BYTES {
                    return Err(TurnAdmissionMetadataError::ReasoningEffortTooLong);
                }
            }
            if let Some(summary) = &reasoning.summary {
                if summary.is_empty() {
                    return Err(TurnAdmissionMetadataError::EmptyReasoningSummary);
                }
                if summary.len() > MAX_TURN_REASONING_VALUE_BYTES {
                    return Err(TurnAdmissionMetadataError::ReasoningSummaryTooLong);
                }
            }
        }
        if let Some(request) = &self.execution.structured_output {
            validate_structured_output_request(request)?;
        }
        validate_skill_contexts(&self.execution.skill_contexts)?;
        self.context
            .validate()
            .map_err(TurnAdmissionMetadataError::InvalidContext)?;
        Ok(())
    }

    /// Validate metadata about to be persisted: [`Self::validate`], and no request-only context
    /// blocks, which the daemon must have moved into memory first.
    ///
    /// # Errors
    ///
    /// Returns the [`Self::validate`] errors, or
    /// [`TurnAdmissionMetadataError::UnretainedRequestOnlyContext`] when request-only blocks are
    /// still present.
    pub fn validate_durable(&self) -> Result<(), TurnAdmissionMetadataError> {
        self.validate()?;
        if self.context.request_only.is_empty() {
            Ok(())
        } else {
            Err(TurnAdmissionMetadataError::UnretainedRequestOnlyContext)
        }
    }

    /// Return the producer/key pair used for idempotency lookup.
    #[must_use]
    pub fn idempotency_identity(&self) -> Option<(&str, &str)> {
        Some((
            self.origin.as_ref()?.producer.as_str(),
            self.idempotency_key.as_deref()?,
        ))
    }
}

/// Generic reason that turn admission was rejected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnRejectionReason {
    SessionUnavailable,
    ExecutionPolicy,
}

/// Result of admitting an ordinary turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnAdmission {
    Accepted(TurnReceipt),
    /// The idempotency identity matched an earlier admission; this is that admission's receipt.
    Existing(TurnReceipt),
    /// Carries a receipt like [`Self::Existing`]; the current daemon does not produce it.
    Deferred(TurnReceipt),
    Rejected(TurnRejectionReason),
    CancelledBeforeStart(TurnReceipt),
}

/// Durable work identifier used across session history, IPC, and UI surfaces.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WorkId(pub String);

impl WorkId {
    /// Create a work identifier.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }
}

impl Display for WorkId {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Grouped runtime-work lifecycle span from bounded history.
///
/// When the start is absent, the label is empty and parent/start time are unknown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeWorkSpan {
    /// Canonical work identity.
    pub work_id: WorkId,
    /// Parent identity, when observed.
    pub parent_work_id: Option<WorkId>,
    /// Label from the observed start, or empty when unavailable.
    pub label: String,
    /// Most recently observed status; not necessarily terminal.
    pub status: Option<RuntimeWorkStatus>,
    /// Observed start timestamp in Unix milliseconds.
    pub started_at_ms: Option<u64>,
    /// Observed finish timestamp in Unix milliseconds.
    pub finished_at_ms: Option<u64>,
    /// Whether a cancellation-request event was observed, not proof of completion.
    pub cancelled: bool,
    /// Most recently observed progress or finish message.
    pub message: Option<String>,
}

impl RuntimeWorkSpan {
    /// Return elapsed milliseconds when both timestamps are known.
    ///
    /// Reversed timestamps saturate to zero; missing timestamps remain unknown.
    #[allow(
        clippy::must_use_candidate,
        reason = "Option is already must-use per repository API conventions"
    )]
    pub fn duration_ms(&self) -> Option<u64> {
        Some(self.finished_at_ms?.saturating_sub(self.started_at_ms?))
    }
}

/// A content-free stage observed by the current local runtime-work owner.
///
/// Absence means unknown, not idle. This is diagnostic metadata, not execution authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeWorkObservedStage {
    /// Dispatch is in progress.
    Dispatch,
    /// An accepted operation is waiting to publish its receipt.
    ReceiptWait,
    /// Cleanup has started; cancellation is not yet terminal.
    Cleanup,
    /// The owner is retiring its registration.
    Retirement,
}

/// Ephemeral observation bound to a live work registration, never durable resume evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeWorkObservation {
    /// Stage actually observed by the owning operation.
    pub stage: RuntimeWorkObservedStage,
    /// Monotonic milliseconds since entering this stage, measured at snapshot time.
    pub elapsed_ms: u64,
}

/// One content-free observation of locally owned active work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeWorkObservationEntry {
    /// Exact active-work identity.
    pub work_id: WorkId,
    /// Missing when the owner has not instrumented a stage.
    pub observation: Option<RuntimeWorkObservation>,
    /// Cancellation was requested; this is not proof of termination.
    pub cancellation_requested: bool,
}

/// A bounded, best-effort page of live observations, not a durable replay cursor.
///
/// Entries may disappear or arrive behind the cursor; rescan for a fresh inventory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeWorkObservationPage {
    /// Observed entries in work-identity order.
    pub entries: Vec<RuntimeWorkObservationEntry>,
    /// Exclusive cursor for the next live page; absence means this scan reached its end.
    pub next_after: Option<WorkId>,
    /// Coverage is limited to this serving daemon's local runtime-work owner.
    /// Absence on older peers is unknown; an empty local page never proves global idleness.
    #[serde(default)]
    pub local_owner_only: Option<bool>,
}

/// Current runtime-work state exposed by application operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeWorkSnapshot {
    /// Canonical runtime-work identity.
    pub work_id: WorkId,
    /// Domain category of the work.
    pub kind: RuntimeWorkKind,
    /// User-visible work label.
    pub label: String,
    /// Associated tool invocation, when present.
    #[serde(default)]
    pub tool_call_id: Option<String>,
    /// Current status; cancellation admission is not terminal completion.
    pub status: RuntimeWorkStatus,
    /// Whether cancellation may currently be requested.
    pub cancellable: bool,
    /// Optional local owner observation. Missing on older peers and unobserved work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation: Option<RuntimeWorkObservation>,
}

/// Durable runtime work category.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeWorkKind {
    /// Model-callable tool execution.
    #[default]
    Tool,
    /// Plugin service invocation.
    PluginInvocation,
    /// Model-provider turn.
    ModelTurn,
    /// Plugin event delivery.
    EventDelivery,
    /// Durable multi-node workflow run.
    Workflow,
    /// One node/attempt within a durable workflow run.
    WorkflowNode,
}

/// Durable runtime work terminal/current status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeWorkStatus {
    /// Work has been queued.
    Queued,
    /// Work is running.
    #[default]
    Running,
    /// Cancellation has been requested.
    Cancelling,
    /// Work completed successfully.
    Completed,
    /// Work failed.
    Failed,
    /// Work timed out.
    TimedOut,
    /// Work was cancelled.
    Cancelled,
    /// Work is durably suspended and holds no live process resources.
    ///
    /// Suspended work is not active: it does not block idle shutdown or session ownership
    /// release. Resuming re-registers the work under the same identifier with a new
    /// `RuntimeWorkStarted` event.
    Suspended,
}

impl RuntimeWorkStatus {
    /// Return whether this status means the work holds no live process resources.
    ///
    /// Inactive work never blocks idle shutdown or session ownership release. `Suspended` is
    /// inactive but not terminal: it may be resumed.
    #[must_use]
    pub const fn is_inactive(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::TimedOut | Self::Cancelled | Self::Suspended
        )
    }

    /// Return whether this status is a final outcome that can never resume.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::TimedOut | Self::Cancelled
        )
    }
}

/// Source provenance for an event imported from another agent/tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEventProvenance {
    /// External source event identifier, when available.
    #[serde(default)]
    pub source_event_id: Option<String>,
    /// External source event timestamp in Unix milliseconds, when available.
    #[serde(default)]
    pub source_timestamp_ms: Option<u64>,
    /// External source locator such as a file path, when available.
    #[serde(default)]
    pub source_locator: Option<String>,
}

/// Replayable event emitted by a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEvent {
    pub schema_version: u16,
    pub sequence: u64,
    /// Unix timestamp in milliseconds when the event was created or emitted.
    #[serde(default = "current_unix_timestamp_ms")]
    pub timestamp_ms: u64,
    pub session_id: SessionId,
    #[serde(default)]
    pub provenance: Option<SessionEventProvenance>,
    pub kind: SessionEventKind,
}

/// Live-only session event emitted to currently attached clients.
///
/// Live events are intentionally not persisted, indexed, or used for replay.
/// They are suitable for high-frequency UI streams where the durable event log
/// records the final semantic result separately.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct SessionLiveEvent {
    pub session_id: SessionId,
    pub kind: SessionLiveEventKind,
}

/// One complete readable part of a provider-reported reasoning activity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningPart {
    /// Stable provider-neutral identifier within the owning activity.
    pub part_id: String,
    /// Whether this is summary, raw, or legacy untyped reasoning.
    pub kind: ReasoningContentKind,
    /// Provider-supplied semantic role when known.
    #[serde(default)]
    pub role: ReasoningContentRole,
    /// Stable provider order within the owning activity.
    pub order: u32,
    /// Complete readable text.
    pub text: String,
}

/// Complete durable semantic state for one provider-reported reasoning activity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningActivity {
    /// Stable activity identifier scoped to the model turn.
    pub activity_id: String,
    /// Provider order within the model turn.
    pub order: u32,
    /// Terminal activity state.
    pub status: ReasoningActivityStatus,
    /// Ordered readable parts exposed by the provider.
    #[serde(default)]
    pub parts: Vec<ReasoningPart>,
    /// Whether the provider supplied opaque evidence of reasoning.
    ///
    /// This records only the fact that opaque state existed. Opaque bytes must never be copied
    /// into this model.
    #[serde(default)]
    pub opaque: bool,
}

impl ReasoningActivityEvent {
    /// Return the stable activity identifier.
    #[must_use]
    pub fn activity_id(&self) -> &str {
        match self {
            Self::Started { activity_id, .. }
            | Self::PartDelta { activity_id, .. }
            | Self::PartCompleted { activity_id, .. }
            | Self::OpaqueObserved { activity_id, .. }
            | Self::Finished { activity_id, .. } => activity_id,
        }
    }

    /// Return the stable provider order of the activity.
    #[must_use]
    pub const fn activity_order(&self) -> u32 {
        match self {
            Self::Started { order, .. } => *order,
            Self::PartDelta { activity_order, .. }
            | Self::PartCompleted { activity_order, .. }
            | Self::OpaqueObserved { activity_order, .. }
            | Self::Finished { activity_order, .. } => *activity_order,
        }
    }
}

/// Generation-scoped ordered text stream mutation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextStreamUpdate {
    /// Stream generation. A replacement stream advances this value.
    pub generation: u64,
    /// First operation revision represented by this update.
    ///
    /// This equals `revision` for an unmerged operation and preserves contiguous revision spans
    /// when transport fan-out coalesces adjacent appends.
    pub first_revision: u64,
    /// Last monotonic operation revision represented within `generation`.
    pub revision: u64,
    /// Ordered mutation applied at this revision.
    pub operation: TextStreamOperation,
}

/// Ordered live-only text stream operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TextStreamOperation {
    /// Append UTF-8 text at the exact accepted byte offset.
    Append {
        /// Accepted byte count required before this append.
        expected_offset: usize,
        /// Contiguous UTF-8 text.
        text: String,
    },
    /// Replace local state with an authoritative bounded checkpoint.
    Checkpoint {
        /// Original stream offset represented by the first checkpoint byte.
        start_offset: usize,
        /// Bounded retained UTF-8 text.
        text: String,
        /// Total source bytes accepted by the producer.
        total_bytes: usize,
        /// Whether bytes before `start_offset` were omitted.
        truncated: bool,
    },
    /// Close the active stream. Terminal state is absorbing.
    Terminal {
        /// Terminal stream outcome.
        status: TextStreamTerminalStatus,
    },
}

/// Terminal outcome for an ordered live text stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextStreamTerminalStatus {
    /// Complete durable content superseded the live stream.
    Completed,
    /// The owning turn was cancelled.
    Cancelled,
    /// The owning turn failed.
    Failed,
    /// A newer generation superseded the stream.
    Superseded,
}

/// Live-only session event payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionLiveEventKind {
    /// Ordered assistant segment update produced by a new application model turn.
    AssistantTextStreamUpdated {
        /// Cross-type semantic output position within the turn, when provided by a v2 provider.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_position: Option<TurnOutputPosition>,
        /// Application model turn that owns the segment.
        turn_id: String,
        /// Stable segment identifier scoped to `turn_id`.
        segment_id: String,
        /// Zero-based semantic order of the segment within the turn.
        segment_order: u32,
        /// Generation/revision/offset-validated stream operation.
        update: TextStreamUpdate,
    },
    /// Coalesced assistant text produced by an active model turn.
    ///
    /// Legacy compatibility adapter. New producers emit [`Self::AssistantTextStreamUpdated`].
    AssistantTextDelta {
        /// Application model turn that owns the segment.
        turn_id: String,
        /// Stable segment identifier scoped to `turn_id`.
        segment_id: String,
        /// Zero-based semantic order of the segment within the turn.
        segment_order: u32,
        /// Contiguous text appended to the segment.
        text: String,
    },
    /// Ordered readable text update for one structured reasoning part.
    AssistantReasoningTextStreamUpdated {
        /// Cross-type semantic output position within the turn, when provided by a v2 provider.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_position: Option<TurnOutputPosition>,
        /// Application model turn that owns the activity.
        turn_id: String,
        /// Stable reasoning activity identifier scoped to `turn_id`.
        activity_id: String,
        /// Stable activity order within the turn.
        activity_order: u32,
        /// Stable readable part identifier scoped to `activity_id`.
        part_id: String,
        /// Portable reasoning content kind.
        kind: ReasoningContentKind,
        /// Portable semantic role.
        role: ReasoningContentRole,
        /// Stable part order within the activity.
        part_order: u32,
        /// Generation/revision/offset-validated stream operation.
        update: TextStreamUpdate,
    },
    /// Coalesced provider-exposed reasoning text produced by an active model turn.
    ///
    /// Legacy compatibility adapter: the text has no representation kind, part identity, or
    /// lifecycle. New producers must emit [`Self::AssistantReasoningActivity`] or
    /// [`Self::AssistantReasoningTextStreamUpdated`].
    AssistantReasoningDelta { turn_id: String, text: String },
    /// Provider-neutral reasoning activity operation produced by an active model turn.
    AssistantReasoningActivity {
        /// Cross-type semantic output position within the turn, when provided by a v2 provider.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_position: Option<TurnOutputPosition>,
        /// Model turn associated with the activity.
        turn_id: String,
        /// Structured reasoning operation.
        event: ReasoningActivityEvent,
    },
    /// Renderer contribution with explicit placement published only to attached clients.
    ToolContributionPlaced { envelope: ToolContributionEnvelope },
    /// Invocation-owned current presentation replacement published only to attached clients.
    ToolPresentationUpdated { update: ToolPresentationUpdate },
    /// Session-owner accounting projection after a canonical usage commit.
    /// Checkpointed replacement; missed delivery is recovered by bounded attach, not replay.
    UsageSummaryChanged { summary: Box<SessionUsageSummary> },
    /// Authoritative current context occupancy after a durable projection update.
    RequestContextOccupancyChanged {
        /// Current occupancy, or `None` when a model/compaction boundary cleared it.
        occupancy: Box<Option<RequestContextOccupancy>>,
    },
    /// Live-only non-terminal progress for one active tool invocation.
    ///
    /// Only [`ToolInvocationLifecycleStage::Progress`] is valid here. Started, waiting, and
    /// terminal lifecycle facts remain canonical durable events.
    ToolInvocationProgress { event: ToolInvocationLifecycleEvent },
    /// Live-only provider stream progress for active model turns.
    ProviderStreamProgress {
        /// Model turn associated with this progress update.
        turn_id: String,
        /// Coalesced provider stream progress event.
        event: ProviderStreamEvent,
    },
    /// Live-only assembly state for one provider-emitted tool request.
    ///
    /// Draft fragments are observational presentation data. They are never valid for authorization
    /// or execution and are never persisted or replayed from durable history.
    ToolRequestDraft { event: ToolRequestDraftEvent },
    /// The session's runtime permission mode changed. Never persisted: missed delivery is
    /// recovered by reading the mode again after attach or resync.
    PermissionModeChanged {
        /// The mode turns admitted from now on run with.
        mode: TurnPermissionMode,
    },
}

const fn default_tool_request_draft_placement() -> ToolContributionPlacement {
    ToolContributionPlacement::Request
}

/// One live-only provider tool-request draft update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolRequestDraftEvent {
    /// Cross-type semantic output position within the turn, when provided by a v2 provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_position: Option<TurnOutputPosition>,
    /// Model turn that owns the draft generation.
    pub turn_id: String,
    /// Provider tool-call identifier.
    pub tool_call_id: String,
    /// Model-visible tool name.
    pub tool_name: String,
    /// Plugin that owns request-draft presentation, when resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub producer_plugin_id: Option<String>,
    /// Plugin-owned request-draft schema.
    pub schema: String,
    /// Version of `schema` used by the draft payload.
    pub schema_version: u32,
    /// Semantic transcript slot updated by this draft.
    #[serde(default = "default_tool_request_draft_placement")]
    pub placement: ToolContributionPlacement,
    /// Monotonic draft generation. A new provider start for the same call advances it.
    pub generation: u64,
    /// Monotonic update revision within `generation`.
    pub revision: u64,
    /// Update operation applied to the bounded retained preview.
    pub operation: ToolRequestDraftOperation,
    /// Total argument bytes observed from the provider for this generation.
    pub argument_bytes: usize,
    /// Whether bytes were omitted from the bounded retained preview.
    pub truncated: bool,
}

/// Live-only request-draft mutation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolRequestDraftOperation {
    /// Append one contiguous byte batch at `offset`.
    Append {
        /// Expected retained-stream offset before applying `text`.
        offset: usize,
        /// Newly observed UTF-8 provider argument bytes.
        text: String,
    },
    /// Replace local draft state with a bounded checkpoint.
    Checkpoint {
        /// Original stream offset represented by the first retained byte.
        start_offset: usize,
        /// Bounded retained UTF-8 preview.
        text: String,
    },
    /// Remove the draft at a terminal boundary.
    Remove {
        /// Why the live-only draft ended.
        reason: ToolRequestDraftTerminalReason,
    },
}

/// Terminal reason for removing a live request draft.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolRequestDraftTerminalReason {
    /// Complete arguments were accepted by the provider stream.
    Completed,
    /// The owning model turn was cancelled.
    Cancelled,
    /// Provider argument assembly failed or was invalid.
    Invalid,
    /// A newer generation superseded this draft.
    Superseded,
}

/// Session projection kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionProjectionKind {
    /// Transcript conversation view.
    Transcript,
    /// User input history view.
    InputHistory,
    /// Runtime-work lifecycle view.
    RuntimeWork,
    /// Tool invocation timeline view.
    ToolTimeline,
    /// Audit-oriented chronological event view.
    AuditLog,
}

/// Stable source-event range covered by a projection item or window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionSourceRange {
    /// First source event sequence included in the range.
    pub start_sequence: u64,
    /// Last source event sequence included in the range.
    pub end_sequence: u64,
}

/// Anchor point for a projection window query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectionWindowAnchor {
    /// Start from the latest available projection content.
    Latest,
    /// Start before the item that covers the given source event sequence.
    BeforeSequence(u64),
    /// Start after the item that covers the given source event sequence.
    AfterSequence(u64),
    /// Center the window around the item that covers the given source event sequence.
    AroundSequence(u64),
}

/// Direction used when extending a projection window from its anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectionWindowDirection {
    /// Select older content first.
    Backward,
    /// Select newer content first.
    Forward,
}

/// Semantic target for a projection window query.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionWindowTarget {
    /// Minimum number of projection items to include when available.
    #[serde(default)]
    pub min_items: Option<usize>,
    /// Minimum estimated display rows to include when available.
    #[serde(default)]
    pub min_estimated_rows: Option<usize>,
    /// Minimum content bytes to include when available.
    #[serde(default)]
    pub min_bytes: Option<usize>,
    /// Width used by row estimation, when the caller has one.
    #[serde(default)]
    pub width_columns: Option<u16>,
}

/// Safety limits for bounded projection window queries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionWindowLimits {
    /// Maximum projection items to return.
    pub max_items: usize,
    /// Maximum source events to scan while trying to satisfy the target.
    pub max_events_scanned: usize,
    /// Maximum content bytes to return.
    pub max_bytes: usize,
}

/// Request for a semantic window over a session projection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionWindowRequest {
    /// Projection to query.
    pub projection: SessionProjectionKind,
    /// Anchor from which the window is selected.
    pub anchor: ProjectionWindowAnchor,
    /// Direction to extend the window from the anchor.
    pub direction: ProjectionWindowDirection,
    /// Desired semantic window size.
    pub target: ProjectionWindowTarget,
    /// Hard safety limits for the query.
    pub limits: ProjectionWindowLimits,
}

/// Semantic category for an item in the transcript projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptProjectionItemKind {
    /// User-authored message.
    UserMessage,
    /// Assistant-authored message.
    AssistantMessage,
    /// Assistant reasoning content.
    Reasoning,
    /// Tool invocation or tool output content.
    ToolInvocation,
    /// Permission request or resolution content.
    Permission,
    /// Context compaction marker or summary.
    ContextCompaction,
    /// Working-directory change marker.
    WorkingDirectoryChange,
    /// Other transcript-visible event group.
    Other,
}

/// Transcript projection item metadata returned by projection window queries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptProjectionItem {
    /// Semantic item category.
    pub kind: TranscriptProjectionItemKind,
    /// Source events covered by this item.
    pub source_range: ProjectionSourceRange,
    /// Estimated display rows for this item at the requested width.
    #[serde(default)]
    pub estimated_rows: Option<usize>,
    /// Approximate content byte count represented by this item.
    pub content_bytes: usize,
}

/// Result of a projection window query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionWindow {
    /// Projection that produced the window.
    pub projection: SessionProjectionKind,
    /// Transcript items selected for the window.
    #[serde(default)]
    pub transcript_items: Vec<TranscriptProjectionItem>,
    /// Source range covered by the selected window.
    #[serde(default)]
    pub source_range: Option<ProjectionSourceRange>,
    /// Whether older projection content exists before this window.
    pub has_older: bool,
    /// Whether newer projection content exists after this window.
    pub has_newer: bool,
    /// Number of source events scanned to build this window.
    pub scanned_events: usize,
}

/// One read-only bounded canonical event page selected by a semantic projection.
///
/// The source range is the exact interval owned by `events`, including intervening
/// non-presenting events. Empty projections can still advance that range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionHistoryPage {
    /// Session owning the canonical events.
    pub session_id: SessionId,
    /// Projection selection and continuation metadata.
    pub window: ProjectionWindow,
    /// Canonical events within `window.source_range`, in source order.
    pub events: Vec<SessionEvent>,
}

/// Typed semantic data returned by a tool invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolInvocationResult {
    /// Plain textual result.
    Text { text: String },
    /// Structured JSON result encoded as a JSON string for codec stability.
    Json { value: String },
    /// Opaque plugin artifact rendered by visual adapters.
    Artifact { artifact: Box<ToolArtifact> },
}

/// Structured model-visible content retained with a tool invocation result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolResultContent {
    /// Plain text content.
    Text { text: String },
    /// Inline image bytes.
    Image { image: ToolImageContent },
    /// Durable image reference.
    ImageRef { image: ToolImageRefContent },
}

/// Provider-neutral image reference retained in session history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolImageRefContent {
    pub path: String,
    pub mime_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_key: Option<String>,
    #[serde(default)]
    pub metadata: ToolImageMetadata,
}

/// Provider-neutral inline image retained in session history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolImageContent {
    pub mime_type: String,
    pub data_base64: String,
    #[serde(default)]
    pub metadata: ToolImageMetadata,
}

/// Image metadata retained independently of any renderer or provider.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolImageMetadata {
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub byte_len: Option<u64>,
    #[serde(default)]
    pub source_path: Option<String>,
}

/// Durable renderer-neutral terminal result of one tool invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolInvocationResultRecord {
    /// Invocation that produced this result.
    pub invocation_id: String,
    /// Model-visible text returned by the invocation.
    pub model_output: String,
    /// Whether the invocation reported an error.
    pub is_error: bool,
    /// Structured model-visible content supplied by the tool owner.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content: Vec<ToolResultContent>,
    /// Latest retained plugin-owned presentation checkpoint at the terminal boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation: Option<bcode_tool_models::ToolPresentationUpdate>,
    /// Optional typed semantic result supplied by the tool owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<ToolInvocationResult>,
}

/// Opaque artifact produced by a tool plugin and rendered by visual adapters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolArtifact {
    /// Stable artifact identifier within the session/tool call.
    pub artifact_id: String,
    /// Plugin that produced the artifact data.
    pub producer_plugin_id: String,
    /// Plugin-owned artifact schema identifier.
    pub schema: String,
    /// Artifact schema version.
    pub schema_version: u32,
    /// Tool call that produced the artifact, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Optional display title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Plugin-owned artifact metadata. Hosts interpret some top-level keys, such as
    /// [`bcode_tool_models::TOOL_ARTIFACT_OUTPUT_LINES_KEY`] and `duration_ms`.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub metadata: serde_json::Value,
    /// Artifact byte/sidecar references.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<ToolArtifactRef>,
}

impl ToolArtifact {
    /// Lines of output the result stands for, when its plugin states them.
    #[must_use]
    pub fn output_lines(&self) -> Option<u64> {
        self.metadata
            .get(bcode_tool_models::TOOL_ARTIFACT_OUTPUT_LINES_KEY)?
            .as_u64()
    }
}

/// Reference to plugin-owned artifact bytes or structured sidecar data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolArtifactRef {
    /// Plugin-owned reference key.
    pub key: String,
    /// Media type of the referenced data, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    /// Storage location for the referenced data, when externalized.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_uri: Option<String>,
    /// Referenced data length in bytes, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_len: Option<u64>,
    /// Plugin-owned reference metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
}

/// How the message of a turn that ended with [`ModelTurnOutcome::Error`] because the daemon
/// running it stopped begins. Recovery by the next daemon writes it; the turn's own work never
/// reported a failure.
pub const INTERRUPTED_TURN_MESSAGE: &str = "daemon stopped before runtime work finished";

/// Whether a failed turn's message says the daemon running it stopped, rather than that the
/// turn itself failed.
#[must_use]
pub fn is_interrupted_turn_message(message: &str) -> bool {
    message.starts_with(INTERRUPTED_TURN_MESSAGE)
}

/// Model turn terminal outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelTurnOutcome {
    Completed,
    Cancelled,
    Error,
    IdleTimeout,
    ToolRoundLimitReached,
    ProviderUnavailable,
}

/// Derived outcome of valuing one provider request's reported usage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SessionCostEstimate {
    /// Complete estimate with the exact normalized rates used for each component.
    Estimated {
        /// ISO 4217 currency code.
        currency: String,
        /// Total estimated cost in micros of `currency`.
        total_micros: u64,
        /// Independently priced components whose sum produces `total_micros`.
        #[serde(default)]
        components: Vec<SessionCostComponent>,
        /// Normalized source label.
        source: String,
        /// Source revision, when available.
        #[serde(default)]
        revision: Option<String>,
    },
    /// Usage was preserved but could not be estimated completely and unambiguously.
    Unavailable {
        /// Typed, renderer-neutral reason.
        reason: SessionCostUnavailableReason,
    },
}

/// One component of a derived provider-request valuation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCostComponent {
    /// Normalized pricing bucket label.
    pub bucket: String,
    /// Optional normalized modality label.
    #[serde(default)]
    pub modality: Option<String>,
    /// Provider-reported tokens charged by this component.
    pub tokens: u32,
    /// Applied price in currency micros per million tokens.
    pub price_micros: u64,
    /// Estimated component cost in currency micros.
    pub cost_micros: u64,
}

/// Why a provider request's usage could not be estimated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionCostUnavailableReason {
    RequestIdentityUnavailable,
    RequestPricingUnavailable,
    ProviderUsageIncomplete,
    RequiredPricingContextUnavailable,
    DetailedUsageUnavailable,
    PricingRuleUnavailableOrAmbiguous,
    UnsupportedPricingUnit,
    ConflictingUsage,
}

/// Portable catalog deployment identity needed to price recorded usage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPricingTarget {
    /// Catalog provider domain.
    pub provider: String,
    /// Normalized auth mode, not credentials or profile secrets.
    pub auth_mode: String,
    /// Normalized serving surface.
    pub api_surface: String,
    /// Optional integration discriminator.
    pub integration: Option<String>,
}

/// Session-owned normalized pricing context for one provider request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPricingContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_class: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_ttl_seconds: Option<u64>,
}

/// Session-owned normalized independently priced usage bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPricingUsageDetail {
    pub bucket: String,
    pub modality: String,
    pub tokens: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_ttl_seconds: Option<u64>,
}

/// Provider-neutral token usage persisted with a session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTokenUsage {
    /// Unique provider request-attempt identifier, when recorded by the current runtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// Stable identity of this cumulative usage observation within the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_id: Option<String>,
    /// Monotonic cumulative observation ordinal within the request.
    #[serde(default)]
    pub observation_ordinal: u32,
    /// Whether this observation is authoritative and cannot be superseded.
    /// Cost is derived independently and may be explicitly repriced without changing this fact.
    #[serde(default)]
    pub terminal: bool,
    /// Exact provider and model attribution for this usage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<Box<ModelRequestIdentity>>,
    /// Request pricing target captured at dispatch, when the catalog selects a deployment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing_target: Option<Box<SessionPricingTarget>>,
    /// Stable catalog provider captured for this request attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_provider_id: Option<String>,
    /// Stable catalog entry captured for this request attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_entry_id: Option<String>,
    /// Catalog family captured for pricing provenance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_family: Option<String>,
    /// Normalized deployment/API surface captured for pricing provenance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_api_surface: Option<String>,
    /// Tokens supplied to the model for this turn or provider round.
    #[serde(default)]
    pub input_tokens: Option<u32>,
    /// Tokens generated by the model for this turn or provider round.
    #[serde(default)]
    pub output_tokens: Option<u32>,
    /// Provider-reported total tokens, when available.
    #[serde(default)]
    pub total_tokens: Option<u32>,
    /// Input tokens served from a provider cache, when available.
    #[serde(default)]
    pub cached_input_tokens: Option<u32>,
    /// Input tokens written to a provider prompt cache, when available.
    #[serde(default)]
    pub cache_write_input_tokens: Option<u32>,
    /// Pricing context confirmed for this provider round.
    #[serde(default)]
    pub pricing_context: SessionPricingContext,
    /// Detailed independently priced normalized usage buckets.
    #[serde(default)]
    pub pricing_usage_details: Vec<SessionPricingUsageDetail>,
    /// Derived cost, cost reported by a native harness, or historical estimate evidence.
    ///
    /// Historical evidence is retained for format compatibility. New runtime
    /// [`SessionEventKind::ModelUsage`] events leave this unset; authoritative usage facts are
    /// priced in derived state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<SessionCostEstimate>,
    /// Reasoning tokens reported separately by a provider, when available.
    #[serde(default)]
    pub reasoning_tokens: Option<u32>,
}

/// Tokens of one or more usage observations, split by how the provider served them.
///
/// Input served from a provider cache is counted apart from the rest of the input, so a
/// multi-round conversation that re-sends its growing context each round is not mistaken for
/// that much new input.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTokenBreakdown {
    /// Input not served from a provider cache (including input written to one).
    #[serde(default)]
    pub uncached_input: u64,
    /// Input served from a provider cache.
    #[serde(default)]
    pub cached_input: u64,
    /// Generated output.
    #[serde(default)]
    pub output: u64,
}

impl SessionTokenBreakdown {
    /// The split of one usage observation.
    #[must_use]
    pub fn of(usage: &SessionTokenUsage) -> Self {
        let input = u64::from(usage.input_tokens.unwrap_or_default());
        let cached = u64::from(usage.cached_input_tokens.unwrap_or_default()).min(input);
        Self {
            uncached_input: input - cached,
            cached_input: cached,
            output: u64::from(usage.output_tokens.unwrap_or_default()),
        }
    }

    /// Every token counted.
    #[must_use]
    pub const fn total(&self) -> u64 {
        self.uncached_input
            .saturating_add(self.cached_input)
            .saturating_add(self.output)
    }

    /// Uncached input plus output: the tokens a cache does not discount.
    #[must_use]
    pub const fn uncached_total(&self) -> u64 {
        self.uncached_input.saturating_add(self.output)
    }

    /// The sum of `self` and `other`, saturating.
    #[must_use]
    pub const fn saturating_add(self, other: Self) -> Self {
        Self {
            uncached_input: self.uncached_input.saturating_add(other.uncached_input),
            cached_input: self.cached_input.saturating_add(other.cached_input),
            output: self.output.saturating_add(other.output),
        }
    }

    /// `self` with `other` added (`add`) or taken away; `None` when a count would overflow or
    /// go below zero.
    #[must_use]
    pub const fn checked_adjust(self, other: Self, add: bool) -> Option<Self> {
        let (Some(uncached_input), Some(cached_input), Some(output)) = (if add {
            (
                self.uncached_input.checked_add(other.uncached_input),
                self.cached_input.checked_add(other.cached_input),
                self.output.checked_add(other.output),
            )
        } else {
            (
                self.uncached_input.checked_sub(other.uncached_input),
                self.cached_input.checked_sub(other.cached_input),
                self.output.checked_sub(other.output),
            )
        }) else {
            return None;
        };
        Some(Self {
            uncached_input,
            cached_input,
            output,
        })
    }

    /// The larger of each count of `self` and `other`.
    #[must_use]
    pub fn max(self, other: Self) -> Self {
        Self {
            uncached_input: self.uncached_input.max(other.uncached_input),
            cached_input: self.cached_input.max(other.cached_input),
            output: self.output.max(other.output),
        }
    }
}

/// Compact canonical accounting state derived from all model-usage events in a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionUsageSummary {
    /// Published billing capture status from the latest request, without raw provider data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_usage_capture_issue: Option<UsageCaptureIssue>,
    /// Monotonic derived-cost revision. Repricing advances this without appending an event.
    #[serde(default)]
    pub cost_revision: u64,
    /// Canonical boundary represented by this snapshot, supplied by the session owner.
    ///
    /// This is a projection checkpoint, not a durable transport resume token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through_sequence: Option<u64>,
    /// Cumulative metered tokens across the latest canonical observation for every request.
    #[serde(default)]
    pub cumulative_metered_tokens: u64,
    /// Estimated totals grouped by ISO 4217 currency code.
    #[serde(default)]
    pub totals_micros: BTreeMap<String, u64>,
    /// Number of represented usage observations with a complete derived estimate.
    #[serde(default)]
    pub estimated_usage_count: u64,
    /// Number of represented usage observations whose estimate is explicitly unavailable.
    #[serde(default)]
    pub unavailable_usage_count: u64,
    /// Number of represented canonical usage observations.
    #[serde(default)]
    pub observed_usage_count: u64,
    /// Most recently committed canonical usage observation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_usage: Option<SessionTokenUsage>,
    /// The represented observations' tokens split into uncached input, cached input and output.
    ///
    /// Present only while it covers every represented observation: a summary recorded without
    /// it (or by a build that does not keep it) leaves it absent, and it is never guessed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_breakdown: Option<SessionTokenBreakdown>,
}

impl Default for SessionUsageSummary {
    /// An empty summary, whose (empty) token breakdown covers everything it represents.
    fn default() -> Self {
        Self {
            original_usage_capture_issue: None,
            cost_revision: 0,
            through_sequence: None,
            cumulative_metered_tokens: 0,
            totals_micros: BTreeMap::new(),
            estimated_usage_count: 0,
            unavailable_usage_count: 0,
            observed_usage_count: 0,
            latest_usage: None,
            token_breakdown: Some(SessionTokenBreakdown::default()),
        }
    }
}

impl SessionTokenUsage {
    /// Validate durable request attribution and cost arithmetic.
    ///
    /// # Errors
    ///
    /// Returns an error when only one of the request and observation identities is present or
    /// either is empty, usage without them declares itself terminal or has a nonzero ordinal,
    /// the attributed request identity differs from `request_id`, or estimated component costs
    /// do not exactly sum to the persisted total using checked arithmetic.
    pub fn validate(&self) -> Result<(), String> {
        match (&self.request_id, &self.observation_id) {
            (Some(request_id), Some(observation_id))
                if request_id.trim().is_empty() || observation_id.trim().is_empty() =>
            {
                return Err("request and observation identities must not be empty".to_string());
            }
            (Some(_), None) => {
                return Err("request-attributed usage requires an observation identity".to_string());
            }
            (None, Some(_)) => {
                return Err("observation identity requires a request identity".to_string());
            }
            (None, None) if self.terminal || self.observation_ordinal != 0 => {
                return Err(
                    "unattributed usage cannot declare observation lifecycle state".to_string(),
                );
            }
            _ => {}
        }
        if let Some(request) = &self.request
            && self.request_id.as_deref() != Some(request.request_id.as_str())
        {
            return Err("usage request identity does not match its attribution".to_owned());
        }
        if let Some(SessionCostEstimate::Estimated {
            total_micros,
            components,
            ..
        }) = &self.cost
        {
            let sum = components.iter().try_fold(0_u64, |sum, component| {
                sum.checked_add(component.cost_micros)
            });
            if sum != Some(*total_micros) {
                return Err(
                    "estimated cost components must exactly sum to total_micros".to_string()
                );
            }
        }
        Ok(())
    }

    /// Return the most reliable total token count for spend/session metering.
    #[must_use]
    pub fn metered_total_tokens(&self) -> Option<u32> {
        self.total_tokens.or_else(|| {
            let input = self.input_tokens.unwrap_or_default();
            let output = self.output_tokens.unwrap_or_default();
            (self.input_tokens.is_some() || self.output_tokens.is_some())
                .then_some(input.saturating_add(output))
        })
    }

    /// Return ordinary input after removing cache-read and cache-write subsets.
    #[must_use]
    pub const fn uncached_input_tokens(&self) -> Option<u32> {
        match self.input_tokens {
            Some(input) => Some(
                input
                    .saturating_sub(match self.cached_input_tokens {
                        Some(tokens) => tokens,
                        None => 0,
                    })
                    .saturating_sub(match self.cache_write_input_tokens {
                        Some(tokens) => tokens,
                        None => 0,
                    }),
            ),
            None => None,
        }
    }
}

/// Fine-grained diagnostic event persisted for session post-mortems.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTraceEvent {
    /// Milliseconds since the Unix epoch when this trace event was recorded.
    pub timestamp_ms: u64,
    /// Optional model turn associated with this trace event.
    #[serde(default)]
    pub turn_id: Option<String>,
    /// Diagnostic phase.
    pub phase: SessionTracePhase,
    /// Structured diagnostic payload.
    pub payload: SessionTracePayload,
}

/// Diagnostic phase for a [`SessionTraceEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionTracePhase {
    ModelRequestBuilt,
    ModelProviderRoundStarted,
    ModelProviderRoundFinished,
    ModelProviderEvent,
    ToolInvocationStarted,
    ToolPolicyEvaluated,
    ToolPermissionWaitStarted,
    ToolPermissionWaitFinished,
    ToolInvocationFinished,
    SkillInvoked,
    SkillSuggested,
    SkillActivated,
    SkillDeactivated,
    SkillContextLoaded,
    SkillInvocationFailed,
    ContextCompactionSkipped,
    ContextCompactionStarted,
    ContextCompactionFinished,
    ToolInvocationOutput,
    /// Diagnostic compaction detail that does not represent lifecycle progress.
    ContextCompactionDiagnostic,
}

/// Structured model-provider streaming event for user-facing progress and debug correlation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderStreamEvent {
    /// Provider turn started.
    TurnStarted,
    /// Provider started streaming a tool call.
    ToolCallStarted {
        /// Internal provider tool-call identifier for debugging and event correlation.
        tool_call_id: String,
        /// User-facing tool name.
        tool_name: String,
    },
    /// Provider assembled tool-call arguments.
    ToolCallProgress {
        /// Internal provider tool-call identifier for debugging and event correlation.
        tool_call_id: String,
        /// User-facing tool name.
        tool_name: String,
        /// Total assembled argument bytes received so far.
        argument_bytes: usize,
    },
    /// Provider finished a tool call.
    ToolCallFinished {
        /// Internal provider tool-call identifier for debugging and event correlation.
        tool_call_id: String,
        /// User-facing tool name.
        tool_name: String,
    },
    /// Provider stream has not produced meaningful progress for a warning threshold.
    NoProgressWarning {
        /// Seconds without meaningful provider progress.
        idle_seconds: u64,
        /// Active tool-call progress, when the provider was streaming tool arguments.
        active_tool_call: Option<ProviderToolCallProgress>,
    },
    /// Provider scheduled an automatic retry after a rate-limit/quota reset wait.
    RetryScheduled {
        /// User-facing retry message.
        message: String,
        /// Unix timestamp when retry should be attempted.
        retry_at_unix: u64,
    },
}

/// Structured provider tool-call argument progress.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderToolCallProgress {
    /// Internal provider tool-call identifier for debugging and event correlation.
    pub tool_call_id: String,
    /// User-facing tool name.
    pub tool_name: String,
    /// Total assembled argument bytes received so far.
    pub argument_bytes: usize,
}

/// Structured diagnostic payload for a [`SessionTraceEvent`].
///
/// IMPORTANT: This enum's binary `bmux_codec` representation is order-sensitive.
/// Do not reorder existing variants or insert new variants between existing ones.
/// Add new variants only at the end, each as a storage feature
/// (see [`event_storage_features`]), not as a new event schema version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionTracePayload {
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
    ToolInvocationStarted {
        tool_call_id: String,
        plugin_id: String,
        tool_name: String,
        side_effect: String,
        requires_permission: bool,
        arguments: Option<TraceBlobRef>,
    },
    ToolPolicyEvaluated {
        tool_call_id: String,
        agent_id: String,
        decision: String,
        reason: Option<String>,
    },
    ToolPermissionWait {
        permission_id: String,
        tool_call_id: String,
        approved: Option<bool>,
        duration_ms: Option<u64>,
    },
    ToolInvocationFinished {
        tool_call_id: String,
        duration_ms: u64,
        is_error: bool,
        output_bytes: usize,
        output: Option<TraceBlobRef>,
    },
    ContextCompaction {
        reason: String,
        projected_context_chars: usize,
        compacted: bool,
        message: Option<String>,
    },
    ProviderStreamEvent(ProviderStreamEvent),
}

/// Reference to a trace payload stored outside the main session event stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceBlobRef {
    pub sha256: String,
    pub path: String,
    pub content_type: String,
    pub byte_len: u64,
    pub redaction: TraceRedaction,
    #[serde(default)]
    pub completeness: TraceBlobCompleteness,
}

/// Reserved host-produced event type; ordinary provider details are never parsed as observations.
pub const REQUEST_CONTEXT_OBSERVATION_EVENT_TYPE: &str = "request_context_observation";
/// Maximum UTF-8 JSON detail bytes, checked before decoding.
pub const MAX_REQUEST_CONTEXT_OBSERVATION_DETAIL_BYTES: usize = 4096;
/// Maximum complete observation artifact bytes.
pub const MAX_REQUEST_CONTEXT_OBSERVATION_BLOB_BYTES: u64 = 131_072;

/// Versioned reference encoded inside the existing `ProviderEvent` detail string.
/// This is not a new persisted field/variant and grants no path access authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestContextObservationReference {
    /// Only version 1 is supported.
    pub version: u32,
    /// Exact host provider-round request identifier, not remote delivery identity.
    pub provider_request_id: String,
    /// Exact host request representation ordinal.
    pub request_ordinal: u64,
    /// Canonical sequence of the originating `ModelRequestBuilt` event.
    pub model_request_sequence: u64,
    /// Complete normalized artifact reference; locator remains opaque.
    pub blob: TraceBlobRef,
}

impl RequestContextObservationReference {
    /// Construct a validated version-1 reference.
    /// # Errors
    /// Rejects invalid identities, digest, size, content type or completeness.
    pub fn new(
        provider_request_id: String,
        request_ordinal: u64,
        model_request_sequence: u64,
        blob: TraceBlobRef,
    ) -> Result<Self, &'static str> {
        let value = Self {
            version: 1,
            provider_request_id,
            request_ordinal,
            model_request_sequence,
            blob,
        };
        value.validate()?;
        Ok(value)
    }

    /// Validate representation only; does not verify blob bytes or authorize its locator.
    /// # Errors
    /// Rejects unsupported versions, invalid IDs, non-lowercase SHA-256, oversized/empty
    /// artifacts or paths, non-JSON artifacts and incomplete retention.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.version != 1
            || self.provider_request_id.is_empty()
            || self.provider_request_id.len() > 1024
            || self.provider_request_id.chars().any(char::is_control)
            || self.request_ordinal == 0
            || self.blob.path.is_empty()
            || self.blob.path.len() > 512
            || self.blob.path.chars().any(char::is_control)
            || self.blob.sha256.len() != 64
            || !self
                .blob
                .sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            || self.blob.byte_len == 0
            || self.blob.byte_len > MAX_REQUEST_CONTEXT_OBSERVATION_BLOB_BYTES
            || self.blob.content_type != "application/json"
            || self.blob.completeness != TraceBlobCompleteness::Complete
        {
            return Err("unsupported or invalid request context observation reference");
        }
        Ok(())
    }

    /// Encode compact bounded JSON for the reserved event type only.
    /// # Errors
    /// Rejects invalid values, serialization failures or an oversized detail.
    pub fn encode(&self) -> Result<String, &'static str> {
        self.validate()?;
        let detail =
            serde_json::to_string(self).map_err(|_| "observation reference encoding failed")?;
        if detail.len() > MAX_REQUEST_CONTEXT_OBSERVATION_DETAIL_BYTES {
            return Err("observation reference detail too large");
        }
        Ok(detail)
    }

    /// Parse only a reserved event's bounded detail; never parse ordinary diagnostic text.
    /// # Errors
    /// Rejects other event types, oversized/malformed JSON, unknown fields or invalid values.
    pub fn parse(event_type: &str, detail: &str) -> Result<Self, &'static str> {
        if event_type != REQUEST_CONTEXT_OBSERVATION_EVENT_TYPE
            || detail.len() > MAX_REQUEST_CONTEXT_OBSERVATION_DETAIL_BYTES
        {
            return Err("unsupported or oversized observation detail");
        }
        let json: serde_json::Value =
            serde_json::from_str(detail).map_err(|_| "invalid observation reference JSON")?;
        if json
            .get("blob")
            .and_then(serde_json::Value::as_object)
            .is_none_or(|blob| {
                blob.keys().any(|key| {
                    !matches!(
                        key.as_str(),
                        "sha256"
                            | "path"
                            | "content_type"
                            | "byte_len"
                            | "redaction"
                            | "completeness"
                    )
                })
            })
        {
            return Err("invalid observation blob reference fields");
        }
        let value: Self =
            serde_json::from_value(json).map_err(|_| "invalid observation reference JSON")?;
        value.validate()?;
        Ok(value)
    }
}

/// Reserved host-produced provider-event type carrying a normalized provider error.
pub const PROVIDER_ERROR_EVENT_TYPE: &str = "provider_error";
/// Maximum UTF-8 JSON detail bytes for [`ProviderErrorRecord`], checked before decoding.
pub const MAX_PROVIDER_ERROR_DETAIL_BYTES: usize = 4096;
/// Maximum ASCII bytes accepted for a sanitized provider error code.
const MAX_PROVIDER_ERROR_CODE_BYTES: usize = 64;
/// Fallback error code used when a provider supplies no safe machine code.
const FALLBACK_PROVIDER_ERROR_CODE: &str = "provider_error";

/// Versioned, secret-safe normalized provider error recorded in a session trace event.
///
/// Uses the existing `SessionTracePayload::ProviderEvent` variant so older builds keep reading
/// and writing the session without a storage-feature bump.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderErrorRecord {
    /// Only version 1 is supported.
    pub version: u32,
    /// Normalized provider error category (`"auth"`, `"rate_limit"`, `"overloaded"`, ...).
    pub category: String,
    /// Normalized safe provider or host error code.
    pub code: String,
    /// Sanitized bounded human-readable message.
    pub message: String,
    /// Whether the provider marked the error retryable.
    #[serde(default)]
    pub retryable: bool,
}

impl ProviderErrorRecord {
    /// Construct a version-1 provider error record, normalizing optional diagnostic fields so a
    /// valid category is never dropped due to an empty, malformed, oversized, or secret-shaped
    /// provider code or message.
    #[must_use]
    pub fn new(
        category: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<String>,
        retryable: bool,
    ) -> Self {
        let category = category.into();
        let code = Self::normalize_code(&code.into(), &category);
        let message = Self::clean_message(&message.into());
        let mut record = Self {
            version: 1,
            category,
            code,
            message,
            retryable,
        };
        record.fit_detail_budget();
        record
    }

    fn is_safe_code(code: &str) -> bool {
        const SECRET_PREFIXES: &[&str] = &[
            "sk-",
            "sk_",
            "pk-",
            "pk_",
            "rk-",
            "rk_",
            "ghp_",
            "gho_",
            "ghu_",
            "ghs_",
            "ghr_",
            "github_pat_",
            "glpat-",
            "xai-",
            "aiza",
            "akia",
            "asia",
            "eyj",
        ];
        if code.is_empty()
            || code.len() > MAX_PROVIDER_ERROR_CODE_BYTES
            || !code
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        {
            return false;
        }
        let lower = code.to_ascii_lowercase();
        !SECRET_PREFIXES
            .iter()
            .any(|prefix| lower.starts_with(prefix))
            && Self::redact_bare_tokens(code) == code
    }

    fn normalize_code(raw: &str, category: &str) -> String {
        let trimmed = raw.trim();
        if Self::is_safe_code(trimmed) {
            return trimmed.to_owned();
        }
        if Self::is_safe_code(category) {
            return category.to_owned();
        }
        FALLBACK_PROVIDER_ERROR_CODE.to_owned()
    }

    fn redact_bare_tokens(raw: &str) -> String {
        const PREFIXES: &[(&str, usize)] = &[
            ("sk-", 4),
            ("sk_", 4),
            ("pk-", 4),
            ("pk_", 4),
            ("rk-", 4),
            ("rk_", 4),
            ("xai-", 4),
            ("ghp_", 4),
            ("gho_", 4),
            ("ghu_", 4),
            ("ghs_", 4),
            ("ghr_", 4),
            ("github_pat_", 4),
            ("glpat-", 4),
            ("akia", 16),
            ("asia", 16),
            ("aiza", 12),
            ("eyj", 24),
        ];
        let is_tok = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.');
        let bytes = raw.as_bytes();
        let lower = raw.to_ascii_lowercase();
        let mut spans: Vec<(usize, usize)> = Vec::new();
        for &(prefix, min_body) in PREFIXES {
            let mut from = 0;
            while let Some(rel) = lower[from..].find(prefix) {
                let start = from + rel;
                let body_start = start + prefix.len();
                if start > 0 && bytes[start - 1].is_ascii_alphanumeric() {
                    from = body_start;
                    continue;
                }
                let mut end = body_start;
                while end < bytes.len() && is_tok(bytes[end]) {
                    end += 1;
                }
                while end > body_start && bytes[end - 1] == b'.' {
                    end -= 1;
                }
                let matches_jwt = prefix != "eyj"
                    || raw[start..end].matches('.').count() == 2
                        && raw[start..end].contains(".eyJ");
                if end.saturating_sub(body_start) >= min_body && matches_jwt {
                    spans.push((start, end));
                    from = end;
                } else {
                    from = body_start;
                }
            }
        }
        if spans.is_empty() {
            return raw.to_owned();
        }
        spans.sort_unstable();
        let mut out = String::with_capacity(raw.len());
        let mut cursor = 0;
        for (start, end) in spans {
            if start < cursor {
                continue;
            }
            out.push_str(&raw[cursor..start]);
            out.push_str("[REDACTED]");
            cursor = end;
        }
        out.push_str(&raw[cursor..]);
        out
    }

    fn clean_message(raw: &str) -> String {
        let redacted = Self::redact_bare_tokens(raw);
        let mut cleaned = String::with_capacity(redacted.len().min(2048));
        for ch in redacted.chars() {
            let mapped = match ch {
                '\r' | '\n' | '\t' => ' ',
                other if other.is_control() => continue,
                other => other,
            };
            if cleaned.len() + mapped.len_utf8() > 2048 {
                break;
            }
            cleaned.push(mapped);
        }
        cleaned
    }

    fn fit_detail_budget(&mut self) {
        while serde_json::to_string(self)
            .is_ok_and(|json| json.len() > MAX_PROVIDER_ERROR_DETAIL_BYTES)
        {
            if self.message.is_empty() {
                break;
            }
            let mut target = self.message.len() / 2;
            while target > 0 && !self.message.is_char_boundary(target) {
                target -= 1;
            }
            self.message.truncate(target);
        }
    }

    /// Validate version and required non-empty fields.
    ///
    /// # Errors
    /// Rejects unsupported versions, empty or invalid category/code, or control characters.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.version != 1
            || self.category.is_empty()
            || self.category.len() > 64
            || self.category.chars().any(char::is_control)
            || !Self::is_safe_code(&self.code)
        {
            return Err("unsupported or invalid provider error record");
        }
        Ok(())
    }

    /// Encode compact bounded JSON for [`PROVIDER_ERROR_EVENT_TYPE`].
    ///
    /// # Errors
    /// Rejects invalid values, serialization failures, or an oversized detail.
    pub fn encode(&self) -> Result<String, &'static str> {
        self.validate()?;
        let detail =
            serde_json::to_string(self).map_err(|_| "provider error record encoding failed")?;
        if detail.len() > MAX_PROVIDER_ERROR_DETAIL_BYTES {
            return Err("provider error record detail too large");
        }
        Ok(detail)
    }

    /// Parse only a reserved [`PROVIDER_ERROR_EVENT_TYPE`] detail.
    ///
    /// # Errors
    /// Rejects other event types, oversized/malformed JSON, unknown fields, or invalid values.
    pub fn parse(event_type: &str, detail: &str) -> Result<Self, &'static str> {
        if event_type != PROVIDER_ERROR_EVENT_TYPE || detail.len() > MAX_PROVIDER_ERROR_DETAIL_BYTES
        {
            return Err("unsupported or oversized provider error detail");
        }
        let value: Self =
            serde_json::from_str(detail).map_err(|_| "malformed provider error detail")?;
        value.validate()?;
        Ok(value)
    }
}

/// Whether a trace blob represents complete or bounded retained content.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceBlobCompleteness {
    /// The blob is the complete payload supplied to the trace store.
    #[default]
    Complete,
    /// The blob contains retained content, but the upstream tool or trace writer may have bounded it.
    Retained,
    /// The blob was truncated while being written by the trace store.
    Truncated,
}

/// Redaction status for a trace blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceRedaction {
    None,
    Automatic,
    ManualRequired,
}

/// Origin of a session model selection.
///
/// Only [`ModelSelectionSource::UserExplicit`] represents a deliberate in-session choice by the
/// user. Every other source is a resolved default and must not pin the session model when the
/// session is later resumed.
///
/// IMPORTANT: This enum is persisted. Add new variants only at the end, each as a storage feature
/// (see [`event_storage_features`]), not as a new event schema version.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelSelectionSource {
    /// Resolved from declarative configuration rather than chosen in-session.
    ///
    /// This is the default so that events persisted before model-selection provenance existed
    /// decode as non-sticky config defaults rather than being mistaken for explicit choices.
    #[default]
    ConfigDefault,
    /// Selected directly by the user during the session, for example via the model picker.
    UserExplicit,
    /// Applied because an active skill declares a required model.
    SkillRequired,
    /// Applied because an active skill declares a preferred model.
    SkillPreferred,
    /// Applied from the resolved agent profile.
    AgentProfile,
}

impl ModelSelectionSource {
    /// Return whether this source should keep the model pinned across session resume.
    #[must_use]
    pub const fn is_sticky(self) -> bool {
        matches!(self, Self::UserExplicit)
    }

    /// Return whether a skill made the selection, so that it ends with the skill.
    #[must_use]
    pub const fn is_from_skill(self) -> bool {
        matches!(self, Self::SkillRequired | Self::SkillPreferred)
    }
}

/// Provider and model pair that scopes a remembered reasoning selection.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ModelScopeKey {
    /// Provider plugin id the reasoning selection applies to.
    pub provider: String,
    /// Model id the reasoning selection applies to.
    pub model: String,
}

impl ModelScopeKey {
    /// Create a scope key for a provider and model pair.
    #[must_use]
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
        }
    }
}

/// Correlation metadata for one permission checkpoint in a simultaneous batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionBatchCorrelation {
    /// Identifier shared by every checkpoint in the batch.
    pub batch_id: String,
    /// Zero-based provider-order position.
    pub call_index: usize,
    /// Total checkpoints in the batch.
    pub call_count: usize,
}

/// Session event payload.
///
/// IMPORTANT: This enum's binary `bmux_codec` representation is order-sensitive.
/// Do not reorder existing variants or insert new variants between existing ones.
/// Add new variants only at the end, each as a storage feature
/// (see [`event_storage_features`]), not as a new event schema version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionEventKind {
    SessionCreated {
        name: Option<String>,
        #[serde(default)]
        working_directory: PathBuf,
        /// Application that created the session. Recorded only here, so it is immutable and
        /// sits in the bounded creation prefix.
        #[serde(default)]
        origin: Option<Box<SessionOrigin>>,
    },
    ClientAttached {
        client_id: ClientId,
    },
    ClientDetached {
        client_id: ClientId,
    },
    UserMessage {
        client_id: ClientId,
        text: String,
        #[serde(default)]
        admission: TurnAdmissionMetadata,
    },
    AssistantDelta {
        text: String,
    },
    AssistantMessage {
        text: String,
    },
    ToolCallRequested {
        tool_call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        producer_plugin_id: Option<String>,
        tool_name: String,
        arguments_json: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        working_directory: Option<PathBuf>,
    },
    PermissionRequested {
        permission_id: String,
        /// The asking tool call; empty when `owner` names another owner.
        tool_call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        producer_plugin_id: Option<String>,
        tool_name: String,
        arguments_json: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        batch: Option<PermissionBatchCorrelation>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        policy_source: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        policy_reason: Option<String>,
        /// What asks when it is not a tool call (storage feature
        /// [`storage_features::PERMISSION_REQUEST_OWNER`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner: Option<PermissionOwner>,
    },
    PermissionResolved {
        permission_id: String,
        approved: bool,
    },
    ModelChanged {
        provider: String,
        model: String,
        /// Why this model became active.
        ///
        /// Defaults to [`ModelSelectionSource::ConfigDefault`] so pre-provenance history decodes
        /// as a non-sticky default.
        #[serde(default)]
        selection_source: ModelSelectionSource,
        /// Approved external credential connection the session authenticates with, if any.
        /// Never credential material; dispatch revalidates the approval.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        external_auth_binding: Option<String>,
        /// Exact selected provider account reference, never credentials or routing settings.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account_reference: Option<String>,
        /// Digest of the authorized execution configuration, never credentials.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        execution_fingerprint: Option<String>,
    },
    SystemMessage {
        text: String,
    },
    AgentChanged {
        agent_id: String,
    },
    ModelTurnStarted {
        turn_id: String,
    },
    ModelTurnFinished {
        turn_id: String,
        outcome: ModelTurnOutcome,
        #[serde(default)]
        message: Option<String>,
    },
    ModelUsage {
        turn_id: String,
        usage: SessionTokenUsage,
    },
    ContextCompacted {
        summary: String,
        compacted_through_sequence: u64,
    },
    SessionRenamed {
        name: Option<String>,
    },
    TraceEvent {
        trace: Box<SessionTraceEvent>,
    },
    SkillInvoked {
        skill_id: SkillId,
        arguments: String,
        #[serde(default)]
        source: Option<SkillSource>,
        invoked_at_ms: u64,
    },
    SkillSuggested {
        skill_id: SkillId,
        #[serde(default)]
        reason: Option<String>,
        suggested_at_ms: u64,
    },
    SkillActivated {
        skill_id: SkillId,
        #[serde(default)]
        source: Option<SkillSource>,
        mode: SkillActivationMode,
        activated_at_ms: u64,
    },
    SkillDeactivated {
        skill_id: SkillId,
        deactivated_at_ms: u64,
    },
    SkillContextLoaded {
        skill_id: SkillId,
        bytes_loaded: usize,
        truncated: bool,
        loaded_at_ms: u64,
        #[serde(default)]
        source: Option<SkillSource>,
        #[serde(default)]
        preview: Option<String>,
    },
    SkillInvocationFailed {
        skill_id: SkillId,
        error: String,
        failed_at_ms: u64,
    },
    /// Provider-exposed reasoning text delta.
    ///
    /// Legacy persisted compatibility shape. It loses representation kind, part identity, order,
    /// and lifecycle; new sessions use [`Self::AssistantReasoningActivity`].
    AssistantReasoningDelta {
        text: String,
    },
    /// Completed provider-exposed reasoning text.
    ///
    /// Legacy persisted compatibility shape with the same structural loss as
    /// [`Self::AssistantReasoningDelta`].
    AssistantReasoningMessage {
        text: String,
    },
    /// Durable runtime work start marker.
    RuntimeWorkStarted {
        work_id: WorkId,
        kind: RuntimeWorkKind,
        label: String,
        #[serde(default)]
        tool_call_id: Option<String>,
        #[serde(default)]
        plugin_id: Option<String>,
        #[serde(default)]
        service_interface: Option<String>,
        #[serde(default)]
        operation: Option<String>,
        #[serde(default)]
        parent_work_id: Option<WorkId>,
        #[serde(default)]
        started_at_ms: Option<u64>,
        #[serde(default)]
        cancellable: bool,
    },
    /// Durable runtime work cancellation request marker.
    RuntimeWorkCancelRequested {
        work_id: WorkId,
        #[serde(default)]
        requested_at_ms: Option<u64>,
        #[serde(default)]
        client_id: Option<ClientId>,
    },
    /// Durable runtime work finish marker.
    RuntimeWorkFinished {
        work_id: WorkId,
        status: RuntimeWorkStatus,
        #[serde(default)]
        finished_at_ms: Option<u64>,
        #[serde(default)]
        message: Option<String>,
    },
    /// Durable runtime work progress marker.
    RuntimeWorkProgress {
        work_id: WorkId,
        message: String,
        #[serde(default)]
        progress_at_ms: Option<u64>,
        #[serde(default)]
        completed_units: Option<u64>,
        #[serde(default)]
        total_units: Option<u64>,
    },
    /// Durable marker that a model turn cancellation was requested.
    ModelTurnCancelRequested {
        turn_id: String,
        #[serde(default)]
        requested_at_ms: Option<u64>,
        #[serde(default)]
        client_id: Option<ClientId>,
    },
    /// Durable marker that moves the session's canonical working directory.
    WorkingDirectoryChanged {
        old_working_directory: PathBuf,
        new_working_directory: PathBuf,
    },
    /// Durable provenance marker for sessions imported from external agents.
    SessionImported {
        source_id: String,
        source_display_name: String,
        external_session_id: String,
        imported_at_ms: u64,
        /// Digest of the imported source content, when recorded.
        #[serde(default)]
        content_digest: Option<String>,
    },
    /// Current generic provenance marker for a session derived from a stable source prefix.
    SessionDerived {
        source_session_id: SessionId,
        source_generation: u64,
        source_cutoff_sequence: u64,
        producer: String,
        operation_kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selected_source_sequence: Option<u64>,
        derived_at_ms: u64,
    },
    /// Durable marker for Ralph loop lifecycle events relevant to this session.
    RalphLifecycle {
        loop_name: String,
        state_dir: PathBuf,
        kind: String,
        message: String,
        occurred_at_ms: u64,
    },
    /// Durable session-specific model reasoning selection.
    ReasoningChanged {
        #[serde(default)]
        effort: Option<String>,
        #[serde(default)]
        summary: Option<String>,
        /// Provider and model this reasoning selection was made for.
        ///
        /// `None` for history persisted before reasoning selections were model-scoped; such
        /// entries apply to the session rather than to a specific model.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_scope: Option<ModelScopeKey>,
    },
    /// Renderer-neutral exchange request emitted while an invocation remains active.
    ToolExchangeRequested {
        request: ToolExchangeRequest,
    },
    /// Terminal renderer-neutral exchange resolution.
    ToolExchangeResolved {
        event: ToolExchangeResolutionEvent,
    },
    /// Provider-native context installed at a durable compaction boundary.
    ProviderContextCompacted {
        snapshot: ProviderContextSnapshot,
        compacted_through_sequence: u64,
    },
    /// Exact or estimated context occupancy associated with a request boundary.
    RequestContextObserved {
        observation: RequestContextObservation,
    },
    /// Compact plugin-owned status note; presentation-only and excluded from model context.
    PluginStatusNote {
        plugin_id: String,
        note_id: String,
        text: String,
        #[serde(default)]
        metadata: BTreeMap<String, serde_json::Value>,
    },
    /// Semantically inert current history retained faithfully by migration.
    InertHistory {
        event_type: String,
        payload: serde_json::Value,
    },
    /// Renderer-neutral lifecycle for one admitted tool invocation.
    ToolInvocationLifecycle {
        event: ToolInvocationLifecycleEvent,
    },
    /// Opaque durable renderer contribution. Transient contributions are rejected by persistence.
    ToolContribution {
        event: ToolContributionEvent,
    },
    /// Durable renderer-neutral terminal result for one tool invocation.
    ToolInvocationResultRecorded {
        record: ToolInvocationResultRecord,
    },
    /// Versioned renderer contribution with explicit host composition semantics.
    ToolContributionPlaced {
        envelope: ToolContributionEnvelope,
    },
    /// Durable provenance for a background execution session.
    ExecutionSessionCreated {
        provenance: Box<ExecutionSessionProvenance>,
        visibility: SessionVisibility,
    },
    /// Complete durable semantic state for one provider-reported reasoning activity.
    AssistantReasoningActivity {
        /// Model turn that owns the activity.
        turn_id: String,
        /// Complete terminal reasoning activity.
        activity: ReasoningActivity,
    },
    /// Complete durable assistant response segment with stable turn-local identity.
    AssistantResponseSegment {
        /// Application model turn that owns the segment.
        turn_id: String,
        /// Stable segment identifier scoped to `turn_id`.
        segment_id: String,
        /// Zero-based semantic order of the segment within the turn.
        segment_order: u32,
        /// Complete visible assistant text.
        text: String,
    },
    /// Complete durable assistant response segment with provider-authoritative cross-type position.
    PositionedAssistantResponseSegment {
        /// Application model turn that owns the segment.
        turn_id: String,
        /// Stable cross-type position within the turn.
        output_position: TurnOutputPosition,
        /// Stable segment identifier scoped to `turn_id`.
        segment_id: String,
        /// Zero-based assistant segment order within the turn.
        segment_order: u32,
        /// Complete visible assistant text.
        text: String,
    },
    /// Complete durable reasoning activity with provider-authoritative cross-type position.
    PositionedAssistantReasoningActivity {
        /// Application model turn that owns the activity.
        turn_id: String,
        /// Stable cross-type position within the turn.
        output_position: TurnOutputPosition,
        /// Complete terminal reasoning activity.
        activity: ReasoningActivity,
    },
    /// Durable tool request with provider-authoritative cross-type position.
    PositionedToolCallRequested {
        /// Application model turn that owns the request.
        turn_id: String,
        /// Stable cross-type position within the turn.
        output_position: TurnOutputPosition,
        /// Provider tool call identifier.
        tool_call_id: String,
        /// Plugin that owns the tool, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        producer_plugin_id: Option<String>,
        /// Model-visible tool name.
        tool_name: String,
        /// Complete JSON arguments.
        arguments_json: String,
        /// Working directory captured for execution, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        working_directory: Option<PathBuf>,
    },
    /// Durable diagnostic record of one negotiated feature implementation.
    ModelFeatureFidelityNegotiated {
        turn_id: String,
        feature: ModelFeatureFidelity,
    },
    SubmissionAccepted {
        submission: PromptSubmission,
    },
    SubmissionActivated {
        submission_id: SubmissionId,
        turn_id: TurnId,
        client_id: ClientId,
        text: String,
        admission: TurnAdmissionMetadata,
    },
    SubmissionCancelled {
        submission_id: SubmissionId,
    },
    /// Append-only authorization, distinct from acceptance and activation.
    SubmissionRecoveryAuthorized {
        submission_id: SubmissionId,
        expected_accepted_sequence: u64,
        operation_id: String,
        descriptor: SubmissionExecutionDescriptor,
    },
    /// Targeted cancellation with a durable conflicting-retry identity.
    SubmissionPendingCancelled {
        submission_id: SubmissionId,
        expected_accepted_sequence: u64,
        operation_id: String,
    },
    /// Nonterminal recovery observation; does not activate or remove pending input.
    SubmissionContextObserved {
        submission_id: SubmissionId,
        issue: SubmissionContextIssue,
    },
    /// Immutable fresh-child relationship and original request for retry reconciliation.
    ChildSessionCreated {
        /// Complete immutable creation request; child identity matches the event envelope.
        request: Box<SessionChildCreateRequest>,
        /// Immutable composed spawn request retained in the atomic creation prefix.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spawning: Option<Box<SessionSpawnRequest>>,
    },
    /// Parent-owned durable intent; unresolved child publication degrades all child pages.
    SessionChildLinked {
        /// Stable immediate child identity.
        child_id: SessionId,
    },
    /// Parent acknowledgment after verifying canonical child storage.
    SessionChildPublished {
        /// Identity whose publication was verified.
        child_id: SessionId,
        /// Verified child title at publication; not inferred from later metadata.
        title: Option<String>,
    },
    /// Explicit maintenance verified all canonical children under exclusive parent ownership.
    SessionChildrenReconciled {
        /// Number of verified child relationships at the maintenance boundary.
        verified_children: u64,
    },
    /// Durable evaluation admission, without generation input.
    MilestoneEvaluationRequested {
        request: SessionMilestoneEvaluationRequest,
    },
    /// Exact publication retry envelope, including optional title.
    MilestonePublicationRequested {
        request: SessionMilestonePublicationRequest,
    },
    /// Durable annotation excluded from model context.
    MilestonePublished {
        milestone: SessionMilestone,
    },
    /// Successful evaluation checkpoint, including no-result evaluations.
    MilestoneEvaluationCompleted {
        completion: SessionMilestoneEvaluationCompletion,
    },
    /// Automatic display title, not an explicit rename.
    AutomaticTitleUpdated {
        evaluation_id: String,
        title: String,
    },
    /// Versioned opt-in domain checkpoint transition; publication requires the new writer contract.
    DurableInteractionCommitted {
        operation: DurableInteractionOperation,
    },
    /// Original accepted-turn continuation transition.
    TurnContinuationCommitted {
        operation: Box<TurnContinuationOperation>,
    },
    /// Atomic owner-fenced native request claim, outcome, configuration or observation-page commit.
    ExternalHarnessOperation {
        operation: Box<ExternalHarnessOperation>,
    },
    /// Durable verified association with a managed native session, not diagnostic trace.
    ExternalBackendBound {
        version: u16,
        instance: Box<bcode_harness_models::HarnessInstance>,
        binding: Box<bcode_harness_models::HarnessSessionBinding>,
    },
    /// Retained managed input admission; does not itself deliver native input.
    ExternalSubmissionAccepted {
        version: u16,
        submission: Box<bcode_harness_models::HarnessSubmission>,
    },
    /// Correlated native delivery/execution/settlement evidence; never replay authority.
    ExternalDeliveryObserved {
        version: u16,
        receipt: Box<bcode_harness_models::HarnessReceipt>,
    },
    /// Normalized semantic native output. Observed tools never dispatch Bcode tools.
    ExternalObservationRecorded {
        version: u16,
        observation: Box<bcode_harness_models::HarnessObservation>,
    },
    /// Canonical resolution of an exact previously observed interaction.
    ExternalInteractionResponded {
        version: u16,
        interaction: Box<bcode_harness_models::HarnessInteraction>,
        response: Box<bcode_harness_models::HarnessResponse>,
    },
    /// The external resources of a `page` fence changed state: fetched into a new page version,
    /// waiting for approval, or denied (storage feature
    /// [`storage_features::PAGE_RESOURCES_RESOLVED`]). Renderers show its `page` in place of
    /// the fence.
    PageResourcesResolved {
        /// Page identity.
        page_id: String,
        /// SHA-256 (hex) of the fence's sanitized HTML.
        source_digest: String,
        /// Canonical sequence of the message that holds the fence.
        message_sequence: u64,
        /// The page with its fetched resources, when a version was stored.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        page: Option<Box<bcode_page_models::PageRef>>,
        /// URLs waiting for the user's approval.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pending: Vec<String>,
        /// URLs not fetched (denied by policy or the user, or failed), with the reason.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        not_fetched: Vec<PageResourceIssue>,
    },
    /// The session's delegation work queue changed (storage feature
    /// [`storage_features::DELEGATION_QUEUE`]). Holds the whole bounded queue; the latest such
    /// event is the current queue. Not model context and not shown in transcripts.
    DelegationQueueChanged {
        /// The queue after the change.
        queue: Box<delegation_queue::DelegationQueue>,
        /// Requests of tasks this change enqueued or re-recorded; snapshot tasks without a
        /// `request_sequence` find theirs here.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        requests: Vec<delegation_queue::DelegationQueuedRequest>,
    },
    /// The session's outcome ledger changed (storage feature
    /// [`storage_features::OUTCOME_LEDGER`]). Holds the whole bounded ledger; the latest such
    /// event is the current ledger. Not model context and not shown in transcripts.
    OutcomeLedgerChanged {
        /// The ledger after the change.
        ledger: Box<outcome_ledger::OutcomeLedger>,
    },
    /// The lifecycle of a queued skill invocation or compaction moved on (storage feature
    /// [`storage_features::WORK_SUBMISSIONS`]). Not model context: a skill's turn records its own
    /// user message, and a compaction its own boundary.
    WorkSubmissionChanged {
        /// The submission that carries the work.
        submission_id: SubmissionId,
        /// What changed.
        change: Box<WorkSubmissionChange>,
    },
    /// The tool round of a turn was opened or closed (storage feature
    /// [`storage_features::TURN_ROUNDS`]). The latest such event is the current state, unless its
    /// turn has ended. Not model context and not shown in transcripts.
    TurnRoundChanged {
        /// The turn the round belongs to.
        turn_id: String,
        /// The round's state after the change.
        round: TurnRoundState,
    },
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_question_names_the_host_a_url_connects_to() {
        for (url, host) in [
            ("https://cdn.example/a.js", "cdn.example"),
            ("https://cdn.example:8443?x=a@b", "cdn.example:8443"),
            ("https://cdn.example/@scope/a.js", "cdn.example"),
            ("https://cdn.example@other.test/a.js", "other.test"),
            ("https://cdn.example:443@other.test:81/", "other.test:81"),
            ("https://a@b@other.test#@cdn.example", "other.test"),
            ("https://other.test\\@cdn.example/", "other.test"),
            ("HTTPS:\\\\cdn.example@other.test", "other.test"),
            (" https:/\t/cdn.example@\nother.test/", "other.test"),
            ("https://user@[::1]:80/", "[::1]:80"),
            ("cdn.example:80/a", "cdn.example:80"),
        ] {
            let urls = [url.to_owned()];
            assert_eq!(super::url_hosts(&urls), [host], "{url:?}");
            let owner = super::PermissionOwner::Page {
                page_id: "page".to_owned(),
                source_digest: String::new(),
                message_sequence: 1,
            };
            assert_eq!(
                owner.headline(&urls),
                format!("This page wants to load 1 external resource from {host}")
            );
        }
        let repeated = ["https://a@x.test/1", "https://b@x.test/2", "file:///x"].map(str::to_owned);
        assert_eq!(super::url_hosts(&repeated), ["x.test"]);
    }

    #[test]
    fn permission_summary_preserves_optional_field_defaults() {
        let session_id = super::SessionId::new();
        let value = serde_json::json!({
            "permission_id": "checkpoint",
            "session_id": session_id,
            "tool_call_id": "call",
            "tool_name": "tool",
            "arguments_json": "{\"path\":\"untrusted\"}",
            "agent_id": "build"
        });
        let summary: super::PermissionSummary = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(summary.session_id, session_id);
        assert_eq!(summary.batch, None);
        assert_eq!(summary.policy_source, None);
        assert_eq!(summary.policy_reason, None);
        assert!(!summary.can_remember_policy);
        let mut expected = value;
        expected["can_remember_policy"] = serde_json::json!(false);
        assert_eq!(serde_json::to_value(&summary).unwrap(), expected);
    }
    #[test]
    fn delivery_only_acceptance_preserves_compatibility_defaults() {
        assert_eq!(
            super::MessageAcceptance::sent(),
            super::MessageAcceptance {
                queued: false,
                queue_position: None,
                disposition: super::MessageAcceptanceDisposition::StartedTurn,
            }
        );
    }
    #[test]
    fn prompt_submission_contracts_preserve_wire_values_and_reject_future_variants() {
        use super::{MessageAcceptanceDisposition as Disposition, PromptPlacement};

        for (placement, wire) in [
            (PromptPlacement::Steering, "\"steering\""),
            (PromptPlacement::FollowUp, "\"follow_up\""),
        ] {
            assert_eq!(serde_json::to_string(&placement).unwrap(), wire);
            assert_eq!(
                serde_json::from_str::<PromptPlacement>(wire).unwrap(),
                placement
            );
            assert_eq!(
                PromptPlacement::is_steering(&placement),
                placement == PromptPlacement::default()
            );
        }
        for (disposition, wire) in [
            (Disposition::StartedTurn, "\"started_turn\""),
            (Disposition::AppliedSteering, "\"applied_steering\""),
            (Disposition::QueuedFollowUp, "\"queued_follow_up\""),
            (Disposition::QueuedTurn, "\"queued_turn\""),
        ] {
            assert_eq!(serde_json::to_string(&disposition).unwrap(), wire);
            assert_eq!(
                serde_json::from_str::<Disposition>(wire).unwrap(),
                disposition
            );
            assert_eq!(
                Disposition::is_default(&disposition),
                disposition == Disposition::default()
            );
        }
        for unknown in ["\"future_variant\"", "null", "0", "{}"] {
            assert!(serde_json::from_str::<PromptPlacement>(unknown).is_err());
            assert!(serde_json::from_str::<Disposition>(unknown).is_err());
        }
    }
    use super::*;

    fn derivation_request() -> SessionDerivationRequest {
        SessionDerivationRequest {
            version: SESSION_DERIVATION_CONTRACT_VERSION,
            operation_id: SessionDerivationOperationId::new(),
            idempotency_key: "operation-1".to_owned(),
            source: SessionDerivationSourceSnapshot {
                version: SESSION_DERIVATION_CONTRACT_VERSION,
                session_id: SessionId::new(),
                generation: 42,
                latest_sequence: 24,
                title: Some("source".to_owned()),
                working_directory: PathBuf::from("/workspace"),
            },
            source_policy: SessionDerivationSourcePolicy::ExactGeneration,
            cutoff_sequence: 19,
            destination_working_directory: None,
            destination_name: Some("derived".to_owned()),
            initial_draft: Some("edit this prompt".to_owned()),
            lineage: SessionDerivationLineage {
                producer: "bcode.session-derivation".to_owned(),
                operation_kind: "bcode.session-derivation/fork".to_owned(),
                selected_source_sequence: Some(20),
            },
        }
    }

    #[test]
    fn session_derivation_contract_round_trips_and_validates() {
        let request = derivation_request();
        request.validate().expect("valid derivation request");
        let encoded = serde_json::to_value(&request).expect("serialize derivation request");
        let decoded: SessionDerivationRequest =
            serde_json::from_value(encoded).expect("deserialize derivation request");

        assert_eq!(decoded, request);
    }

    #[test]
    fn session_derivation_contract_rejects_future_versions_and_invalid_bounds() {
        let mut request = derivation_request();
        request.version += 1;
        assert!(matches!(
            request.validate(),
            Err(SessionDerivationRequestError::UnsupportedVersion { .. })
        ));

        let mut request = derivation_request();
        request.cutoff_sequence = request.source.latest_sequence + 1;
        assert!(matches!(
            request.validate(),
            Err(SessionDerivationRequestError::CutoffAfterSnapshot { .. })
        ));

        let mut request = derivation_request();
        request.idempotency_key.clear();
        assert!(matches!(
            request.validate(),
            Err(SessionDerivationRequestError::Empty {
                field: "idempotency key"
            })
        ));

        let mut request = derivation_request();
        request.initial_draft = Some("x".repeat(MAX_SESSION_DERIVATION_DRAFT_BYTES + 1));
        assert!(matches!(
            request.validate(),
            Err(SessionDerivationRequestError::TooLarge {
                field: "initial draft",
                ..
            })
        ));
    }

    #[test]
    fn derivation_progress_and_terminal_outcomes_are_explicit() {
        let snapshot = SessionDerivationOperationSnapshot {
            version: SESSION_DERIVATION_CONTRACT_VERSION,
            operation_id: SessionDerivationOperationId::new(),
            revision: 7,
            progress: SessionDerivationProgress {
                phase: SessionDerivationPhase::Publishing,
                copied_events: 19,
                copied_bytes: 4_096,
                source_cutoff_sequence: 19,
            },
            outcome: Some(SessionDerivationTerminalOutcome::Cancelled),
        };
        let encoded = serde_json::to_value(&snapshot).expect("serialize operation snapshot");
        assert_eq!(encoded["outcome"]["status"], "cancelled");
        assert_eq!(
            serde_json::from_value::<SessionDerivationOperationSnapshot>(encoded)
                .expect("deserialize operation snapshot"),
            snapshot
        );
    }

    #[test]
    fn assistant_live_segment_identity_round_trips() {
        let event = SessionLiveEventKind::AssistantTextDelta {
            turn_id: "turn-1".to_owned(),
            segment_id: "segment-2".to_owned(),
            segment_order: 2,
            text: "answer".to_owned(),
        };
        let encoded = serde_json::to_value(&event).expect("live event should serialize");
        let decoded: SessionLiveEventKind =
            serde_json::from_value(encoded).expect("live event should deserialize");

        assert_eq!(decoded, event);
    }

    #[test]
    fn all_reasoning_activity_events_round_trip_without_provider_payload_fields() {
        let events = [
            ReasoningActivityEvent::Started {
                activity_id: "reasoning-1".to_owned(),
                order: 2,
            },
            ReasoningActivityEvent::PartDelta {
                activity_id: "reasoning-1".to_owned(),
                activity_order: 2,
                part_id: "summary-0".to_owned(),
                kind: ReasoningContentKind::Summary,
                role: ReasoningContentRole::Milestone,
                part_order: 0,
                text: "Planning".to_owned(),
            },
            ReasoningActivityEvent::PartCompleted {
                activity_id: "reasoning-1".to_owned(),
                activity_order: 2,
                part_id: "raw-0".to_owned(),
                kind: ReasoningContentKind::Raw,
                role: ReasoningContentRole::Detail,
                part_order: 1,
                text: "Complete detail".to_owned(),
            },
            ReasoningActivityEvent::OpaqueObserved {
                activity_id: "reasoning-1".to_owned(),
                activity_order: 2,
            },
            ReasoningActivityEvent::Finished {
                activity_id: "reasoning-1".to_owned(),
                activity_order: 2,
                status: ReasoningActivityStatus::Interrupted,
            },
        ];

        for event in events {
            let encoded = serde_json::to_string(&event).expect("reasoning event should encode");
            let decoded = serde_json::from_str::<ReasoningActivityEvent>(&encoded)
                .expect("reasoning event should decode");
            assert_eq!(decoded, event);
            assert_eq!(decoded.activity_id(), "reasoning-1");
            assert_eq!(decoded.activity_order(), 2);
            assert!(!encoded.contains("encrypted_content"));
            assert!(!encoded.contains("provider_state"));
        }
    }

    #[test]
    fn opaque_reasoning_evidence_has_no_provider_payload_metadata() {
        let sentinel = "encrypted-sentinel-do-not-expose";
        let event = ReasoningActivityEvent::OpaqueObserved {
            activity_id: "reasoning-1".to_owned(),
            activity_order: 7,
        };
        let encoded = serde_json::to_string(&event).expect("serialize opaque evidence");
        assert!(encoded.contains(r#""type":"opaque_observed""#));
        assert!(encoded.contains(r#""activity_id":"reasoning-1""#));
        assert!(!encoded.contains(sentinel));
        for forbidden in [
            "encrypted_content",
            "provider_state",
            "payload",
            "length",
            "hash",
            "prefix",
            "secret",
        ] {
            assert!(
                !encoded.contains(forbidden),
                "unexpected field: {forbidden}"
            );
        }
    }

    #[test]
    fn reasoning_activity_event_round_trips_without_opaque_bytes() {
        let event = ReasoningActivityEvent::PartCompleted {
            activity_id: "reasoning-1".to_owned(),
            activity_order: 2,
            part_id: "summary-0".to_owned(),
            kind: ReasoningContentKind::Summary,
            role: ReasoningContentRole::Milestone,
            part_order: 0,
            text: "Planning the change".to_owned(),
        };

        let encoded = serde_json::to_string(&event).expect("reasoning event should encode");
        let decoded = serde_json::from_str::<ReasoningActivityEvent>(&encoded)
            .expect("reasoning event should decode");

        assert_eq!(decoded, event);
        assert_eq!(decoded.activity_id(), "reasoning-1");
        assert_eq!(decoded.activity_order(), 2);
        assert!(!encoded.contains("encrypted_content"));
    }

    #[test]
    fn tool_request_draft_models_round_trip_all_operations() {
        let operations = [
            ToolRequestDraftOperation::Append {
                offset: 4,
                text: "hello".to_owned(),
            },
            ToolRequestDraftOperation::Checkpoint {
                start_offset: 2,
                text: "bounded".to_owned(),
            },
            ToolRequestDraftOperation::Remove {
                reason: ToolRequestDraftTerminalReason::Cancelled,
            },
        ];
        for (index, operation) in operations.into_iter().enumerate() {
            let event = ToolRequestDraftEvent {
                output_position: None,
                turn_id: "turn-1".to_owned(),
                tool_call_id: "call-1".to_owned(),
                tool_name: "filesystem.write".to_owned(),
                producer_plugin_id: Some("bcode.filesystem".to_owned()),
                schema: "bcode.filesystem.request-draft.write".to_owned(),
                schema_version: 1,
                placement: ToolContributionPlacement::Request,
                generation: 1,
                revision: u64::try_from(index + 1).expect("revision"),
                operation,
                argument_bytes: 9,
                truncated: index == 1,
            };
            let encoded = serde_json::to_vec(&event).expect("encode request draft");
            let decoded: ToolRequestDraftEvent =
                serde_json::from_slice(&encoded).expect("decode request draft");
            assert_eq!(decoded, event);

            let live = SessionLiveEvent {
                session_id: SessionId::new(),
                kind: SessionLiveEventKind::ToolRequestDraft { event },
            };
            let encoded = serde_json::to_vec(&live).expect("encode live request draft");
            let decoded: SessionLiveEvent =
                serde_json::from_slice(&encoded).expect("decode live request draft");
            assert_eq!(decoded, live);
        }
    }

    #[test]
    fn legacy_tool_request_draft_defaults_to_request_placement() {
        let decoded: ToolRequestDraftEvent = serde_json::from_value(serde_json::json!({
            "turn_id": "turn-1",
            "tool_call_id": "call-1",
            "tool_name": "third_party.tool",
            "schema": "third-party.draft",
            "schema_version": 1,
            "generation": 1,
            "revision": 1,
            "operation": {"type": "checkpoint", "start_offset": 0, "text": "{}"},
            "argument_bytes": 2,
            "truncated": false
        }))
        .expect("legacy request draft should decode");

        assert_eq!(decoded.placement, ToolContributionPlacement::Request);
    }

    #[test]
    fn tool_request_draft_models_reject_malformed_operations() {
        let malformed = [
            serde_json::json!({
                "turn_id": "turn-1",
                "tool_call_id": "call-1",
                "tool_name": "filesystem.write",
                "schema": "bcode.filesystem.request-draft.write",
                "schema_version": 1,
                "generation": 1,
                "revision": 1,
                "argument_bytes": 0,
                "truncated": false
            }),
            serde_json::json!({
                "turn_id": "turn-1",
                "tool_call_id": "call-1",
                "tool_name": "filesystem.write",
                "schema": "bcode.filesystem.request-draft.write",
                "schema_version": 1,
                "generation": 1,
                "revision": 1,
                "operation": {"type": "append", "offset": "not-a-number", "text": "x"},
                "argument_bytes": 1,
                "truncated": false
            }),
            serde_json::json!({
                "turn_id": "turn-1",
                "tool_call_id": "call-1",
                "tool_name": "filesystem.write",
                "schema": "bcode.filesystem.request-draft.write",
                "schema_version": 1,
                "generation": 1,
                "revision": 1,
                "operation": {"type": "unknown"},
                "argument_bytes": 0,
                "truncated": false
            }),
        ];

        for value in malformed {
            assert!(serde_json::from_value::<ToolRequestDraftEvent>(value).is_err());
        }
    }

    #[test]
    fn session_open_operation_models_round_trip_and_preserve_semantics() {
        let snapshot = SessionOpenOperationSnapshot {
            operation_id: SessionOpenOperationId::new(),
            revision: 7,
            session_id: SessionId::new(),
            source_writer_epoch: Some(3),
            target_writer_epoch: 4,
            progress: SessionMigrationProgress {
                stage: SessionMigrationStage::RebuildingProjections,
                completed_units: Some(16_742),
                total_units: Some(53_652),
                unit: Some(SessionMigrationProgressUnit::Events),
                message: "Rebuilding session indexes".to_owned(),
            },
            outcome: Some(SessionOpenTerminalOutcome::Failed {
                kind: SessionOpenFailureKind::MigrationFailed,
                message: "projection replay failed".to_owned(),
                backup_path: Some(PathBuf::from("/tmp/backup")),
            }),
            backup_path: Some(PathBuf::from("/tmp/backup")),
        };

        let encoded = serde_json::to_vec(&snapshot).expect("snapshot should encode");
        let decoded: SessionOpenOperationSnapshot =
            serde_json::from_slice(&encoded).expect("snapshot should decode");

        assert_eq!(decoded, snapshot);
        assert!(
            SessionMigrationStage::WaitingForOwnership
                < SessionMigrationStage::RebuildingProjections
        );
        assert!(SessionMigrationStage::RebuildingProjections < SessionMigrationStage::Complete);
        assert_eq!(
            snapshot.progress.unit,
            Some(SessionMigrationProgressUnit::Events)
        );
        assert!(
            snapshot.progress.completed_units.expect("completed")
                <= snapshot.progress.total_units.expect("total")
        );
    }

    #[test]
    fn turn_receipt_derives_the_existing_model_work_identity() {
        let session_id = SessionId::from_str("00000000-0000-0000-0000-000000000001")
            .expect("session id should parse");
        let receipt = TurnReceipt::from_accepted_event(session_id, 42);

        assert_eq!(receipt.turn_id, TurnId::from_accepted_event(session_id, 42));
        assert_eq!(receipt.turn_id.to_string(), format!("{session_id}-42"));
        assert_eq!(
            receipt.work_id,
            WorkId::new(format!("model_{session_id}-42"))
        );
        assert_eq!(receipt.accepted_event_sequence, 42);
    }

    #[test]
    fn interaction_route_requires_supported_execution_contract() {
        let mut admission = TurnAdmissionMetadata::default();
        admission.execution.interaction_route = Some(ExecutionInteractionRoute {
            version: 1,
            destination_session_id: SessionId::new(),
        });
        admission.validate().unwrap();
        let restored: TurnAdmissionMetadata =
            serde_json::from_value(serde_json::to_value(&admission).unwrap()).unwrap();
        assert_eq!(restored, admission);
        admission.execution.schema_version = 6;
        assert!(admission.validate().is_err());
        admission.execution.schema_version = TURN_EXECUTION_OPTIONS_SCHEMA_VERSION;
        admission
            .execution
            .interaction_route
            .as_mut()
            .unwrap()
            .version = 2;
        assert!(admission.validate().is_err());
    }

    #[test]
    fn pre_approved_tools_are_exact_bounded_and_ignorable() {
        let mut admission = TurnAdmissionMetadata::default();
        admission.execution.pre_approved_tools =
            vec!["shell.run".to_owned(), "filesystem.write".to_owned()];
        admission.validate().unwrap();
        let encoded = serde_json::to_value(&admission).unwrap();
        let restored: TurnAdmissionMetadata = serde_json::from_value(encoded.clone()).unwrap();
        assert_eq!(
            restored, admission,
            "a resumed turn keeps exactly its pre-approvals"
        );
        assert_eq!(
            encoded["execution"]["schema_version"],
            serde_json::json!(TURN_EXECUTION_OPTIONS_SCHEMA_VERSION),
            "no new execution-options version is required"
        );

        // Options written before the field existed decode with none.
        let legacy: TurnExecutionOptions =
            serde_json::from_value(serde_json::json!({"schema_version": 7})).unwrap();
        assert_eq!(legacy.pre_approved_tools, Vec::<String>::new());
        let empty = serde_json::to_value(TurnExecutionOptions::default()).unwrap();
        assert!(empty.get("pre_approved_tools").is_none());

        for invalid in [
            vec![String::new()],
            vec!["shell.*".to_owned()],
            vec!["*".to_owned()],
            vec!["shell run".to_owned()],
            vec!["shell.run".to_owned(), "shell.run".to_owned()],
            vec!["x".repeat(MAX_TURN_TOOL_NAME_BYTES + 1)],
            (0..=MAX_TURN_TOOL_ALLOWLIST_ENTRIES)
                .map(|index| format!("tool.{index}"))
                .collect(),
        ] {
            admission.execution.pre_approved_tools = invalid;
            assert_eq!(
                admission.validate(),
                Err(TurnAdmissionMetadataError::InvalidPreApprovedTools)
            );
        }
    }

    #[test]
    fn user_question_policy_round_trips_and_rejects_old_execution_versions() {
        let mut metadata = TurnAdmissionMetadata::default();
        assert!(metadata.execution.allow_user_questions);
        metadata.execution.allow_user_questions = false;
        let decoded: TurnAdmissionMetadata =
            serde_json::from_value(serde_json::to_value(&metadata).unwrap()).unwrap();
        assert_eq!(decoded, metadata);
        decoded.validate().unwrap();
        metadata.execution.schema_version = 5;
        assert!(metadata.validate().is_err());
        let legacy: TurnExecutionOptions =
            serde_json::from_value(serde_json::json!({"schema_version":5})).unwrap();
        assert!(legacy.allow_user_questions);
    }

    #[test]
    fn turn_tool_policy_serializes_all_generic_modes() {
        for policy in [
            TurnToolPolicy::Enabled,
            TurnToolPolicy::ReadOnly,
            TurnToolPolicy::Disabled,
        ] {
            let encoded = serde_json::to_string(&policy).expect("policy should encode");
            let decoded: TurnToolPolicy =
                serde_json::from_str(&encoded).expect("policy should decode");
            assert_eq!(decoded, policy);
        }
    }

    #[test]
    fn turn_admission_metadata_defaults_to_tools_enabled() {
        let metadata = TurnAdmissionMetadata::default();

        assert_eq!(metadata.origin, None);
        assert_eq!(metadata.priority, TurnPriority::Interactive);
        assert_eq!(metadata.idempotency_key, None);
        assert_eq!(metadata.execution.tools, TurnToolPolicy::Enabled);
        assert_eq!(
            metadata.execution.permission_mode,
            TurnPermissionMode::Enforce
        );
        assert_eq!(
            metadata.execution.schema_version,
            TURN_EXECUTION_OPTIONS_SCHEMA_VERSION
        );
        assert_eq!(metadata.execution.agent_profile, None);
        assert_eq!(metadata.execution.correlation, None);
        assert_eq!(metadata.execution.tool_allowlist, None);
        assert_eq!(metadata.execution.provider_plugin_id, None);
        assert_eq!(metadata.execution.model_id, None);
        assert_eq!(metadata.execution.structured_output, None);
        assert_eq!(metadata.validate(), Ok(()));
    }

    #[test]
    fn turn_permission_mode_is_versioned_and_defaults_to_enforcement() {
        let historical: TurnExecutionOptions = serde_json::from_value(serde_json::json!({
            "schema_version": 3,
            "tools": "enabled"
        }))
        .expect("historical options should decode");
        assert_eq!(historical.permission_mode, TurnPermissionMode::Enforce);
        assert_eq!(
            TurnAdmissionMetadata {
                execution: historical,
                ..TurnAdmissionMetadata::default()
            }
            .validate(),
            Ok(())
        );

        let invalid_historical_bypass = TurnAdmissionMetadata {
            execution: TurnExecutionOptions {
                schema_version: 3,
                permission_mode: TurnPermissionMode::Bypass,
                ..TurnExecutionOptions::default()
            },
            ..TurnAdmissionMetadata::default()
        };
        assert_eq!(
            invalid_historical_bypass.validate(),
            Err(TurnAdmissionMetadataError::UnsupportedExecutionOptionsVersion)
        );

        let current = TurnAdmissionMetadata {
            execution: TurnExecutionOptions {
                permission_mode: TurnPermissionMode::Bypass,
                ..TurnExecutionOptions::default()
            },
            ..TurnAdmissionMetadata::default()
        };
        assert_eq!(current.validate(), Ok(()));
        let decoded: TurnAdmissionMetadata = serde_json::from_str(
            &serde_json::to_string(&current).expect("current metadata should encode"),
        )
        .expect("current metadata should decode");
        assert_eq!(decoded, current);
    }

    #[test]
    fn historical_model_feature_fidelity_defaults_execution_to_direct() {
        let fidelity: ModelFeatureFidelity = serde_json::from_value(serde_json::json!({
            "version": 1,
            "family": "structured_output",
            "feature": "strict_json_schema",
            "mechanism": "adapter_mediated",
            "fidelity": "reduced"
        }))
        .expect("historical fidelity record should decode");

        assert_eq!(fidelity.execution, "direct");
    }

    #[test]
    fn turn_execution_overrides_round_trip_and_validate() {
        let metadata = TurnAdmissionMetadata {
            execution: TurnExecutionOptions {
                tools: TurnToolPolicy::ReadOnly,
                correlation: Some(TurnExecutionCorrelation {
                    execution_id: "run-1".to_string(),
                    unit_id: "review".to_string(),
                    attempt: 1,
                }),
                agent_profile: Some("review".to_string()),
                tool_allowlist: Some(vec!["filesystem.read".to_string(), "git.diff".to_string()]),
                provider_plugin_id: Some("bcode.fake-provider".to_string()),
                model_id: Some("fake-structured".to_string()),
                reasoning: Some(Box::new(TurnReasoningOptions {
                    effort: Some("high".to_string()),
                    summary: Some("detailed".to_string()),
                })),
                structured_output: Some(TurnStructuredOutputRequest {
                    name: "review_result".to_string(),
                    schema: serde_json::json!({
                        "type": "object",
                        "properties": {"approved": {"type": "boolean"}},
                        "required": ["approved"]
                    }),
                    strict: true,
                    max_corrections: 0,
                }),
                ..TurnExecutionOptions::default()
            },
            ..TurnAdmissionMetadata::default()
        };

        assert_eq!(metadata.validate(), Ok(()));
        let encoded = serde_json::to_string(&metadata).expect("metadata should encode");
        let decoded: TurnAdmissionMetadata =
            serde_json::from_str(&encoded).expect("metadata should decode");
        assert_eq!(decoded, metadata);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn turn_execution_overrides_reject_empty_and_duplicate_values() {
        let empty_profile = TurnAdmissionMetadata {
            execution: TurnExecutionOptions {
                agent_profile: Some(String::new()),
                ..TurnExecutionOptions::default()
            },
            ..TurnAdmissionMetadata::default()
        };
        assert_eq!(
            empty_profile.validate(),
            Err(TurnAdmissionMetadataError::EmptyAgentProfile)
        );

        let empty_effort = TurnAdmissionMetadata {
            execution: TurnExecutionOptions {
                reasoning: Some(Box::new(TurnReasoningOptions {
                    effort: Some(String::new()),
                    summary: None,
                })),
                ..TurnExecutionOptions::default()
            },
            ..TurnAdmissionMetadata::default()
        };
        assert_eq!(
            empty_effort.validate(),
            Err(TurnAdmissionMetadataError::EmptyReasoningEffort)
        );

        let duplicate_tool = TurnAdmissionMetadata {
            execution: TurnExecutionOptions {
                tool_allowlist: Some(vec!["git.diff".to_string(), "git.diff".to_string()]),
                ..TurnExecutionOptions::default()
            },
            ..TurnAdmissionMetadata::default()
        };
        assert_eq!(
            duplicate_tool.validate(),
            Err(TurnAdmissionMetadataError::DuplicateAllowedTool)
        );

        let invalid_correlation = TurnAdmissionMetadata {
            execution: TurnExecutionOptions {
                correlation: Some(TurnExecutionCorrelation {
                    execution_id: "run-1".to_string(),
                    unit_id: "review".to_string(),
                    attempt: 0,
                }),
                ..TurnExecutionOptions::default()
            },
            ..TurnAdmissionMetadata::default()
        };
        assert_eq!(
            invalid_correlation.validate(),
            Err(TurnAdmissionMetadataError::InvalidExecutionAttempt)
        );

        let unsupported_version = TurnAdmissionMetadata {
            execution: TurnExecutionOptions {
                schema_version: TURN_EXECUTION_OPTIONS_SCHEMA_VERSION + 1,
                ..TurnExecutionOptions::default()
            },
            ..TurnAdmissionMetadata::default()
        };
        assert_eq!(
            unsupported_version.validate(),
            Err(TurnAdmissionMetadataError::UnsupportedExecutionOptionsVersion)
        );

        let legacy_version = TurnAdmissionMetadata {
            execution: TurnExecutionOptions {
                schema_version: MIN_TURN_EXECUTION_OPTIONS_SCHEMA_VERSION,
                ..TurnExecutionOptions::default()
            },
            ..TurnAdmissionMetadata::default()
        };
        assert_eq!(legacy_version.validate(), Ok(()));

        let legacy_reasoning = TurnAdmissionMetadata {
            execution: TurnExecutionOptions {
                schema_version: MIN_TURN_EXECUTION_OPTIONS_SCHEMA_VERSION,
                reasoning: Some(Box::new(TurnReasoningOptions {
                    effort: Some("high".to_owned()),
                    summary: None,
                })),
                ..TurnExecutionOptions::default()
            },
            ..TurnAdmissionMetadata::default()
        };
        assert_eq!(
            legacy_reasoning.validate(),
            Err(TurnAdmissionMetadataError::UnsupportedExecutionOptionsVersion)
        );

        let invalid_name = TurnAdmissionMetadata {
            execution: TurnExecutionOptions {
                structured_output: Some(TurnStructuredOutputRequest {
                    name: "crate::Result".to_string(),
                    schema: serde_json::json!({"type": "object"}),
                    strict: false,
                    max_corrections: 0,
                }),
                ..TurnExecutionOptions::default()
            },
            ..TurnAdmissionMetadata::default()
        };
        assert_eq!(
            invalid_name.validate(),
            Err(TurnAdmissionMetadataError::InvalidStructuredOutputName)
        );

        let invalid_schema = TurnAdmissionMetadata {
            execution: TurnExecutionOptions {
                structured_output: Some(TurnStructuredOutputRequest {
                    name: "result".to_string(),
                    schema: serde_json::Value::Bool(true),
                    strict: false,
                    max_corrections: 0,
                }),
                ..TurnExecutionOptions::default()
            },
            ..TurnAdmissionMetadata::default()
        };
        assert_eq!(
            invalid_schema.validate(),
            Err(TurnAdmissionMetadataError::InvalidStructuredOutputSchema)
        );
    }

    #[test]
    fn structured_output_names_are_provider_portable_and_bounded() {
        assert!(is_valid_structured_output_name("loop_iteration-v1"));
        assert!(!is_valid_structured_output_name("crate::Result"));
        assert_eq!(
            structured_output_name("bcode_loop_plugin::LoopIteration"),
            "bcode_loop_plugin__LoopIteration"
        );
        assert_eq!(structured_output_name("::"), "__");
        assert_eq!(structured_output_name(""), "structured_output");
        let first = structured_output_name(&format!("{}a", "x".repeat(100)));
        let second = structured_output_name(&format!("{}b", "x".repeat(100)));
        assert!(first.len() <= 64);
        assert!(is_valid_structured_output_name(&first));
        assert_ne!(first, second);
    }

    #[test]
    fn idempotency_requires_bounded_nonempty_producer_and_key() {
        let metadata = TurnAdmissionMetadata {
            origin: Some(TurnOrigin {
                producer: "test.producer".to_string(),
                correlation_id: None,
                display_label: None,
            }),
            idempotency_key: Some("operation-1".to_string()),
            ..TurnAdmissionMetadata::default()
        };
        assert_eq!(
            metadata.idempotency_identity(),
            Some(("test.producer", "operation-1"))
        );
        assert_eq!(metadata.validate(), Ok(()));

        let missing_producer = TurnAdmissionMetadata {
            idempotency_key: Some("operation-1".to_string()),
            ..TurnAdmissionMetadata::default()
        };
        assert_eq!(
            missing_producer.validate(),
            Err(TurnAdmissionMetadataError::MissingIdempotencyProducer)
        );
    }

    #[test]
    fn work_id_remains_a_transparent_serialized_identifier() {
        let work_id = WorkId::new("work-1");

        assert_eq!(
            serde_json::to_string(&work_id).expect("work id should serialize"),
            r#""work-1""#
        );
        assert_eq!(
            serde_json::from_str::<WorkId>(r#""work-1""#).expect("work id should deserialize"),
            work_id
        );
    }

    fn invocation(request_id: &str, context_epoch: u64) -> ModelRequestIdentity {
        ModelRequestIdentity {
            provider_plugin_id: "provider".to_string(),
            requested_model_id: Some("alias".to_string()),
            effective_model_id: "model".to_string(),
            request_id: request_id.to_string(),
            model_turn_id: "turn".to_string(),
            round: 0,
            request_fingerprint: format!("fingerprint-{request_id}"),
            effective_auth_profile: Some("openai-2".to_string()),
            context_format_version: None,
            compatibility_key: None,
            context_epoch,
        }
    }

    const fn estimate(tokens: u64, algorithm_version: u16) -> LocalContextEstimate {
        LocalContextEstimate {
            tokens,
            algorithm_version,
        }
    }

    #[test]
    fn terminal_projection_is_absorbing_for_late_lifecycle_and_result_events() {
        let session_id = SessionId::new();
        let lifecycle = |sequence, stage| SessionEvent {
            schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence,
            timestamp_ms: sequence.saturating_mul(100),
            session_id,
            provenance: None,
            kind: SessionEventKind::ToolInvocationLifecycle {
                event: ToolInvocationLifecycleEvent {
                    invocation_id: "call-1".to_owned(),
                    sequence,
                    stage,
                    message: None,
                    metadata: serde_json::Value::Null,
                },
            },
        };
        let mut projections = BTreeMap::new();
        apply_tool_invocation_projection_event(
            &mut projections,
            &lifecycle(1, ToolInvocationLifecycleStage::Started),
        );
        apply_tool_invocation_projection_event(
            &mut projections,
            &lifecycle(2, ToolInvocationLifecycleStage::Cancelled),
        );
        apply_tool_invocation_projection_event(
            &mut projections,
            &lifecycle(3, ToolInvocationLifecycleStage::Progress),
        );
        apply_tool_invocation_projection_event(
            &mut projections,
            &SessionEvent {
                schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
                sequence: 4,
                timestamp_ms: 400,
                session_id,
                provenance: None,
                kind: SessionEventKind::ToolInvocationResultRecorded {
                    record: ToolInvocationResultRecord {
                        invocation_id: "call-1".to_owned(),
                        model_output: "late".to_owned(),
                        is_error: false,
                        presentation: None,
                        result: Some(ToolInvocationResult::Text {
                            text: "late".to_owned(),
                        }),
                        content: Vec::new(),
                    },
                },
            },
        );

        let projection = &projections["call-1"];
        assert_eq!(projection.status, ToolInvocationProjectionStatus::Cancelled);
        assert_eq!(projection.finished_at_ms, Some(200));
        assert_eq!(projection.result_text.as_deref(), Some("late"));
    }

    #[test]
    fn checked_terminal_result_enrichment_rejects_atomically_and_matches_ordinary() {
        let limits = retention::ObservationRetentionLimits {
            scalar_capacity_bytes: 64 * 1024,
            collection_entries: 4096,
            value_nodes: 4096,
            depth: 64,
            copies: 4,
        };
        let session_id = SessionId::new();
        let cancelled = SessionEvent {
            schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: 1,
            timestamp_ms: 100,
            session_id,
            provenance: None,
            kind: SessionEventKind::ToolInvocationLifecycle {
                event: ToolInvocationLifecycleEvent {
                    invocation_id: "call".to_owned(),
                    sequence: 1,
                    stage: ToolInvocationLifecycleStage::Cancelled,
                    message: None,
                    metadata: serde_json::Value::Null,
                },
            },
        };
        let result = SessionEvent {
            sequence: 2,
            timestamp_ms: 200,
            kind: SessionEventKind::ToolInvocationResultRecorded {
                record: ToolInvocationResultRecord {
                    invocation_id: "call".to_owned(),
                    model_output: "late result".to_owned(),
                    is_error: false,
                    presentation: None,
                    result: Some(ToolInvocationResult::Text {
                        text: "late result".to_owned(),
                    }),
                    content: Vec::new(),
                },
            },
            ..cancelled.clone()
        };
        let mut checked = BTreeMap::new();
        let mut ledger = inspect_tool_projection_map(&checked, &limits).unwrap();
        apply_tool_invocation_projection_event_bounded(
            &mut checked,
            &cancelled,
            &mut ledger,
            &limits,
        )
        .unwrap();
        let before = checked.clone();
        let original = ledger;
        let denied = retention::ObservationRetentionLimits {
            scalar_capacity_bytes: original.scalar_capacity_bytes,
            ..limits
        };
        assert!(
            apply_tool_invocation_projection_event_bounded(
                &mut checked,
                &result,
                &mut ledger,
                &denied,
            )
            .is_err()
        );
        assert_eq!(checked, before);
        assert_eq!(ledger, original);
        let mut ordinary = before;
        apply_tool_invocation_projection_event(&mut ordinary, &result);
        apply_tool_invocation_projection_event_bounded(&mut checked, &result, &mut ledger, &limits)
            .unwrap();
        assert_eq!(checked, ordinary);
        assert_eq!(
            ledger,
            inspect_tool_projection_map(&checked, &limits).unwrap()
        );
        let accepted = checked.clone();
        apply_tool_invocation_projection_event_bounded(&mut checked, &result, &mut ledger, &limits)
            .unwrap();
        assert_eq!(checked, accepted);
    }

    #[test]
    fn terminal_lifecycle_prefers_authoritative_duration_metadata() {
        let session_id = SessionId::new();
        let event = |sequence, timestamp_ms, stage, metadata| SessionEvent {
            schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence,
            timestamp_ms,
            session_id,
            provenance: None,
            kind: SessionEventKind::ToolInvocationLifecycle {
                event: ToolInvocationLifecycleEvent {
                    invocation_id: "call-1".to_owned(),
                    sequence,
                    stage,
                    message: None,
                    metadata,
                },
            },
        };
        let projections = build_tool_invocation_projections(&[
            event(
                1,
                1_000,
                ToolInvocationLifecycleStage::Started,
                serde_json::Value::Null,
            ),
            event(
                2,
                9_000,
                ToolInvocationLifecycleStage::Completed,
                serde_json::json!({"duration_ms": 2500}),
            ),
        ]);

        assert_eq!(projections[0].finished_at_ms, Some(9_000));
        assert_eq!(projections[0].duration_ms, Some(2_500));
    }

    #[test]
    fn tool_invocation_projection_preserves_waiting_state() {
        let session_id = SessionId::new();
        let event = |sequence, stage| SessionEvent {
            schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence,
            timestamp_ms: sequence.saturating_mul(100),
            session_id,
            provenance: None,
            kind: SessionEventKind::ToolInvocationLifecycle {
                event: ToolInvocationLifecycleEvent {
                    invocation_id: "call-1".to_owned(),
                    sequence,
                    stage,
                    message: None,
                    metadata: serde_json::Value::Null,
                },
            },
        };
        let projections = build_tool_invocation_projections(&[
            event(1, ToolInvocationLifecycleStage::Started),
            event(2, ToolInvocationLifecycleStage::Waiting),
        ]);

        assert_eq!(projections.len(), 1);
        assert_eq!(
            projections[0].status,
            ToolInvocationProjectionStatus::Waiting
        );
        assert_eq!(projections[0].started_at_ms, Some(100));
        assert_eq!(projections[0].finished_at_ms, None);
    }

    #[test]
    fn session_usage_validation_rejects_incomplete_identity_and_invalid_cost_arithmetic() {
        let incomplete = SessionTokenUsage {
            request_id: Some("request-1".to_string()),
            ..SessionTokenUsage::default()
        };
        assert!(incomplete.validate().is_err());

        let overflow = SessionTokenUsage {
            request_id: Some("request-1".to_string()),
            observation_id: Some("request-1:usage".to_string()),
            terminal: true,
            cost: Some(SessionCostEstimate::Estimated {
                currency: "USD".to_string(),
                total_micros: u64::MAX,
                components: vec![
                    SessionCostComponent {
                        bucket: "input".to_string(),
                        modality: None,
                        tokens: 1,
                        price_micros: 1,
                        cost_micros: u64::MAX,
                    },
                    SessionCostComponent {
                        bucket: "output".to_string(),
                        modality: None,
                        tokens: 1,
                        price_micros: 1,
                        cost_micros: 1,
                    },
                ],
                source: "fixture".to_string(),
                revision: None,
            }),
            ..SessionTokenUsage::default()
        };
        assert!(overflow.validate().is_err());
    }

    #[test]
    fn session_usage_serializes_only_typed_cost_outcome() {
        let usage = SessionTokenUsage {
            request_id: Some("request-1".to_string()),
            observation_id: Some("request-1:usage".to_string()),
            cost: Some(SessionCostEstimate::Estimated {
                currency: "USD".to_string(),
                total_micros: 15,
                components: vec![SessionCostComponent {
                    bucket: "input".to_string(),
                    modality: None,
                    tokens: 5,
                    price_micros: 3_000_000,
                    cost_micros: 15,
                }],
                source: "bundled_catalog".to_string(),
                revision: Some("revision-1".to_string()),
            }),
            ..SessionTokenUsage::default()
        };

        let value = serde_json::to_value(&usage).expect("usage serializes");
        assert!(value.get("estimated_cost_micros").is_none());
        assert_eq!(value["cost"]["status"], "estimated");
        assert_eq!(value["cost"]["components"][0]["price_micros"], 3_000_000);
    }

    #[test]
    fn context_estimate_calibrates_from_compatible_anchor() {
        let projected = RequestContextOccupancy::project_estimate(
            None,
            invocation("one", 3),
            1,
            estimate(42, 1),
        );
        let current = RequestContextOccupancy::reconcile(None, 3, 4, projected.clone())
            .expect("estimate should establish occupancy");
        let exact = RequestContextObservation {
            context_tokens: RequestContextTokenCount::ProviderExact(40),
            ..projected
        };
        let confirmed = RequestContextOccupancy::reconcile(Some(&current), 3, 5, exact)
            .expect("same request should confirm occupancy");
        let next = RequestContextOccupancy::project_estimate(
            Some(&confirmed),
            invocation("two", 3),
            2,
            estimate(52, 1),
        );

        assert_eq!(confirmed.observation.context_tokens.tokens(), 40);
        assert_eq!(next.context_tokens.tokens(), 50);
    }

    #[test]
    fn exact_context_observation_requires_matching_request_surface_and_epoch() {
        let projected = RequestContextOccupancy::project_estimate(
            None,
            invocation("request", 3),
            7,
            estimate(80, 1),
        );
        let current = RequestContextOccupancy::reconcile(None, 3, 8, projected.clone())
            .expect("estimate should establish occupancy");
        let exact = RequestContextObservation {
            context_tokens: RequestContextTokenCount::ProviderExact(75),
            ..projected
        };

        for mutate in [
            |request: &mut ModelRequestIdentity| request.provider_plugin_id = "other".to_string(),
            |request: &mut ModelRequestIdentity| request.effective_model_id = "other".to_string(),
            |request: &mut ModelRequestIdentity| {
                request.effective_auth_profile = Some("other".to_string());
            },
            |request: &mut ModelRequestIdentity| {
                request.request_fingerprint = "other".to_string();
            },
            |request: &mut ModelRequestIdentity| request.context_epoch = 4,
        ] {
            let mut mismatched = exact.clone();
            mutate(&mut mismatched.request);
            assert_eq!(
                RequestContextOccupancy::reconcile(Some(&current), 3, 9, mismatched),
                Some(current.clone())
            );
        }

        let accepted = RequestContextOccupancy::reconcile(Some(&current), 3, 9, exact)
            .expect("matching exact observation should be accepted");
        assert_eq!(
            accepted.observation.context_tokens,
            RequestContextTokenCount::ProviderExact(75)
        );
    }

    #[test]
    fn compaction_epoch_invalidates_prior_exact_context_anchor() {
        let projected = RequestContextOccupancy::project_estimate(
            None,
            invocation("request", 3),
            7,
            estimate(80, 1),
        );
        let current = RequestContextOccupancy::reconcile(None, 3, 8, projected.clone())
            .expect("estimate should establish occupancy");
        let exact = RequestContextObservation {
            context_tokens: RequestContextTokenCount::ProviderExact(75),
            ..projected
        };

        assert_eq!(
            RequestContextOccupancy::reconcile(Some(&current), 4, 9, exact),
            Some(current)
        );
    }

    #[test]
    fn estimator_version_change_disables_calibration() {
        let anchor = RequestContextOccupancy {
            context_epoch: 3,
            observation_sequence: 5,
            observation: RequestContextObservation {
                request: invocation("one", 3),
                context_through_sequence: 1,
                context_tokens: RequestContextTokenCount::ProviderExact(100),
                local_estimate: estimate(120, 1),
            },
        };
        let projected = RequestContextOccupancy::project_estimate(
            Some(&anchor),
            invocation("two", 3),
            2,
            estimate(90, 2),
        );

        assert_eq!(projected.context_tokens.tokens(), 90);
    }

    #[test]
    fn context_estimate_supports_negative_delta() {
        let anchor = RequestContextOccupancy {
            context_epoch: 3,
            observation_sequence: 5,
            observation: RequestContextObservation {
                request: invocation("one", 3),
                context_through_sequence: 1,
                context_tokens: RequestContextTokenCount::ProviderExact(100),
                local_estimate: estimate(120, 1),
            },
        };
        let projected = RequestContextOccupancy::project_estimate(
            Some(&anchor),
            invocation("two", 3),
            2,
            estimate(90, 1),
        );

        assert_eq!(projected.context_tokens.tokens(), 70);
    }

    #[test]
    fn cost_contract_rejects_unknown_future_variants_and_reasons() {
        let future_estimate = serde_json::json!({
            "status": "future_estimate",
            "currency": "USD",
            "total_micros": 1
        });
        assert!(serde_json::from_value::<SessionCostEstimate>(future_estimate).is_err());

        let future_reason = serde_json::json!({
            "status": "unavailable",
            "reason": "future_reason"
        });
        assert!(serde_json::from_value::<SessionCostEstimate>(future_reason).is_err());
    }

    #[test]
    fn execution_session_provenance_rejects_unknown_future_versions() {
        let parent_session_id = SessionId::new();
        let encoded = serde_json::json!({
            "version": EXECUTION_SESSION_PROVENANCE_VERSION + 1,
            "owner": "workflow",
            "run_id": "run-1",
            "node_id": "review",
            "activation_id": "activation-1",
            "attempt": 1,
            "parent_session_id": parent_session_id,
            "context_mode": "fresh_isolated",
            "workspace_snapshot": "snapshot-1"
        });
        let provenance: ExecutionSessionProvenance =
            serde_json::from_value(encoded).expect("portable future provenance");
        assert_eq!(provenance.version, EXECUTION_SESSION_PROVENANCE_VERSION + 1);
    }

    #[test]
    fn historical_references_require_v8_and_reject_unknown_content_fields() {
        let mut admission = TurnAdmissionMetadata::default();
        admission
            .execution
            .historical_context
            .push(HistoricalContextReference {
                session_id: SessionId::new(),
                sequence: 1,
            });
        assert!(admission.validate().is_ok());
        admission.execution.schema_version = 7;
        assert_eq!(
            admission.validate(),
            Err(TurnAdmissionMetadataError::UnsupportedExecutionOptionsVersion)
        );
        admission.execution.historical_context.clear();
        assert!(admission.validate().is_ok());
        let old: TurnExecutionOptions =
            serde_json::from_value(serde_json::json!({"schema_version":7})).unwrap();
        assert_eq!(
            old.historical_context,
            [] as [HistoricalContextReference; 0]
        );
        assert!(serde_json::from_value::<HistoricalContextReference>(serde_json::json!({"session_id": SessionId::new(), "sequence":1, "snippet":"untrusted injected answer"})).is_err());
    }

    #[test]
    fn semantic_tool_result_json_decodes_current_shapes() {
        for (payload, expected) in semantic_tool_result_fixtures() {
            let decoded: ToolInvocationResult =
                serde_json::from_str(payload).expect("semantic result should decode");

            assert_eq!(decoded, expected);
        }
    }

    fn semantic_tool_result_fixtures() -> Vec<(&'static str, ToolInvocationResult)> {
        vec![
            (
                r#"{"type":"text","text":"plain text"}"#,
                ToolInvocationResult::Text {
                    text: "plain text".to_string(),
                },
            ),
            (
                r#"{"type":"json","value":"{\"ok\":true}"}"#,
                ToolInvocationResult::Json {
                    value: r#"{"ok":true}"#.to_string(),
                },
            ),
            (
                r#"{"type":"artifact","artifact":{"artifact_id":"artifact-1","producer_plugin_id":"bcode.test","schema":"bcode.test.artifact","schema_version":1,"tool_call_id":"call-1","title":"Test artifact","metadata":{"ok":true},"refs":[{"key":"data","content_type":"application/json","byte_len":11}]}}"#,
                ToolInvocationResult::Artifact {
                    artifact: Box::new(ToolArtifact {
                        artifact_id: "artifact-1".to_string(),
                        producer_plugin_id: "bcode.test".to_string(),
                        schema: "bcode.test.artifact".to_string(),
                        schema_version: 1,
                        tool_call_id: Some("call-1".to_string()),
                        title: Some("Test artifact".to_string()),
                        metadata: serde_json::json!({"ok": true}),
                        refs: vec![ToolArtifactRef {
                            key: "data".to_string(),
                            content_type: Some("application/json".to_string()),
                            storage_uri: None,
                            byte_len: Some(11),
                            metadata: None,
                        }],
                    }),
                },
            ),
        ]
    }

    #[test]
    fn provider_error_record_preserves_category_with_empty_oversized_and_sensitive_fields() {
        let empty_code = ProviderErrorRecord::new("rate_limit", "", "try again later", true);
        assert_eq!(empty_code.category, "rate_limit");
        assert_eq!(empty_code.code, "rate_limit");
        let encoded = empty_code.encode().expect("empty code must still encode");
        assert_eq!(
            ProviderErrorRecord::parse(PROVIDER_ERROR_EVENT_TYPE, &encoded).unwrap(),
            empty_code
        );

        let oversized_code = ProviderErrorRecord::new("auth", "x".repeat(200), "denied", false);
        assert_eq!(oversized_code.code, "auth");
        assert!(oversized_code.encode().is_ok());

        for sensitive in [
            "Bearer secret-token",
            "api_key=sk-live-secret",
            "sk-live-secret-1234567890",
            "AKIA1234567890ABCDEF",
            "bad\ncode",
        ] {
            let record = ProviderErrorRecord::new("auth", sensitive, "denied", false);
            assert_eq!(
                record.code, "auth",
                "sensitive or malformed code `{sensitive}` must fall back to category"
            );
            let encoded = record.encode().expect("encode");
            assert!(!encoded.contains("secret-token"));
            assert!(!encoded.contains("sk-live-secret"));
            assert!(!encoded.contains("AKIA1234567890ABCDEF"));
        }

        // Escape-heavy oversized message still fits within MAX_PROVIDER_ERROR_DETAIL_BYTES.
        let escape_heavy =
            ProviderErrorRecord::new("rate_limit", "http_429", "\"".repeat(3000), true);
        let encoded = escape_heavy
            .encode()
            .expect("escape-heavy message must fit budget");
        assert!(encoded.len() <= MAX_PROVIDER_ERROR_DETAIL_BYTES);
        let parsed = ProviderErrorRecord::parse(PROVIDER_ERROR_EVENT_TYPE, &encoded).unwrap();
        assert_eq!(parsed.category, "rate_limit");
        assert_eq!(parsed.code, "http_429");

        // Bare credential tokens in `message` (including separator-joined prefixes) are redacted.
        let bare_msg = ProviderErrorRecord::new(
            "auth",
            "credential-sk-code-canary-12345",
            "Rejected credential-sk-msg-canary-12345 and pk-msg-canary-9999.",
            false,
        );
        assert_eq!(bare_msg.code, "auth");
        assert!(!bare_msg.message.contains("sk-msg-canary-12345"));
        assert!(!bare_msg.message.contains("pk-msg-canary-9999"));
        assert_eq!(
            bare_msg.message,
            "Rejected credential-[REDACTED] and [REDACTED]."
        );
    }
}
