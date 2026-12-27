#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Backend-neutral contracts for session-search provider plugins.
//!
//! These types describe session-domain search semantics, provider capabilities, coverage, and
//! derived-record ingestion without exposing a backend query language, schema, score type, or
//! pagination token. Providers never receive canonical storage paths or raw session event payloads.

pub mod application;
pub mod continuation;
pub mod projection;
pub mod wire;

/// The session-search provider contract generated from `bpdl/session-search.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/session_search.rs"));
}

/// Interface identity, operations, endpoints and wire types of `session-search/v1`, which
/// every session-search provider serves. The domain types below convert to and from these at
/// the boundary ([`wire`]).
pub use bpdl::session_search as contract;

use bcode_session_models::{SessionId, SessionInspectionCategory};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// Maximum providers invoked for one federated search; further ones are reported as failures.
pub const MAX_FEDERATED_PROVIDERS: usize = 8;
/// Maximum providers included in one complete historical-backfill operation.
pub const MAX_COMPLETE_BACKFILL_PROVIDERS: usize = 64;
/// Maximum bounded convergence passes for one complete historical-backfill operation.
pub const MAX_COMPLETE_BACKFILL_CONVERGENCE_PASSES: usize = 8;
/// Maximum canonical sessions selected by one explicit backfill request.
pub const MAX_BACKFILL_SESSIONS: usize = 256;
/// Maximum bounded ingestion batches processed per session in one backfill request.
pub const MAX_BACKFILL_BATCHES_PER_SESSION: usize = 1_024;
/// Maximum wall-clock deadline accepted for one bounded backfill request.
pub const MAX_BACKFILL_DEADLINE_MS: u64 = 300_000;

/// Current terminal-text normalization algorithm version.
pub const CURRENT_NORMALIZATION_VERSION: u16 = 1;
/// Current allowlisted search projection policy version.
pub const CURRENT_SEARCH_POLICY_VERSION: u16 = 1;
/// Default maximum normalized text bytes in one projected record. One canonical event may produce
/// several records.
pub const DEFAULT_MAX_TEXT_BYTES_PER_RECORD: usize = 64 * 1024;
/// Current search-record projection contract version.
pub const CURRENT_SEARCH_RECORD_VERSION: u16 = 1;
/// Maximum clauses in one provider-neutral query tree.
pub const MAX_QUERY_CLAUSES: usize = 64;
/// Maximum UTF-8 bytes in one text query clause.
pub const MAX_QUERY_TEXT_BYTES: usize = 4 * 1024;
/// Maximum requested hits from one provider.
pub const MAX_SEARCH_HITS: usize = 200;
/// Maximum UTF-8 bytes in one returned preview.
pub const MAX_HIT_PREVIEW_BYTES: usize = 4 * 1024;
/// Maximum records in one ingestion batch.
pub const MAX_INGEST_RECORDS: usize = 256;
/// Maximum normalized text bytes in one ingestion batch.
pub const MAX_INGEST_TEXT_BYTES: usize = 4 * 1024 * 1024;
/// Maximum total UTF-8 payload bytes in one ingestion batch, including record metadata.
pub const MAX_INGEST_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;
/// Maximum cumulative normalized text bytes accepted for one canonical session.
pub const MAX_SESSION_INGEST_TEXT_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum values accepted in one structured-filter collection.
pub const MAX_FILTER_VALUES: usize = 64;
/// Maximum UTF-8 bytes accepted in one structured-filter string or path.
pub const MAX_FILTER_VALUE_BYTES: usize = 2 * 1024;
/// Maximum UTF-8 bytes in one opaque cursor.
pub const MAX_CURSOR_BYTES: usize = 2 * 1024;

/// Errors produced while validating portable search contracts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContractValidationError {
    /// A required field or collection is empty or blank.
    EmptyField(&'static str),
    /// One bounded value exceeds its portable maximum, or is zero where it must be positive.
    LimitExceeded {
        field: &'static str,
        actual: usize,
        maximum: usize,
    },
    /// An `and` or `or` query node has no clauses.
    EmptyQuery,
    /// A query tree exceeds the maximum nesting depth.
    QueryDepthExceeded { maximum: usize },
    /// A projection policy or version, provider capability, status, route, or cursor is
    /// inconsistent or unsupported.
    InvalidProjection(&'static str),
    /// Search filters, backfill selections, or backfill aggregates are internally inconsistent.
    InvalidFilter(&'static str),
    /// An ingestion batch or one of its records is inconsistent or unsupported.
    InvalidBatch(&'static str),
}

impl std::fmt::Display for ContractValidationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyField(field) => write!(formatter, "{field} must not be empty"),
            Self::LimitExceeded {
                field,
                actual,
                maximum,
            } => write!(
                formatter,
                "{field} size {actual} exceeds portable maximum {maximum}"
            ),
            Self::EmptyQuery => formatter.write_str("search query has no text predicate"),
            Self::QueryDepthExceeded { maximum } => {
                write!(formatter, "search query nesting exceeds maximum {maximum}")
            }
            Self::InvalidProjection(message) => {
                write!(formatter, "invalid search projection: {message}")
            }
            Self::InvalidFilter(message) => write!(formatter, "invalid search filter: {message}"),
            Self::InvalidBatch(message) => write!(formatter, "invalid search batch: {message}"),
        }
    }
}

impl std::error::Error for ContractValidationError {}

/// Semantic content category that may be projected and searched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchContentKind {
    SessionTitle,
    /// Finalized canonical milestone header and description.
    Milestone,
    UserMessage,
    AssistantMessage,
    AssistantReasoning,
    SystemMessage,
    ShellCommand,
    ShellOutput,
    ToolArguments,
    ToolOutput,
    ToolError,
    Permission,
    RuntimeDiagnostic,
    Compaction,
    TraceMetadata,
    ArtifactMetadata,
}

impl SearchContentKind {
    /// Every content category.
    pub const ALL: [Self; 16] = [
        Self::SessionTitle,
        Self::Milestone,
        Self::UserMessage,
        Self::AssistantMessage,
        Self::AssistantReasoning,
        Self::SystemMessage,
        Self::ShellCommand,
        Self::ShellOutput,
        Self::ToolArguments,
        Self::ToolOutput,
        Self::ToolError,
        Self::Permission,
        Self::RuntimeDiagnostic,
        Self::Compaction,
        Self::TraceMetadata,
        Self::ArtifactMetadata,
    ];

    /// Whether this is command or tool output, which only a deep search reads.
    #[must_use]
    pub const fn is_large_output(self) -> bool {
        matches!(self, Self::ShellOutput | Self::ToolOutput)
    }

    /// Name of the category for people, in the plural.
    #[must_use]
    pub const fn plain_name(self) -> &'static str {
        match self {
            Self::SessionTitle => "session titles",
            Self::Milestone => "milestones",
            Self::UserMessage => "user messages",
            Self::AssistantMessage => "assistant messages",
            Self::AssistantReasoning => "assistant reasoning",
            Self::SystemMessage => "system messages",
            Self::ShellCommand => "shell commands",
            Self::ShellOutput => "shell output",
            Self::ToolArguments => "tool arguments",
            Self::ToolOutput => "tool output",
            Self::ToolError => "tool errors",
            Self::Permission => "permission requests",
            Self::RuntimeDiagnostic => "runtime messages",
            Self::Compaction => "compaction summaries",
            Self::TraceMetadata => "trace summaries",
            Self::ArtifactMetadata => "artifact names",
        }
    }
}

/// Stable semantic field that matched inside one derived record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchField {
    Title,
    Text,
    Command,
    StandardOutput,
    StandardError,
    ToolName,
    ToolArguments,
    ErrorMessage,
    WorkingDirectory,
    Provider,
    Model,
    Agent,
    Source,
}

/// Portable matching behavior for one text clause.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextMatchMode {
    Terms,
    Phrase,
    Prefix,
    Regex,
    Fuzzy,
}

/// Backend-neutral bounded query tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionSearchQuery {
    Text {
        text: String,
        mode: TextMatchMode,
        /// Fields to match; empty matches any field.
        #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
        fields: BTreeSet<SearchField>,
    },
    And {
        clauses: Vec<Self>,
    },
    Or {
        clauses: Vec<Self>,
    },
    Not {
        clause: Box<Self>,
    },
}

impl SessionSearchQuery {
    fn validate(
        &self,
        depth: usize,
        clause_count: &mut usize,
    ) -> Result<(), ContractValidationError> {
        const MAX_DEPTH: usize = 16;
        if depth > MAX_DEPTH {
            return Err(ContractValidationError::QueryDepthExceeded { maximum: MAX_DEPTH });
        }
        *clause_count = clause_count.saturating_add(1);
        if *clause_count > MAX_QUERY_CLAUSES {
            return Err(ContractValidationError::LimitExceeded {
                field: "query_clauses",
                actual: *clause_count,
                maximum: MAX_QUERY_CLAUSES,
            });
        }
        match self {
            Self::Text { text, .. } => {
                validate_nonempty_bounded("query_text", text, MAX_QUERY_TEXT_BYTES)
            }
            Self::And { clauses } | Self::Or { clauses } => {
                if clauses.is_empty() {
                    return Err(ContractValidationError::EmptyQuery);
                }
                for clause in clauses {
                    clause.validate(depth.saturating_add(1), clause_count)?;
                }
                Ok(())
            }
            Self::Not { clause } => clause.validate(depth.saturating_add(1), clause_count),
        }
    }
}

/// Stable message role filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchMessageRole {
    User,
    Assistant,
    System,
    Reasoning,
}

impl SearchMessageRole {
    /// Every message role.
    pub const ALL: [Self; 4] = [Self::User, Self::Assistant, Self::System, Self::Reasoning];

    /// The value of the `role` attribute of records.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::System => "system",
            Self::Reasoning => "reasoning",
        }
    }

    /// The content that messages of this role are.
    #[must_use]
    pub const fn content_kind(self) -> SearchContentKind {
        match self {
            Self::User => SearchContentKind::UserMessage,
            Self::Assistant => SearchContentKind::AssistantMessage,
            Self::System => SearchContentKind::SystemMessage,
            Self::Reasoning => SearchContentKind::AssistantReasoning,
        }
    }
}

/// Structured filters interpreted using normalized session semantics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchFilters {
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub session_ids: BTreeSet<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_directory: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_timestamp_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_timestamp_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub content_kinds: BTreeSet<SearchContentKind>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub roles: BTreeSet<SearchMessageRole>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub inspection_categories: BTreeSet<SessionInspectionCategory>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub tool_names: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub tool_statuses: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub providers: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub models: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub agents: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub sources: BTreeSet<String>,
}

impl SessionSearchFilters {
    fn validate(&self) -> Result<(), ContractValidationError> {
        validate_collection_limit("session_ids", self.session_ids.len())?;
        validate_collection_limit("content_kinds", self.content_kinds.len())?;
        validate_collection_limit("roles", self.roles.len())?;
        validate_collection_limit("inspection_categories", self.inspection_categories.len())?;
        validate_filter_values("tool_names", &self.tool_names)?;
        validate_filter_values("tool_statuses", &self.tool_statuses)?;
        if !self
            .tool_statuses
            .iter()
            .all(|status| projection::TOOL_STATUSES.contains(&status.as_str()))
        {
            return Err(ContractValidationError::InvalidFilter(
                "a tool status is completed, failed or cancelled",
            ));
        }
        validate_filter_values("providers", &self.providers)?;
        validate_filter_values("models", &self.models)?;
        validate_filter_values("agents", &self.agents)?;
        validate_filter_values("sources", &self.sources)?;
        if let Some(working_directory) = &self.working_directory {
            let value = working_directory.to_string_lossy();
            validate_nonempty_bounded("working_directory", &value, MAX_FILTER_VALUE_BYTES)?;
        }
        if self
            .after_timestamp_ms
            .zip(self.before_timestamp_ms)
            .is_some_and(|(after, before)| after > before)
        {
            return Err(ContractValidationError::InvalidFilter(
                "after timestamp must not exceed before timestamp",
            ));
        }
        Ok(())
    }
}

const fn validate_collection_limit(
    field: &'static str,
    actual: usize,
) -> Result<(), ContractValidationError> {
    if actual > MAX_FILTER_VALUES {
        return Err(ContractValidationError::LimitExceeded {
            field,
            actual,
            maximum: MAX_FILTER_VALUES,
        });
    }
    Ok(())
}

fn validate_filter_values(
    field: &'static str,
    values: &BTreeSet<String>,
) -> Result<(), ContractValidationError> {
    validate_collection_limit(field, values.len())?;
    for value in values {
        validate_nonempty_bounded(field, value, MAX_FILTER_VALUE_BYTES)?;
    }
    Ok(())
}

/// Deterministic portable result ordering.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionSearchSort {
    #[default]
    ProviderRelevance,
    NewestFirst,
    OldestFirst,
    SessionThenSequence,
}

/// Opaque provider cursor scoped to one provider and query fingerprint.
///
/// The fingerprint identifies the search. It does not cover `limit` and `deadline_ms`, which may
/// change between two steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchCursor {
    pub provider_id: String,
    pub query_fingerprint: String,
    pub value: String,
}

/// Bounded provider search request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchRequest {
    pub query: SessionSearchQuery,
    #[serde(default)]
    pub filters: SessionSearchFilters,
    #[serde(default)]
    pub sort: SessionSearchSort,
    pub limit: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<SearchCursor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
}

impl SessionSearchRequest {
    /// Validate portable query and payload limits before provider invocation.
    ///
    /// # Errors
    ///
    /// Returns an error for empty queries or query text, excessive query trees/text, a zero or
    /// excessive hit limit, blank, oversized, or too numerous filter values, a reversed timestamp
    /// range, or blank or oversized cursor fields.
    pub fn validate(&self) -> Result<(), ContractValidationError> {
        let mut clauses = 0;
        self.query.validate(0, &mut clauses)?;
        if self.limit == 0 || self.limit > MAX_SEARCH_HITS {
            return Err(ContractValidationError::LimitExceeded {
                field: "limit",
                actual: self.limit,
                maximum: MAX_SEARCH_HITS,
            });
        }
        self.filters.validate()?;
        if let Some(cursor) = &self.cursor {
            validate_nonempty_bounded("cursor_provider_id", &cursor.provider_id, MAX_CURSOR_BYTES)?;
            validate_nonempty_bounded(
                "cursor_query_fingerprint",
                &cursor.query_fingerprint,
                MAX_CURSOR_BYTES,
            )?;
            validate_nonempty_bounded("cursor_value", &cursor.value, MAX_CURSOR_BYTES)?;
        }
        Ok(())
    }

    /// Return the provider features required to execute this request exactly.
    #[must_use]
    pub fn required_features(&self) -> BTreeSet<SearchFeature> {
        let mut features = BTreeSet::new();
        collect_query_features(&self.query, &mut features);
        if self.filters != SessionSearchFilters::default() {
            features.insert(SearchFeature::StructuredFilters);
        }
        if self.sort == SessionSearchSort::ProviderRelevance {
            features.insert(SearchFeature::RelevanceSort);
        }
        features
    }
}

fn collect_query_features(query: &SessionSearchQuery, features: &mut BTreeSet<SearchFeature>) {
    match query {
        SessionSearchQuery::Text { mode, .. } => {
            features.insert(match mode {
                TextMatchMode::Terms => SearchFeature::Terms,
                TextMatchMode::Phrase => SearchFeature::Phrase,
                TextMatchMode::Prefix => SearchFeature::Prefix,
                TextMatchMode::Regex => SearchFeature::Regex,
                TextMatchMode::Fuzzy => SearchFeature::Fuzzy,
            });
        }
        SessionSearchQuery::And { clauses } | SessionSearchQuery::Or { clauses } => {
            for clause in clauses {
                collect_query_features(clause, features);
            }
        }
        SessionSearchQuery::Not { clause } => collect_query_features(clause, features),
    }
}

/// Stable canonical locator returned by every search provider.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SessionSearchLocator {
    pub session_id: SessionId,
    pub sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_id: Option<String>,
}

/// One bounded provider hit. `provider_score` is opaque and comparable only within this provider's
/// response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchHit {
    pub locator: SessionSearchLocator,
    pub content_kind: SearchContentKind,
    pub matched_field: SearchField,
    pub provider_id: String,
    /// One-based position in the provider's ranking; lower ranks come first.
    pub provider_rank: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_score: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    #[serde(default)]
    pub preview_truncated: bool,
}

impl SessionSearchHit {
    /// Produce an optional request-only history candidate from an actual indexed hit.
    ///
    /// Callers must already authorize optional snippet transfer and publish this through the
    /// transient context-candidate schema, never as canonical history. Explicit search responses
    /// remain mandatory and unchanged. No hydration, canonical replay, truncation or repair occurs.
    /// Missing, truncated or oversized previews are not eligible.
    #[must_use]
    pub fn judgement_context_candidate(
        &self,
    ) -> Option<bcode_session_models::JudgementContextCandidate> {
        if self.preview_truncated {
            return None;
        }
        let snippet = self.preview.clone()?;
        let provenance = serde_json::to_string(&(
            &self.provider_id,
            &self.locator,
            self.content_kind,
            self.matched_field,
        ))
        .ok()?;
        let id = format!(
            "history-{}",
            hex::encode(Sha256::digest(provenance.as_bytes()))
        );
        let candidate = bcode_session_models::JudgementContextCandidate {
            id,
            source: bcode_session_models::JudgementContextSource::History,
            provenance,
            snippet,
            protected: false,
        };
        candidate.is_valid().then_some(candidate)
    }
}

/// Search execution behavior advertised by a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchExecutionKind {
    Indexed,
    Scan,
    Remote,
}

/// Backend-neutral optional feature advertised by a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchFeature {
    Terms,
    Phrase,
    Prefix,
    Regex,
    Fuzzy,
    StructuredFilters,
    Highlighting,
    RelevanceSort,
    IncrementalIngestion,
    HistoricalBackfill,
    RemoveSession,
    Rebuild,
    Purge,
}

/// Provider capability response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchCapabilities {
    pub provider_id: String,
    pub execution: SearchExecutionKind,
    pub content_kinds: BTreeSet<SearchContentKind>,
    pub features: BTreeSet<SearchFeature>,
    pub max_hits: usize,
    pub max_batch_records: usize,
    pub max_batch_text_bytes: usize,
}

impl SessionSearchCapabilities {
    /// Validate advertised identities and portable contract limits.
    ///
    /// # Errors
    ///
    /// Returns an error when identity, content coverage, or advertised limits are empty or exceed
    /// the portable contract maxima.
    pub fn validate(&self) -> Result<(), ContractValidationError> {
        validate_nonempty_bounded("provider_id", &self.provider_id, MAX_CURSOR_BYTES)?;
        if self.content_kinds.is_empty() {
            return Err(ContractValidationError::EmptyField("content_kinds"));
        }
        validate_positive_limit("max_hits", self.max_hits, MAX_SEARCH_HITS)?;
        validate_positive_limit(
            "max_batch_records",
            self.max_batch_records,
            MAX_INGEST_RECORDS,
        )?;
        validate_positive_limit(
            "max_batch_text_bytes",
            self.max_batch_text_bytes,
            MAX_INGEST_TEXT_BYTES,
        )?;
        Ok(())
    }

    /// Validate that this provider can execute a request without approximation.
    ///
    /// # Errors
    ///
    /// Returns an error when these capabilities or the request fail their own validation, or when
    /// a required feature (including structured filters and relevance sorting), content kind,
    /// cursor identity, or requested limit is unsupported by this provider.
    pub fn supports_request(
        &self,
        request: &SessionSearchRequest,
    ) -> Result<(), ContractValidationError> {
        self.validate()?;
        request.validate()?;
        if request.limit > self.max_hits {
            return Err(ContractValidationError::LimitExceeded {
                field: "provider_max_hits",
                actual: request.limit,
                maximum: self.max_hits,
            });
        }
        if let Some(cursor) = &request.cursor
            && cursor.provider_id != self.provider_id
        {
            return Err(ContractValidationError::InvalidProjection(
                "cursor belongs to another provider",
            ));
        }
        if !request.required_features().is_subset(&self.features) {
            return Err(ContractValidationError::InvalidProjection(
                "provider does not support all requested query features",
            ));
        }
        if !request.filters.content_kinds.is_empty()
            && !request.filters.content_kinds.is_subset(&self.content_kinds)
        {
            return Err(ContractValidationError::InvalidProjection(
                "provider does not cover all requested content kinds",
            ));
        }
        Ok(())
    }
}

const fn validate_positive_limit(
    field: &'static str,
    actual: usize,
    maximum: usize,
) -> Result<(), ContractValidationError> {
    if actual == 0 || actual > maximum {
        return Err(ContractValidationError::LimitExceeded {
            field,
            actual,
            maximum,
        });
    }
    Ok(())
}

/// Provider lifecycle/degraded state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchProviderState {
    Ready,
    CatchingUp,
    Stale,
    Rebuilding,
    Degraded,
    QuotaExceeded,
    Corrupt,
    Disabled,
    Unavailable,
}

/// Trustworthy canonical generation associated with one provider checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchCanonicalGeneration {
    pub session_id: SessionId,
    /// Opaque identity of the canonical generation.
    pub fingerprint: String,
    /// Canonical tail sequence, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sequence: Option<u64>,
}

/// Provider coverage for one session/content set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchCoverage {
    pub generation: SearchCanonicalGeneration,
    pub content_kinds: BTreeSet<SearchContentKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub indexed_through_sequence: Option<u64>,
    pub complete: bool,
    /// Normalized text bytes durably accepted for this session.
    #[serde(default)]
    pub indexed_text_bytes: u64,
    #[serde(default)]
    pub skipped_records: u64,
    #[serde(default)]
    pub truncated_records: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclusions: Vec<String>,
}

/// Provider status response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchStatus {
    pub provider_id: String,
    pub state: SearchProviderState,
    pub record_schema_version: u16,
    pub normalization_version: u16,
    pub policy_version: u16,
    pub index_bytes: u64,
    pub quota_bytes: u64,
    /// Number of provider-owned derived documents currently retained.
    #[serde(default)]
    pub document_count: u64,
    pub pending_sessions: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub coverage: Vec<SessionSearchCoverage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degraded_reason: Option<String>,
}

impl SessionSearchStatus {
    /// Validate provider identity and shared projection compatibility.
    ///
    /// # Errors
    ///
    /// Returns an error for empty or oversized identity, unsupported shared versions, invalid quota
    /// accounting, or a stale, degraded, quota-exceeded, corrupt, or unavailable state without an
    /// explanatory reason.
    pub fn validate(&self) -> Result<(), ContractValidationError> {
        validate_nonempty_bounded("provider_id", &self.provider_id, MAX_CURSOR_BYTES)?;
        if self.record_schema_version != CURRENT_SEARCH_RECORD_VERSION
            || self.normalization_version != CURRENT_NORMALIZATION_VERSION
            || self.policy_version != CURRENT_SEARCH_POLICY_VERSION
        {
            return Err(ContractValidationError::InvalidProjection(
                "provider status uses unsupported projection versions",
            ));
        }
        if self.index_bytes > self.quota_bytes {
            return Err(ContractValidationError::InvalidProjection(
                "provider index bytes exceed declared quota",
            ));
        }
        if matches!(
            self.state,
            SearchProviderState::Stale
                | SearchProviderState::Degraded
                | SearchProviderState::QuotaExceeded
                | SearchProviderState::Corrupt
                | SearchProviderState::Unavailable
        ) && self
            .degraded_reason
            .as_deref()
            .is_none_or(|reason| reason.trim().is_empty())
        {
            return Err(ContractValidationError::EmptyField("degraded_reason"));
        }
        Ok(())
    }
}

/// One discovered provider with normalized capabilities and current status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchProviderInfo {
    /// Plugin registration selected for this provider.
    pub plugin_id: String,
    pub capabilities: SessionSearchCapabilities,
    pub status: SessionSearchStatus,
}

/// One failure of a provider, or of planning itself, at the given stage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchProviderFailure {
    /// Provider plugin ID, or `policy` or `route` when the plan policy or a route was rejected.
    pub plugin_id: String,
    pub error: SessionSearchServiceError,
    #[serde(default)]
    pub stage: SessionSearchProviderStage,
    #[serde(default)]
    pub elapsed_ms: u64,
    /// Content kinds affected by the failure; empty when none are singled out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content: Vec<SearchContentKind>,
}

/// Point in discovery/planning/execution where a provider did not contribute.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionSearchProviderStage {
    Discovery,
    Planning,
    #[default]
    Execution,
    Hydration,
}

/// Bounded application-level provider discovery response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListSessionSearchProvidersResponse {
    /// Active provider inventory with capabilities, content policy, versions, quota, pending work,
    /// coverage, and degraded state.
    pub providers: Vec<SessionSearchProviderInfo>,
    /// Discovery/status failures for configured providers that could not join the active inventory.
    pub failures: Vec<SessionSearchProviderFailure>,
}

/// Query execution class used for provider routing and deadline policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionSearchExecutionClass {
    /// Latency-sensitive search that limits scan providers to milestone content and rejects
    /// filters naming shell or tool output.
    #[default]
    Ordinary,
    /// Explicit search that may invoke scan providers for large/cold content.
    Deep,
}

/// Backend-neutral policy applied while building a provider query plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchPlanPolicy {
    #[serde(default)]
    pub execution_class: SessionSearchExecutionClass,
    /// Maximum age of incomplete/catching-up checkpoints accepted before excluding a provider
    /// that has no fresh searchable coverage. One stale session does not suppress otherwise fresh
    /// provider results; aggregate coverage remains explicitly incomplete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maximum_staleness_sequences: Option<u64>,
    /// Whether a remote provider is explicitly authorized to receive projected session content.
    ///
    /// This field is ignored for local indexed/scan providers. Remote providers fail closed unless
    /// it is `true`; provider discovery alone is never authorization.
    #[serde(default)]
    pub allow_remote: bool,
    /// Deadline for each selected provider; one above the request's overall deadline is rejected.
    pub per_provider_deadline_ms: u64,
}

impl Default for SessionSearchPlanPolicy {
    fn default() -> Self {
        Self {
            execution_class: SessionSearchExecutionClass::Ordinary,
            allow_remote: false,
            maximum_staleness_sequences: Some(0),
            per_provider_deadline_ms: 2_000,
        }
    }
}

impl SessionSearchPlanPolicy {
    /// Whether the policy lets a search read command and tool output.
    #[must_use]
    pub const fn is_deep(&self) -> bool {
        matches!(self.execution_class, SessionSearchExecutionClass::Deep)
    }

    /// Validate plan-level execution and deadline bounds.
    ///
    /// # Errors
    ///
    /// Returns an error when the per-provider deadline is zero or exceeds the request deadline
    /// (5,000 ms when the request sets none).
    pub fn validate(&self, request: &SessionSearchRequest) -> Result<(), ContractValidationError> {
        let overall = request.deadline_ms.unwrap_or(5_000).max(1);
        if self.per_provider_deadline_ms == 0 || self.per_provider_deadline_ms > overall {
            return Err(ContractValidationError::LimitExceeded {
                field: "per_provider_deadline_ms",
                actual: usize::try_from(self.per_provider_deadline_ms).unwrap_or(usize::MAX),
                maximum: usize::try_from(overall).unwrap_or(usize::MAX),
            });
        }
        Ok(())
    }
}

/// Provider selection behavior for one configured content route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionSearchRouteMode {
    /// Select only the first eligible provider in configured order.
    Primary,
    /// Select the first currently eligible provider in configured fallback order.
    Fallback,
    /// Select every eligible configured provider for intentional overlapping coverage.
    Parallel,
    /// Select configured providers only when they add requested content not already routed.
    Disjoint,
}

/// Backend-neutral configured route for a set of semantic content kinds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchContentRoute {
    pub content_kinds: BTreeSet<SearchContentKind>,
    pub mode: SessionSearchRouteMode,
    /// Provider plugin IDs in explicit route priority order.
    pub provider_ids: Vec<String>,
}

impl SessionSearchContentRoute {
    /// Validate route scope and provider ordering.
    ///
    /// # Errors
    ///
    /// Returns an error for empty content/provider sets, duplicate provider IDs, or blank or
    /// oversized IDs.
    pub fn validate(&self) -> Result<(), ContractValidationError> {
        if self.content_kinds.is_empty() {
            return Err(ContractValidationError::EmptyField("route_content_kinds"));
        }
        if self.provider_ids.is_empty() {
            return Err(ContractValidationError::EmptyField("route_provider_ids"));
        }
        let mut unique = BTreeSet::new();
        for provider_id in &self.provider_ids {
            validate_nonempty_bounded("route_provider_id", provider_id, MAX_CURSOR_BYTES)?;
            if !unique.insert(provider_id) {
                return Err(ContractValidationError::InvalidProjection(
                    "route contains a duplicate provider identity",
                ));
            }
        }
        Ok(())
    }
}

/// Deterministic provider plan for one exact portable request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchPlan {
    /// Providers selected in stable plugin-ID order.
    pub providers: Vec<SessionSearchProviderInfo>,
    /// Discovery, state, or capability failures excluded from execution.
    pub failures: Vec<SessionSearchProviderFailure>,
    /// Per-provider deadline from the policy, applied by the coordinator. It is unvalidated when
    /// policy validation failed, in which case no providers are selected.
    pub per_provider_deadline_ms: u64,
}

/// Build a conservative query plan without broadcasting to redundant overlapping providers.
///
/// The first eligible provider for each requested content kind wins in stable plugin-ID order.
/// Providers with disjoint requested coverage may therefore execute together, while redundant
/// overlap is excluded. An empty content filter requests every kind that the providers may search.
///
/// A provider whose content cannot carry the facts that the filters compare is left out. When that
/// leaves none, the plan has an `unsupported_query` failure that says what the filters need.
///
/// Applies the default [`SessionSearchPlanPolicy`], so a request deadline under 2,000 ms selects
/// no providers.
#[must_use]
pub fn plan_session_search(
    request: &SessionSearchRequest,
    discovery: ListSessionSearchProvidersResponse,
) -> SessionSearchPlan {
    plan_session_search_with_policy_and_routes(
        request,
        discovery,
        &SessionSearchPlanPolicy::default(),
        &[],
    )
}

/// Build a deterministic query plan using explicit content routes.
///
/// Applies the default [`SessionSearchPlanPolicy`], so a request deadline under 2,000 ms selects
/// no providers.
#[must_use]
pub fn plan_session_search_with_routes(
    request: &SessionSearchRequest,
    discovery: ListSessionSearchProvidersResponse,
    routes: &[SessionSearchContentRoute],
) -> SessionSearchPlan {
    plan_session_search_with_policy_and_routes(
        request,
        discovery,
        &SessionSearchPlanPolicy::default(),
        routes,
    )
}

/// Build a deterministic query plan using explicit execution/freshness policy and content routes.
///
/// A request with a cursor can select only the cursor's provider and ignores `routes`.
#[must_use]
pub fn plan_session_search_with_policy_and_routes(
    request: &SessionSearchRequest,
    mut discovery: ListSessionSearchProvidersResponse,
    policy: &SessionSearchPlanPolicy,
    routes: &[SessionSearchContentRoute],
) -> SessionSearchPlan {
    if let Err(error) = policy.validate(request) {
        discovery.failures.push(planning_failure(
            "policy".to_owned(),
            SearchErrorCode::InvalidRequest,
            &error.to_string(),
        ));
        return SessionSearchPlan {
            providers: Vec::new(),
            failures: discovery.failures,
            per_provider_deadline_ms: policy.per_provider_deadline_ms,
        };
    }
    if matches!(
        policy.execution_class,
        SessionSearchExecutionClass::Ordinary
    ) && request
        .filters
        .content_kinds
        .iter()
        .any(|content| content.is_large_output())
    {
        discovery.failures.push(planning_failure_with_content(
            "policy".to_owned(),
            SearchErrorCode::UnsupportedQuery,
            "large shell/tool output requires explicit deep search",
            request
                .filters
                .content_kinds
                .iter()
                .copied()
                .filter(|content| content.is_large_output())
                .collect(),
        ));
        return SessionSearchPlan {
            providers: Vec::new(),
            failures: discovery.failures,
            per_provider_deadline_ms: policy.per_provider_deadline_ms,
        };
    }
    // Sessions keep growing while a search goes on. That must not cut off its remaining steps: the
    // answer reports sessions that are behind.
    let mut step_policy = policy.clone();
    if request.cursor.is_some() {
        step_policy.maximum_staleness_sequences = None;
    }
    discovery = filter_discovery_for_policy(discovery, &step_policy);
    if let Some(cursor) = &request.cursor {
        let provider = discovery
            .providers
            .iter()
            .find(|provider| provider.plugin_id == cursor.provider_id)
            .cloned();
        if let Some(provider) = provider
            && let content = request
                .filters
                .content_kinds
                .intersection(&provider.capabilities.content_kinds)
                .copied()
                .collect::<BTreeSet<_>>()
            && (request.filters.content_kinds.is_empty() || !content.is_empty())
            && provider_is_eligible(request, &provider, &content)
        {
            return SessionSearchPlan {
                providers: vec![provider],
                failures: discovery.failures,
                per_provider_deadline_ms: policy.per_provider_deadline_ms,
            };
        }
        discovery.failures.push(planning_failure(
            cursor.provider_id.clone(),
            SearchErrorCode::ProviderUnavailable,
            "cursor provider is unavailable or no longer eligible",
        ));
        return SessionSearchPlan {
            providers: Vec::new(),
            failures: discovery.failures,
            per_provider_deadline_ms: policy.per_provider_deadline_ms,
        };
    }
    let mut plan = if routes.is_empty() {
        plan_session_search_default(request, discovery)
    } else {
        plan_session_search_routed(request, discovery, routes)
    };
    plan.per_provider_deadline_ms = policy.per_provider_deadline_ms;
    plan
}

fn plan_session_search_routed(
    request: &SessionSearchRequest,
    discovery: ListSessionSearchProvidersResponse,
    routes: &[SessionSearchContentRoute],
) -> SessionSearchPlan {
    let mut available = discovery
        .providers
        .into_iter()
        .map(|provider| (provider.plugin_id.clone(), provider))
        .collect::<BTreeMap<_, _>>();
    let mut selected = BTreeMap::new();
    let mut failures = discovery.failures;
    let requested = &request.filters.content_kinds;
    let mut routed_content = BTreeSet::new();
    let mut searchable = BTreeSet::new();

    for route in routes {
        if let Err(error) = route.validate() {
            failures.push(planning_failure_with_content(
                "route".to_owned(),
                SearchErrorCode::InvalidRequest,
                &error.to_string(),
                Vec::new(),
            ));
            continue;
        }
        let applicable_content = if requested.is_empty() {
            route.content_kinds.clone()
        } else {
            route
                .content_kinds
                .intersection(requested)
                .copied()
                .collect()
        };
        if applicable_content.is_empty() {
            continue;
        }
        let mut eligible = Vec::new();
        for provider_id in &route.provider_ids {
            let Some(provider) = available.get(provider_id) else {
                failures.push(planning_failure(
                    provider_id.clone(),
                    SearchErrorCode::ProviderUnavailable,
                    "configured route provider is unavailable",
                ));
                continue;
            };
            let provider_content = applicable_content
                .intersection(&provider.capabilities.content_kinds)
                .copied()
                .collect::<BTreeSet<_>>();
            searchable.extend(&provider_content);
            if !can_answer_filters(request, &provider_content)
                || !provider_is_eligible(request, provider, &provider_content)
            {
                continue;
            }
            eligible.push((provider_id.clone(), provider_content));
        }
        match route.mode {
            SessionSearchRouteMode::Primary | SessionSearchRouteMode::Fallback => {
                if let Some((provider_id, content)) = eligible.into_iter().next() {
                    routed_content.extend(content);
                    if let Some(provider) = available.remove(&provider_id) {
                        selected.insert(provider_id, provider);
                    }
                }
            }
            SessionSearchRouteMode::Parallel => {
                for (provider_id, content) in eligible {
                    routed_content.extend(content);
                    if let Some(provider) = available.remove(&provider_id) {
                        selected.insert(provider_id, provider);
                    }
                }
            }
            SessionSearchRouteMode::Disjoint => {
                for (provider_id, content) in eligible {
                    let added = content
                        .difference(&routed_content)
                        .copied()
                        .collect::<BTreeSet<_>>();
                    if !added.is_empty() {
                        routed_content.extend(added);
                        if let Some(provider) = available.remove(&provider_id) {
                            selected.insert(provider_id, provider);
                        }
                    }
                }
            }
        }
    }
    failures.extend(unanswerable_filters_failure(request, &searchable));
    failures.sort_by(|left, right| left.plugin_id.cmp(&right.plugin_id));
    SessionSearchPlan {
        providers: selected.into_values().collect(),
        failures,
        per_provider_deadline_ms: 0,
    }
}

/// Whether a search of `content` can find a record that passes the filters of the request.
fn can_answer_filters(
    request: &SessionSearchRequest,
    content: &BTreeSet<SearchContentKind>,
) -> bool {
    content
        .iter()
        .any(|kind| projection::content_can_pass(*kind, &request.filters))
}

/// Refusal of filters that nothing among the `searchable` content of all providers can answer.
fn unanswerable_filters_failure(
    request: &SessionSearchRequest,
    searchable: &BTreeSet<SearchContentKind>,
) -> Option<SessionSearchProviderFailure> {
    if searchable.is_empty() {
        return None;
    }
    let message = projection::unanswerable_filters(&request.filters, searchable)?;
    Some(planning_failure(
        "policy".to_owned(),
        SearchErrorCode::UnsupportedQuery,
        &message,
    ))
}

fn provider_is_eligible(
    request: &SessionSearchRequest,
    provider: &SessionSearchProviderInfo,
    content: &BTreeSet<SearchContentKind>,
) -> bool {
    if !matches!(
        provider.status.state,
        SearchProviderState::Ready
            | SearchProviderState::CatchingUp
            | SearchProviderState::Degraded
    ) {
        return false;
    }
    let mut provider_request = request.clone();
    provider_request.cursor = None;
    provider_request.filters.content_kinds.clone_from(content);
    provider
        .capabilities
        .supports_request(&provider_request)
        .is_ok()
}

fn plan_session_search_default(
    request: &SessionSearchRequest,
    discovery: ListSessionSearchProvidersResponse,
) -> SessionSearchPlan {
    let mut providers = discovery.providers;
    providers.sort_by(|left, right| left.plugin_id.cmp(&right.plugin_id));
    let mut selected = Vec::new();
    let mut failures = discovery.failures;
    failures.sort_by(|left, right| left.plugin_id.cmp(&right.plugin_id));
    // Without a content filter, everything that any provider can search is asked for.
    let mut uncovered: BTreeSet<_> = if request.filters.content_kinds.is_empty() {
        providers
            .iter()
            .flat_map(|provider| provider.capabilities.content_kinds.iter().copied())
            .collect()
    } else {
        request.filters.content_kinds.clone()
    };
    let mut searchable = BTreeSet::new();
    uncovered.retain(|kind| projection::content_can_pass(*kind, &request.filters));

    for provider in providers {
        let mut content = provider.capabilities.content_kinds.clone();
        if !request.filters.content_kinds.is_empty() {
            content.retain(|kind| request.filters.content_kinds.contains(kind));
        }
        searchable.extend(&content);
        if !content.is_empty() && !can_answer_filters(request, &content) {
            continue;
        }
        if !matches!(
            provider.status.state,
            SearchProviderState::Ready
                | SearchProviderState::CatchingUp
                | SearchProviderState::Degraded
        ) {
            failures.push(planning_failure(
                provider.plugin_id,
                SearchErrorCode::ProviderUnavailable,
                "provider state is not queryable",
            ));
            continue;
        }
        let mut provider_request = request.clone();
        if !request.filters.content_kinds.is_empty() {
            if content.is_empty() {
                continue;
            }
            provider_request.filters.content_kinds = content;
        }
        if let Err(error) = provider.capabilities.supports_request(&provider_request) {
            failures.push(planning_failure(
                provider.plugin_id,
                SearchErrorCode::UnsupportedQuery,
                &error.to_string(),
            ));
            continue;
        }
        let covered = uncovered
            .intersection(&provider.capabilities.content_kinds)
            .copied()
            .collect::<Vec<_>>();
        if !covered.is_empty() {
            for kind in covered {
                uncovered.remove(&kind);
            }
            selected.push(provider);
        }
    }
    failures.extend(unanswerable_filters_failure(request, &searchable));
    failures.sort_by(|left, right| left.plugin_id.cmp(&right.plugin_id));
    SessionSearchPlan {
        providers: selected,
        failures,
        per_provider_deadline_ms: 0,
    }
}

fn filter_discovery_for_policy(
    discovery: ListSessionSearchProvidersResponse,
    policy: &SessionSearchPlanPolicy,
) -> ListSessionSearchProvidersResponse {
    let mut providers = Vec::new();
    let mut failures = discovery.failures;
    for mut provider in discovery.providers {
        if matches!(
            policy.execution_class,
            SessionSearchExecutionClass::Ordinary
        ) && matches!(provider.capabilities.execution, SearchExecutionKind::Scan)
        {
            // Bounded finalized milestone metadata is ordinary search content even when its
            // optional store scans compressed records. Large output still requires deep intent.
            provider
                .capabilities
                .content_kinds
                .retain(|kind| matches!(kind, SearchContentKind::Milestone));
            if provider.capabilities.content_kinds.is_empty() {
                continue;
            }
        }
        let exclusion = if matches!(provider.status.state, SearchProviderState::Stale) {
            Some((
                SearchErrorCode::StaleIndex,
                "provider index is explicitly stale",
            ))
        } else if matches!(provider.status.state, SearchProviderState::Unavailable) {
            Some((
                SearchErrorCode::ProviderUnavailable,
                "provider is configured but unavailable",
            ))
        } else if matches!(provider.capabilities.execution, SearchExecutionKind::Remote)
            && !policy.allow_remote
        {
            Some((
                SearchErrorCode::UnsupportedQuery,
                "remote provider requires explicit authorization",
            ))
        } else if coverage_exceeds_staleness(&provider.status, policy.maximum_staleness_sequences) {
            Some((
                SearchErrorCode::StaleIndex,
                "provider coverage exceeds the configured freshness threshold",
            ))
        } else {
            None
        };
        if let Some((code, message)) = exclusion {
            failures.push(planning_failure(provider.plugin_id, code, message));
        } else {
            providers.push(provider);
        }
    }
    ListSessionSearchProvidersResponse {
        providers,
        failures,
    }
}

fn coverage_exceeds_staleness(
    status: &SessionSearchStatus,
    maximum_staleness_sequences: Option<u64>,
) -> bool {
    let Some(maximum) = maximum_staleness_sequences else {
        return false;
    };
    status.coverage.iter().all(|coverage| {
        coverage.generation.last_sequence.is_some_and(|tail| {
            let indexed = coverage.indexed_through_sequence.unwrap_or_default();
            tail.saturating_sub(indexed) > maximum
        })
    }) && !status.coverage.is_empty()
}

fn planning_failure(
    plugin_id: String,
    code: SearchErrorCode,
    message: &str,
) -> SessionSearchProviderFailure {
    planning_failure_with_content(plugin_id, code, message, Vec::new())
}

fn planning_failure_with_content(
    plugin_id: String,
    code: SearchErrorCode,
    message: &str,
    content: Vec<SearchContentKind>,
) -> SessionSearchProviderFailure {
    SessionSearchProviderFailure {
        plugin_id,
        error: SessionSearchServiceError {
            code,
            message: message.to_owned(),
            retryable: false,
        },
        stage: SessionSearchProviderStage::Planning,
        elapsed_ms: 0,
        content,
    }
}

/// Provider execution status for one terminal search response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderSearchOutcome {
    Complete,
    Partial,
    TimedOut,
    Cancelled,
    ConflictingDuplicate,
    Unsupported,
    Stale,
    Degraded,
}

/// How far a search that proceeds in steps has come, counted over all its steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchProgress {
    pub searched_parts: u64,
    pub total_parts: u64,
}

/// Why content in scope was not searched. It also tells what [`SearchOmission::count`] counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchOmissionReason {
    /// Sessions that the index does not hold.
    NotIndexed,
    /// Sessions with committed events that are not indexed yet.
    BehindHistory,
    /// Sessions indexed by an earlier release that left out some records.
    OutdatedIndex,
    /// Texts of which only a part is indexed.
    TruncatedText,
    /// Parts of the index that could not be read.
    UnreadableIndex,
    /// The list of sessions could not be read in time, so sessions can be missing.
    UnknownSessions,
    /// Sessions whose newest events could not be compared with the index in time.
    NotVerified,
    /// The index changed between the steps of the search, so a match can have been passed over.
    IndexChanged,
    /// Sessions whose index does not fit their history, which only a rebuild repairs.
    RebuildRequired,
}

/// Content in scope that a provider could not search, although it was asked to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchOmission {
    pub reason: SearchOmissionReason,
    pub count: u64,
}

/// Bounded terminal provider response.
///
/// A provider that stops before the end of its search returns `next_cursor`. A request for the
/// same search with that cursor goes on where the response stopped. Its `limit` and `deadline_ms`
/// may differ.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchResponse {
    pub provider_id: String,
    pub outcome: ProviderSearchOutcome,
    pub hits: Vec<SessionSearchHit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<SearchCursor>,
    pub query_complete: bool,
    pub coverage_complete: bool,
    /// Content that this step really read; every requested kind once nothing is left to read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub searched_content: Vec<SearchContentKind>,
    /// Requested content that this step did not read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_content: Vec<SearchContentKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Progress over all steps, when the provider searches in steps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<SearchProgress>,
    /// What the provider itself could not search, over all steps.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omissions: Vec<SearchOmission>,
}

/// One provider's terminal contribution to a federated search.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FederatedProviderReport {
    pub provider_id: String,
    pub outcome: ProviderSearchOutcome,
    pub elapsed_ms: u64,
    pub query_complete: bool,
    pub coverage_complete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<SearchCursor>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub searched_content: Vec<SearchContentKind>,
    /// Requested content that the provider holds and did not read in the steps reported here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_content: Vec<SearchContentKind>,
    /// Sessions in scope with records in the provider's index, when the host knows them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub indexed_sessions: Option<u64>,
    /// Progress over all steps, when the provider searches in steps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<SearchProgress>,
    /// What was in scope and could not be searched.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omissions: Vec<SearchOmission>,
}

/// One validated provider contribution awaiting deterministic federation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FederatedProviderContribution {
    pub report: FederatedProviderReport,
    pub hits: Vec<SessionSearchHit>,
}

/// Deterministically aggregate grouped provider contributions and explicit failures.
///
/// Contributions are sorted by provider identity, hits by provider-local rank, and duplicate
/// canonical locators retain the first provider contribution. Provider scores are never compared.
///
/// Every hit is kept: the request limit bounds each provider, and a provider's cursor goes on after
/// the hits it returned, so a hit that is dropped here would never be seen again.
#[must_use]
pub fn aggregate_federated_search(
    mut contributions: Vec<FederatedProviderContribution>,
    mut failures: Vec<SessionSearchProviderFailure>,
) -> FederatedSessionSearchResponse {
    contributions.sort_by(|left, right| left.report.provider_id.cmp(&right.report.provider_id));
    failures.sort_by(|left, right| left.plugin_id.cmp(&right.plugin_id));
    let mut seen = BTreeSet::new();
    let mut hits = Vec::new();
    let mut providers = Vec::new();
    for mut contribution in contributions {
        contribution.hits.sort_by_key(|hit| hit.provider_rank);
        for hit in contribution.hits {
            if seen.insert(hit.locator.clone()) {
                hits.push(hit);
            }
        }
        providers.push(contribution.report);
    }
    let query_complete = failures.is_empty()
        && !providers.is_empty()
        && providers
            .iter()
            .all(|provider| provider.query_complete && provider.next_cursor.is_none());
    let coverage_complete = query_complete
        && providers.iter().all(|provider| {
            provider.coverage_complete
                && provider.omissions.is_empty()
                && matches!(provider.outcome, ProviderSearchOutcome::Complete)
        });
    FederatedSessionSearchResponse {
        hits,
        query_complete,
        coverage_complete,
        providers,
        failures,
        excluded_content: Vec::new(),
    }
}

/// Canonical hydration outcome for one provider hit locator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchHitHydrationOutcome {
    Hydrated,
    StaleLocator,
    SessionMissing,
    RepairRequired,
    Incompatible,
    Unavailable,
}

/// One provider hit paired with exact bounded canonical hydration state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HydratedSessionSearchHit {
    pub hit: SessionSearchHit,
    pub outcome: SearchHitHydrationOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<Box<bcode_session_models::SessionEvent>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Deterministic bounded terminal aggregate from multiple providers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FederatedSessionSearchResponse {
    /// Deduplicated hits grouped in stable provider-ID/rank order.
    pub hits: Vec<SessionSearchHit>,
    /// True only when there are no failures, at least one provider contributed, and every
    /// contributor completed its query without a cursor to go on with.
    pub query_complete: bool,
    /// True only when `query_complete` holds and every contributor reports complete coverage with
    /// a complete outcome and no omission.
    pub coverage_complete: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<FederatedProviderReport>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<SessionSearchProviderFailure>,
    /// Content that providers hold and that this search leaves to a deep search. The completeness
    /// above does not speak for it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_content: Vec<SearchContentKind>,
}

/// Backend-neutral normalized record projected from finalized canonical semantic state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchRecord {
    pub schema_version: u16,
    /// Record identity; validation requires `locator.record_id` to match it.
    pub record_id: String,
    pub locator: SessionSearchLocator,
    pub timestamp_ms: u64,
    pub content_kind: SearchContentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<SearchField>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub attributes: BTreeMap<String, String>,
    /// Size of the source text in bytes, including any not inspected or retained.
    pub source_bytes: u64,
    /// Bytes of normalized text, before any further truncation for indexing.
    pub normalized_bytes: u64,
    /// UTF-8 length of `text`.
    pub indexed_bytes: u64,
    /// Whether content was omitted from this record.
    pub truncated: bool,
    /// Start of the inspected source byte range; set together with `source_range_end`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_range_start: Option<u64>,
    /// End (exclusive) of the inspected source byte range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_range_end: Option<u64>,
    /// Zero-based ordinal when one canonical invocation is split into bounded search chunks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunk_ordinal: Option<u32>,
    /// Total chunk count for the finalized canonical invocation; set together with `chunk_ordinal`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunk_count: Option<u32>,
    pub normalization_version: u16,
    pub policy_version: u16,
}

/// Idempotent bounded batch of derived search records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplySearchRecordsRequest {
    pub provider_id: String,
    pub batch_id: String,
    pub generation: SearchCanonicalGeneration,
    /// Provider checkpoint the sender expects before this batch; record sequences must not precede
    /// it. Absent for a session's first batch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_previous_sequence: Option<u64>,
    /// Normalized text bytes accepted for this session before this batch.
    ///
    /// Providers compare this value with their atomically retained session accounting. It bounds a
    /// session independently of individual record and batch limits; it is not a durable resume
    /// cursor.
    #[serde(default)]
    pub expected_previous_session_text_bytes: u64,
    /// Canonical sequence durably accounted for by this batch, including intentionally excluded
    /// events that produced no records.
    ///
    /// Older v1 senders may omit this field; providers then advance through the final record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub indexed_through_sequence: Option<u64>,
    pub records: Vec<SessionSearchRecord>,
}

impl ApplySearchRecordsRequest {
    /// Return a stable digest of canonical operation facts for conflicting-duplicate detection.
    ///
    /// # Panics
    ///
    /// Panics only if serializing this owned portable request unexpectedly fails.
    #[must_use]
    pub fn operation_digest_sha256(&self) -> String {
        let bytes = serde_json::to_vec(self).expect("serializing owned search batch cannot fail");
        hex::encode(Sha256::digest(bytes))
    }

    /// Validate record count, byte limits, identities, and monotonic checkpoint facts.
    ///
    /// # Errors
    ///
    /// Returns an error when the batch is oversized, or empty without an indexed-through sequence;
    /// identities are blank, oversized, or conflicting; record versions are unsupported; record
    /// byte accounting, source range, or chunk identity is inconsistent; text or serialized
    /// payload exceeds its aggregate bound; cumulative session text exceeds its bound; record
    /// sequences are not monotonic and within the declared generation; or the indexed-through
    /// sequence precedes the final record or exceeds the generation tail.
    #[allow(clippy::too_many_lines)]
    pub fn validate(&self) -> Result<(), ContractValidationError> {
        validate_nonempty_bounded("provider_id", &self.provider_id, MAX_CURSOR_BYTES)?;
        validate_nonempty_bounded("batch_id", &self.batch_id, MAX_CURSOR_BYTES)?;
        validate_nonempty_bounded(
            "generation_fingerprint",
            &self.generation.fingerprint,
            MAX_CURSOR_BYTES,
        )?;
        if self.records.is_empty() && self.indexed_through_sequence.is_none() {
            return Err(ContractValidationError::InvalidBatch(
                "records must not be empty unless the batch advances through excluded events",
            ));
        }
        if self.records.len() > MAX_INGEST_RECORDS {
            return Err(ContractValidationError::LimitExceeded {
                field: "records",
                actual: self.records.len(),
                maximum: MAX_INGEST_RECORDS,
            });
        }
        let mut text_bytes = 0usize;
        let mut previous = self.expected_previous_sequence;
        let mut identities = BTreeSet::new();
        for record in &self.records {
            if record.schema_version != CURRENT_SEARCH_RECORD_VERSION {
                return Err(ContractValidationError::InvalidBatch(
                    "record schema version is unsupported",
                ));
            }
            if record.locator.session_id != self.generation.session_id {
                return Err(ContractValidationError::InvalidBatch(
                    "record session differs from generation session",
                ));
            }
            validate_search_record(record)?;
            if !identities.insert(record.record_id.as_str()) {
                return Err(ContractValidationError::InvalidBatch(
                    "duplicate record identity in batch",
                ));
            }
            if previous.is_some_and(|sequence| record.locator.sequence < sequence) {
                return Err(ContractValidationError::InvalidBatch(
                    "record sequences must not move backward",
                ));
            }
            if self
                .generation
                .last_sequence
                .is_some_and(|tail| record.locator.sequence > tail)
            {
                return Err(ContractValidationError::InvalidBatch(
                    "record sequence exceeds declared generation tail",
                ));
            }
            previous = Some(record.locator.sequence);
            text_bytes = text_bytes.saturating_add(record.text.as_ref().map_or(0, String::len));
        }
        let final_record_sequence = self.records.last().map(|record| record.locator.sequence);
        if self
            .indexed_through_sequence
            .is_some_and(|sequence| final_record_sequence.is_some_and(|record| sequence < record))
        {
            return Err(ContractValidationError::InvalidBatch(
                "indexed-through sequence precedes final record",
            ));
        }
        if self.generation.last_sequence.is_some_and(|tail| {
            self.indexed_through_sequence
                .is_some_and(|sequence| sequence > tail)
        }) {
            return Err(ContractValidationError::InvalidBatch(
                "indexed-through sequence exceeds declared generation tail",
            ));
        }
        if text_bytes > MAX_INGEST_TEXT_BYTES {
            return Err(ContractValidationError::LimitExceeded {
                field: "record_text_bytes",
                actual: text_bytes,
                maximum: MAX_INGEST_TEXT_BYTES,
            });
        }
        let session_text_bytes = self
            .expected_previous_session_text_bytes
            .checked_add(u64::try_from(text_bytes).unwrap_or(u64::MAX))
            .ok_or_else(|| ContractValidationError::LimitExceeded {
                field: "session_text_bytes",
                actual: usize::MAX,
                maximum: usize::try_from(MAX_SESSION_INGEST_TEXT_BYTES).unwrap_or(usize::MAX),
            })?;
        if session_text_bytes > MAX_SESSION_INGEST_TEXT_BYTES {
            return Err(ContractValidationError::LimitExceeded {
                field: "session_text_bytes",
                actual: usize::try_from(session_text_bytes).unwrap_or(usize::MAX),
                maximum: usize::try_from(MAX_SESSION_INGEST_TEXT_BYTES).unwrap_or(usize::MAX),
            });
        }
        let payload_bytes = serde_json::to_vec(self)
            .map_err(|_| ContractValidationError::InvalidBatch("batch serialization failed"))?
            .len();
        if payload_bytes > MAX_INGEST_PAYLOAD_BYTES {
            return Err(ContractValidationError::LimitExceeded {
                field: "batch_payload_bytes",
                actual: payload_bytes,
                maximum: MAX_INGEST_PAYLOAD_BYTES,
            });
        }
        Ok(())
    }
}

/// Classify an ingestion delivery against a provider-persisted batch digest.
///
/// Providers persist the returned digest atomically with published derived records. This helper
/// defines duplicate semantics only; it does not provide storage, retention, replay, or durable
/// resume behavior.
#[must_use]
pub fn classify_batch_delivery(
    request: &ApplySearchRecordsRequest,
    persisted_digest: Option<&str>,
) -> BatchDeliveryClassification {
    let operation_digest = request.operation_digest_sha256();
    match persisted_digest {
        None => BatchDeliveryClassification::New { operation_digest },
        Some(existing) if existing == operation_digest => {
            BatchDeliveryClassification::Duplicate { operation_digest }
        }
        Some(_) => BatchDeliveryClassification::ConflictingDuplicate { operation_digest },
    }
}

/// Duplicate-delivery classification for one provider-owned batch identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchDeliveryClassification {
    /// No retained digest exists for this batch identity.
    New { operation_digest: String },
    /// The retained digest describes the same operation facts.
    Duplicate { operation_digest: String },
    /// The retained digest describes different operation facts for the same batch identity.
    ConflictingDuplicate { operation_digest: String },
}

/// Durable provider acknowledgment after idempotent batch publication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplySearchRecordsResponse {
    pub batch_id: String,
    pub outcome: ApplyBatchOutcome,
    /// Records applied by this delivery; zero for a duplicate.
    pub applied_records: usize,
    /// The request's `indexed_through_sequence`, or else its final record's sequence.
    pub indexed_through_sequence: u64,
}

/// Explicit duplicate-delivery outcome for one ingestion batch identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplyBatchOutcome {
    Applied,
    Duplicate,
    ConflictingDuplicate,
}

/// Remove one session's provider-owned derived records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveSessionSearchRequest {
    pub session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_generation_fingerprint: Option<String>,
}

/// Explicit provider-owned derived-state purge request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeSessionSearchRequest {
    pub provider_id: String,
    /// Exact token defined by the provider for this operation.
    pub confirmation: String,
}

/// Explicit provider-owned rebuild request.
///
/// Rebuild discards all current derived state and recreates an empty compatible index. Canonical
/// records must subsequently be supplied through bounded ingestion batches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RebuildSessionSearchRequest {
    pub provider_id: String,
    /// Exact token defined by the provider for this operation.
    pub confirmation: String,
}

/// Explicit complete historical-backfill selection.
///
/// The optional provider scopes the operation to one enabled provider. When absent, the daemon
/// snapshots every enabled provider that supports historical backfill and processes each through
/// bounded catalog and ingestion pages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompleteSessionSearchBackfillRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub session_ids: BTreeSet<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_timestamp_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_timestamp_ms: Option<u64>,
    /// Deadline for each bounded provider/catalog slice, not the whole operation.
    #[serde(default = "default_backfill_deadline_ms")]
    pub slice_deadline_ms: u64,
}

impl CompleteSessionSearchBackfillRequest {
    /// Validate portable selection and per-slice execution bounds.
    ///
    /// # Errors
    ///
    /// Returns an error when the optional provider identity, selected-session count, timestamp
    /// range, or per-slice deadline violates portable bounds.
    pub fn validate(&self) -> Result<(), ContractValidationError> {
        if let Some(provider_id) = &self.provider_id {
            validate_nonempty_bounded("provider_id", provider_id, MAX_FILTER_VALUE_BYTES)?;
        }
        if self.session_ids.len() > MAX_BACKFILL_SESSIONS {
            return Err(ContractValidationError::LimitExceeded {
                field: "session_ids",
                actual: self.session_ids.len(),
                maximum: MAX_BACKFILL_SESSIONS,
            });
        }
        if self.slice_deadline_ms == 0 || self.slice_deadline_ms > MAX_BACKFILL_DEADLINE_MS {
            return Err(ContractValidationError::LimitExceeded {
                field: "slice_deadline_ms",
                actual: usize::try_from(self.slice_deadline_ms).unwrap_or(usize::MAX),
                maximum: usize::try_from(MAX_BACKFILL_DEADLINE_MS).unwrap_or(usize::MAX),
            });
        }
        if self
            .after_timestamp_ms
            .zip(self.before_timestamp_ms)
            .is_some_and(|(after, before)| after > before)
        {
            return Err(ContractValidationError::InvalidFilter(
                "after timestamp must not exceed before timestamp",
            ));
        }
        Ok(())
    }
}

/// Stable continuation point for bounded catalog-wide historical backfill selection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchBackfillCursor {
    pub updated_at_ms: u64,
    pub session_id: SessionId,
}

/// Explicit daemon-owned historical backfill request.
///
/// Selects a bounded catalog slice filtered by the session set (empty matches every session) and
/// the inclusive bounds on each summary's update time. Unknown session IDs are ignored. Providers
/// receive only projected records through the ordinary typed ingestion operation; they never
/// receive canonical storage access.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackfillSessionSearchRequest {
    pub provider_id: String,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub session_ids: BTreeSet<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_timestamp_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_timestamp_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<SessionSearchBackfillCursor>,
    #[serde(default = "default_backfill_deadline_ms")]
    pub deadline_ms: u64,
}

const fn default_backfill_deadline_ms() -> u64 {
    30_000
}

impl BackfillSessionSearchRequest {
    /// Validate portable selection and execution bounds.
    ///
    /// # Errors
    ///
    /// Returns an error when the selected-session count or deadline exceeds portable bounds, a
    /// timestamp range is reversed, or the provider identity is empty or oversized.
    pub fn validate(&self) -> Result<(), ContractValidationError> {
        validate_nonempty_bounded("provider_id", &self.provider_id, MAX_FILTER_VALUE_BYTES)?;
        if self.session_ids.len() > MAX_BACKFILL_SESSIONS {
            return Err(ContractValidationError::LimitExceeded {
                field: "session_ids",
                actual: self.session_ids.len(),
                maximum: MAX_BACKFILL_SESSIONS,
            });
        }
        if self.deadline_ms == 0 || self.deadline_ms > MAX_BACKFILL_DEADLINE_MS {
            return Err(ContractValidationError::LimitExceeded {
                field: "deadline_ms",
                actual: usize::try_from(self.deadline_ms).unwrap_or(usize::MAX),
                maximum: usize::try_from(MAX_BACKFILL_DEADLINE_MS).unwrap_or(usize::MAX),
            });
        }
        if self
            .after_timestamp_ms
            .zip(self.before_timestamp_ms)
            .is_some_and(|(after, before)| after > before)
        {
            return Err(ContractValidationError::InvalidFilter(
                "after timestamp must not exceed before timestamp",
            ));
        }
        Ok(())
    }
}

/// Terminal outcome for one selected canonical session in explicit historical backfill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionSearchBackfillOutcome {
    Complete,
    Incomplete,
    Failed,
}

/// Bounded progress result for one selected canonical session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchBackfillSessionResult {
    pub session_id: SessionId,
    pub outcome: SessionSearchBackfillOutcome,
    /// Batches that this request is known to have applied, also when the session failed or the
    /// deadline interrupted ingestion after them.
    pub batches_applied: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub indexed_through_sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_tail_sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<SessionSearchServiceError>,
}

/// Bounded live progress for one explicit complete historical-backfill operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompleteSessionSearchBackfillProgress {
    pub provider_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_provider_id: Option<String>,
    pub catalog_revision_started: u64,
    pub convergence_pass: usize,
    pub providers_completed: usize,
    /// Sessions selected from bounded catalog pages during this convergence pass, counted once per
    /// provider like the counters below.
    #[serde(default)]
    pub selected_sessions: usize,
    /// Selected sessions that reached a complete, incomplete, or failed result.
    #[serde(default)]
    pub visited_sessions: usize,
    #[serde(default)]
    pub completed_sessions: usize,
    #[serde(default)]
    pub incomplete_sessions: usize,
    #[serde(default)]
    pub failed_sessions: usize,
    /// Bounded per-provider progress and failure summaries for this convergence pass.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<CompleteSessionSearchBackfillProviderResult>,
}

impl CompleteSessionSearchBackfillProgress {
    /// Validate bounded provider identities and monotonic aggregate progress.
    ///
    /// # Errors
    ///
    /// Returns an error when provider identity/count or progress counters violate portable bounds,
    /// counters or totals are inconsistent, or a provider summary is invalid.
    pub fn validate(&self) -> Result<(), ContractValidationError> {
        validate_complete_provider_ids(&self.provider_ids)?;
        if let Some(current) = &self.current_provider_id {
            validate_nonempty_bounded("current_provider_id", current, MAX_FILTER_VALUE_BYTES)?;
            if !self.provider_ids.contains(current) {
                return Err(ContractValidationError::InvalidFilter(
                    "current provider is not in the snapshotted provider set",
                ));
            }
        }
        if self.convergence_pass == 0
            || self.convergence_pass > MAX_COMPLETE_BACKFILL_CONVERGENCE_PASSES
            || self.providers_completed > self.provider_ids.len()
            || self.providers.len() > self.provider_ids.len()
            || self.providers_completed > self.providers.len()
            || self
                .completed_sessions
                .saturating_add(self.incomplete_sessions)
                .saturating_add(self.failed_sessions)
                != self.visited_sessions
            || self.visited_sessions > self.selected_sessions
        {
            return Err(ContractValidationError::InvalidFilter(
                "complete backfill progress counters are inconsistent",
            ));
        }
        let mut seen = BTreeSet::new();
        let mut selected_sessions = 0usize;
        let mut visited_sessions = 0usize;
        let mut completed_sessions = 0usize;
        let mut incomplete_sessions = 0usize;
        let mut failed_sessions = 0usize;
        for provider in &self.providers {
            provider.validate()?;
            if !self.provider_ids.contains(&provider.provider_id)
                || !seen.insert(provider.provider_id.as_str())
            {
                return Err(ContractValidationError::InvalidFilter(
                    "complete backfill progress providers do not match the snapshot",
                ));
            }
            selected_sessions = selected_sessions.saturating_add(provider.selected_sessions);
            visited_sessions = visited_sessions.saturating_add(
                provider
                    .completed_sessions
                    .saturating_add(provider.incomplete_sessions)
                    .saturating_add(provider.failed_sessions),
            );
            completed_sessions = completed_sessions.saturating_add(provider.completed_sessions);
            incomplete_sessions = incomplete_sessions.saturating_add(provider.incomplete_sessions);
            failed_sessions = failed_sessions.saturating_add(provider.failed_sessions);
        }
        if selected_sessions != self.selected_sessions
            || visited_sessions != self.visited_sessions
            || completed_sessions != self.completed_sessions
            || incomplete_sessions != self.incomplete_sessions
            || failed_sessions != self.failed_sessions
        {
            return Err(ContractValidationError::InvalidFilter(
                "complete backfill progress totals do not match provider summaries",
            ));
        }
        Ok(())
    }
}

/// Maximum issue summaries per provider, and sample session IDs per summary, in complete backfill
/// aggregates.
pub const MAX_COMPLETE_BACKFILL_ISSUE_SAMPLES: usize = 8;

/// Stable categorized issue summary retained by aggregate backfill state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompleteSessionSearchBackfillIssueSummary {
    pub code: SearchErrorCode,
    /// Number of session failures recorded with this code.
    pub count: usize,
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sample_session_ids: Vec<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_message: Option<String>,
}

/// Aggregate for one provider in complete historical backfill; partial when reported as progress.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompleteSessionSearchBackfillProviderResult {
    pub provider_id: String,
    pub selected_sessions: usize,
    pub completed_sessions: usize,
    pub incomplete_sessions: usize,
    pub failed_sessions: usize,
    /// Number of bounded backfill slices that returned a response.
    pub catalog_pages: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<CompleteSessionSearchBackfillIssueSummary>,
    /// Provider-level failure, as opposed to the per-session failures summarized in `issues`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<SessionSearchServiceError>,
}

impl CompleteSessionSearchBackfillProviderResult {
    /// Validate bounded identity, counts, and failure summary.
    ///
    /// # Errors
    ///
    /// Returns an error when the provider identity is blank or oversized, counts are inconsistent,
    /// there are too many issue summaries or sample IDs, or public text exceeds portable bounds.
    pub fn validate(&self) -> Result<(), ContractValidationError> {
        validate_nonempty_bounded("provider_id", &self.provider_id, MAX_FILTER_VALUE_BYTES)?;
        if self
            .completed_sessions
            .saturating_add(self.incomplete_sessions)
            .saturating_add(self.failed_sessions)
            > self.selected_sessions
            || (self.catalog_pages == 0 && self.selected_sessions > 0)
        {
            return Err(ContractValidationError::InvalidFilter(
                "complete backfill provider counts are inconsistent",
            ));
        }
        if self.issues.len() > MAX_COMPLETE_BACKFILL_ISSUE_SAMPLES {
            return Err(ContractValidationError::LimitExceeded {
                field: "provider_issue_summaries",
                actual: self.issues.len(),
                maximum: MAX_COMPLETE_BACKFILL_ISSUE_SAMPLES,
            });
        }
        for issue in &self.issues {
            if issue.count == 0
                || issue.sample_session_ids.len() > MAX_COMPLETE_BACKFILL_ISSUE_SAMPLES
                || issue
                    .sample_message
                    .as_ref()
                    .is_some_and(|message| message.len() > MAX_HIT_PREVIEW_BYTES)
            {
                return Err(ContractValidationError::InvalidFilter(
                    "complete backfill issue summary exceeds portable bounds",
                ));
            }
        }
        if let Some(error) = &self.error
            && error.message.len() > MAX_HIT_PREVIEW_BYTES
        {
            return Err(ContractValidationError::LimitExceeded {
                field: "provider_error_message",
                actual: error.message.len(),
                maximum: MAX_HIT_PREVIEW_BYTES,
            });
        }
        Ok(())
    }
}

/// Terminal response for one explicit complete historical-backfill operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompleteSessionSearchBackfillResponse {
    pub provider_ids: Vec<String>,
    pub catalog_revision_started: u64,
    pub catalog_revision_completed: u64,
    pub convergence_passes: usize,
    pub cancelled: bool,
    pub providers: Vec<CompleteSessionSearchBackfillProviderResult>,
}

impl CompleteSessionSearchBackfillResponse {
    /// Validate bounded provider aggregates and convergence metadata.
    ///
    /// # Errors
    ///
    /// Returns an error when provider identities, counts, or convergence facts are inconsistent.
    pub fn validate(&self) -> Result<(), ContractValidationError> {
        validate_complete_provider_ids(&self.provider_ids)?;
        if self.providers.len() > self.provider_ids.len()
            || self.convergence_passes == 0
            || self.convergence_passes > MAX_COMPLETE_BACKFILL_CONVERGENCE_PASSES
        {
            return Err(ContractValidationError::InvalidFilter(
                "complete backfill aggregate bounds are inconsistent",
            ));
        }
        let mut seen = BTreeSet::new();
        for provider in &self.providers {
            provider.validate()?;
            if !self.provider_ids.contains(&provider.provider_id)
                || !seen.insert(provider.provider_id.as_str())
            {
                return Err(ContractValidationError::InvalidFilter(
                    "complete backfill provider aggregates do not match the snapshot",
                ));
            }
        }
        Ok(())
    }
}

fn validate_complete_provider_ids(provider_ids: &[String]) -> Result<(), ContractValidationError> {
    if provider_ids.is_empty() || provider_ids.len() > MAX_COMPLETE_BACKFILL_PROVIDERS {
        return Err(ContractValidationError::LimitExceeded {
            field: "provider_ids",
            actual: provider_ids.len(),
            maximum: MAX_COMPLETE_BACKFILL_PROVIDERS,
        });
    }
    let mut seen = BTreeSet::new();
    for provider_id in provider_ids {
        validate_nonempty_bounded("provider_id", provider_id, MAX_FILTER_VALUE_BYTES)?;
        if !seen.insert(provider_id.as_str()) {
            return Err(ContractValidationError::InvalidFilter(
                "complete backfill provider identities must be unique",
            ));
        }
    }
    Ok(())
}

/// Portable summary of one explicit bounded historical backfill request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchBackfillResponse {
    pub provider_id: String,
    pub selected_sessions: usize,
    /// Whether additional matching catalog sessions were omitted by the portable selection bound.
    pub selection_truncated: bool,
    /// Stable cursor for a follow-up request. Normally set when more matches remain. When
    /// `deadline_reached`, it instead marks the last completed session of this slice, or repeats
    /// the request's cursor, so it can be absent while work remains.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<SessionSearchBackfillCursor>,
    pub completed_sessions: usize,
    /// Incomplete sessions, including selected sessions that were never visited.
    pub incomplete_sessions: usize,
    pub failed_sessions: usize,
    /// Whether the deadline passed, or the slice otherwise stopped before visiting every selected
    /// session (after cancellation or an incomplete session).
    pub deadline_reached: bool,
    pub elapsed_ms: u64,
    pub sessions: Vec<SessionSearchBackfillSessionResult>,
    pub status: SessionSearchStatus,
}

/// Lifecycle state for one addressable historical backfill operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionSearchBackfillOperationState {
    Running,
    CancellationRequested,
    /// The operation returned a response. An incremental backfill may still report failed or
    /// incomplete sessions.
    Completed,
    /// A complete backfill finished with provider errors or failed or incomplete sessions.
    NeedsAttention,
    Cancelled,
    Failed,
}

/// Bounded status for one daemon-owned historical backfill operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchBackfillOperationStatus {
    pub operation_id: String,
    /// Selected provider, or `all-enabled-providers` for an unscoped complete backfill.
    pub provider_id: String,
    /// Monotonic in-process revision for race-free bounded waiting.
    ///
    /// This is notification state only; it does not promise durable or reconnect-safe resume.
    pub revision: u64,
    pub state: SessionSearchBackfillOperationState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<SessionSearchBackfillResponse>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub complete_progress: Option<CompleteSessionSearchBackfillProgress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub complete_response: Option<CompleteSessionSearchBackfillResponse>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<SessionSearchServiceError>,
}

/// Acknowledgment that an addressable historical backfill was started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartSessionSearchBackfillResponse {
    pub operation_id: String,
    /// Selected provider, or `all-enabled-providers` for an unscoped complete backfill.
    pub provider_id: String,
}

/// Portable summary of an explicit provider maintenance operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchMaintenanceResponse {
    pub provider_id: String,
    pub operation: String,
    pub status: SessionSearchStatus,
}

/// Durable acknowledgment that a provider-owned rebuild completed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RebuildSessionSearchResponse {
    pub provider_id: String,
    pub record_schema_version: u16,
    pub normalization_version: u16,
    pub policy_version: u16,
}

/// Typed session-search error carried in failure reports, backfill results, and operation status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchServiceError {
    pub code: SearchErrorCode,
    pub message: String,
    pub retryable: bool,
}

/// Normalized session-search provider error classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchErrorCode {
    ProviderUnavailable,
    MigrationRequired,
    UnsupportedQuery,
    InvalidRequest,
    DeadlineExceeded,
    Cancelled,
    StaleIndex,
    QuotaExceeded,
    CorruptIndex,
    FutureVersion,
    ConflictingDuplicate,
    Internal,
}

fn validate_search_record(record: &SessionSearchRecord) -> Result<(), ContractValidationError> {
    validate_nonempty_bounded("record_id", &record.record_id, MAX_CURSOR_BYTES)?;
    if record.locator.record_id.as_deref() != Some(record.record_id.as_str()) {
        return Err(ContractValidationError::InvalidBatch(
            "record identity differs from locator identity",
        ));
    }
    if record.normalization_version != CURRENT_NORMALIZATION_VERSION
        || record.policy_version != CURRENT_SEARCH_POLICY_VERSION
    {
        return Err(ContractValidationError::InvalidBatch(
            "record normalization or policy version is unsupported",
        ));
    }
    let text_bytes = record.text.as_ref().map_or(0, String::len);
    if record.indexed_bytes != u64::try_from(text_bytes).unwrap_or(u64::MAX)
        || record.indexed_bytes > record.normalized_bytes
        || (!record.truncated && record.indexed_bytes < record.normalized_bytes)
    {
        return Err(ContractValidationError::InvalidBatch(
            "record byte accounting is inconsistent",
        ));
    }
    match (record.source_range_start, record.source_range_end) {
        (Some(start), Some(end)) if start <= end && end <= record.source_bytes => {}
        (None, None) => {}
        _ => {
            return Err(ContractValidationError::InvalidBatch(
                "record source range is inconsistent",
            ));
        }
    }
    match (record.chunk_ordinal, record.chunk_count) {
        (Some(ordinal), Some(count)) if count > 0 && ordinal < count => {}
        (None, None) => {}
        _ => {
            return Err(ContractValidationError::InvalidBatch(
                "record chunk identity is inconsistent",
            ));
        }
    }
    Ok(())
}

fn validate_nonempty_bounded(
    field: &'static str,
    value: &str,
    maximum: usize,
) -> Result<(), ContractValidationError> {
    if value.trim().is_empty() {
        return Err(ContractValidationError::EmptyField(field));
    }
    if value.len() > maximum {
        return Err(ContractValidationError::LimitExceeded {
            field,
            actual: value.len(),
            maximum,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexed_history_candidate_preserves_exact_locator_and_whole_preview() {
        let mut hit = SessionSearchHit {
            locator: SessionSearchLocator {
                session_id: SessionId::new(),
                sequence: 17,
                record_id: Some("record-2".into()),
            },
            content_kind: SearchContentKind::UserMessage,
            matched_field: SearchField::Text,
            provider_id: "indexed-history".into(),
            provider_rank: 1,
            provider_score: None,
            preview: Some("original indexed excerpt".into()),
            preview_truncated: false,
        };
        let candidate = hit.judgement_context_candidate().expect("whole hit");
        assert_eq!(
            candidate.source,
            bcode_session_models::JudgementContextSource::History
        );
        assert_eq!(candidate.snippet, hit.preview.as_deref().expect("preview"));
        let provenance: (String, SessionSearchLocator, SearchContentKind, SearchField) =
            serde_json::from_str(&candidate.provenance).expect("exact provenance");
        assert_eq!(provenance.0, hit.provider_id);
        assert_eq!(provenance.1, hit.locator);
        assert_eq!(provenance.2, hit.content_kind);
        assert_eq!(provenance.3, hit.matched_field);
        let original = hit.clone();
        assert_eq!(
            candidate,
            hit.judgement_context_candidate().expect("stable candidate")
        );
        hit.locator.sequence += 1;
        assert_ne!(
            candidate.id,
            hit.judgement_context_candidate()
                .expect("different locator")
                .id
        );
        hit = original;
        hit.preview_truncated = true;
        assert!(hit.judgement_context_candidate().is_none());
        hit.preview_truncated = false;
        hit.preview = Some("x".repeat(2049));
        assert!(hit.judgement_context_candidate().is_none());
        hit.preview = None;
        assert!(hit.judgement_context_candidate().is_none());
    }

    #[test]
    fn chunk_identity_requires_a_bounded_ordinal_and_count_pair() {
        let mut record = SessionSearchRecord {
            schema_version: CURRENT_SEARCH_RECORD_VERSION,
            record_id: "chunk-0".to_owned(),
            locator: SessionSearchLocator {
                session_id: SessionId::new(),
                sequence: 1,
                record_id: Some("chunk-0".to_owned()),
            },
            timestamp_ms: 1,
            content_kind: SearchContentKind::ShellOutput,
            field: Some(SearchField::Text),
            text: Some("chunk".to_owned()),
            attributes: BTreeMap::new(),
            source_bytes: 10,
            normalized_bytes: 5,
            indexed_bytes: 5,
            truncated: true,
            source_range_start: Some(0),
            source_range_end: Some(5),
            chunk_ordinal: Some(0),
            chunk_count: Some(2),
            normalization_version: CURRENT_NORMALIZATION_VERSION,
            policy_version: CURRENT_SEARCH_POLICY_VERSION,
        };
        assert!(validate_search_record(&record).is_ok());
        record.chunk_ordinal = Some(2);
        assert!(validate_search_record(&record).is_err());
        record.chunk_ordinal = None;
        assert!(validate_search_record(&record).is_err());
    }

    fn text_query(text: &str) -> SessionSearchQuery {
        SessionSearchQuery::Text {
            text: text.to_owned(),
            mode: TextMatchMode::Terms,
            fields: BTreeSet::new(),
        }
    }

    #[test]
    fn complete_backfill_contracts_round_trip_and_reject_inconsistent_bounds() {
        let progress = CompleteSessionSearchBackfillProgress {
            provider_ids: vec!["provider.a".to_owned(), "provider.b".to_owned()],
            current_provider_id: Some("provider.b".to_owned()),
            catalog_revision_started: 7,
            convergence_pass: 2,
            providers_completed: 1,
            selected_sessions: 3,
            visited_sessions: 3,
            completed_sessions: 2,
            incomplete_sessions: 1,
            failed_sessions: 0,
            providers: vec![
                CompleteSessionSearchBackfillProviderResult {
                    provider_id: "provider.a".to_owned(),
                    selected_sessions: 2,
                    completed_sessions: 2,
                    incomplete_sessions: 0,
                    failed_sessions: 0,
                    catalog_pages: 1,
                    issues: Vec::new(),
                    error: None,
                },
                CompleteSessionSearchBackfillProviderResult {
                    provider_id: "provider.b".to_owned(),
                    selected_sessions: 1,
                    completed_sessions: 0,
                    incomplete_sessions: 1,
                    failed_sessions: 0,
                    catalog_pages: 1,
                    issues: Vec::new(),
                    error: None,
                },
            ],
        };
        progress.validate().expect("valid progress");
        let encoded = serde_json::to_value(&progress).expect("progress encodes");
        let decoded: CompleteSessionSearchBackfillProgress =
            serde_json::from_value(encoded).expect("progress decodes");
        assert_eq!(decoded, progress);

        let mut mismatched = progress.clone();
        mismatched.visited_sessions = mismatched.visited_sessions.saturating_add(1);
        assert!(matches!(
            mismatched.validate(),
            Err(ContractValidationError::InvalidFilter(_))
        ));

        let response = CompleteSessionSearchBackfillResponse {
            provider_ids: progress.provider_ids.clone(),
            catalog_revision_started: 7,
            catalog_revision_completed: 8,
            convergence_passes: 2,
            cancelled: false,
            providers: vec![CompleteSessionSearchBackfillProviderResult {
                provider_id: "provider.a".to_owned(),
                selected_sessions: 1,
                completed_sessions: 1,
                incomplete_sessions: 0,
                failed_sessions: 0,
                catalog_pages: 1,
                issues: Vec::new(),
                error: None,
            }],
        };
        response.validate().expect("valid response");
        let encoded = serde_json::to_value(&response).expect("response encodes");
        let decoded: CompleteSessionSearchBackfillResponse =
            serde_json::from_value(encoded).expect("response decodes");
        assert_eq!(decoded, response);

        let mut invalid = progress;
        invalid.providers_completed = 3;
        assert!(invalid.validate().is_err());
        let mut duplicate = response;
        duplicate.provider_ids = vec!["provider.a".to_owned(), "provider.a".to_owned()];
        assert!(duplicate.validate().is_err());
    }

    #[test]
    fn backfill_request_enforces_selection_and_deadline_bounds() {
        let request = BackfillSessionSearchRequest {
            provider_id: "bcode.example-search".to_owned(),
            session_ids: BTreeSet::new(),
            after_timestamp_ms: Some(10),
            before_timestamp_ms: Some(20),
            cursor: None,
            deadline_ms: 30_000,
        };
        request.validate().expect("valid bounded backfill");

        let mut too_many = request.clone();
        too_many.session_ids = (0..=MAX_BACKFILL_SESSIONS)
            .map(|_| SessionId::new())
            .collect();
        assert!(matches!(
            too_many.validate(),
            Err(ContractValidationError::LimitExceeded {
                field: "session_ids",
                ..
            })
        ));

        let mut reversed = request.clone();
        reversed.after_timestamp_ms = Some(21);
        assert!(matches!(
            reversed.validate(),
            Err(ContractValidationError::InvalidFilter(_))
        ));

        let mut unbounded = request;
        unbounded.deadline_ms = MAX_BACKFILL_DEADLINE_MS + 1;
        assert!(matches!(
            unbounded.validate(),
            Err(ContractValidationError::LimitExceeded {
                field: "deadline_ms",
                ..
            })
        ));
    }

    #[test]
    fn request_round_trips_and_validates_without_backend_types() {
        let request = SessionSearchRequest {
            query: SessionSearchQuery::And {
                clauses: vec![
                    text_query("database locked"),
                    SessionSearchQuery::Not {
                        clause: Box::new(text_query("unrelated")),
                    },
                ],
            },
            filters: SessionSearchFilters {
                content_kinds: [SearchContentKind::UserMessage, SearchContentKind::ToolError]
                    .into_iter()
                    .collect(),
                ..SessionSearchFilters::default()
            },
            sort: SessionSearchSort::NewestFirst,
            limit: 20,
            cursor: None,
            deadline_ms: Some(1_000),
        };
        request.validate().expect("valid request");
        let encoded = serde_json::to_vec(&request).expect("encode request");
        let decoded: SessionSearchRequest =
            serde_json::from_slice(&encoded).expect("decode request");
        assert_eq!(decoded, request);
    }

    #[test]
    fn unsupported_query_features_remain_explicit_capabilities() {
        let capabilities = SessionSearchCapabilities {
            provider_id: "bcode.example-search".to_owned(),
            execution: SearchExecutionKind::Indexed,
            content_kinds: std::iter::once(SearchContentKind::UserMessage).collect(),
            features: [SearchFeature::Terms, SearchFeature::Phrase]
                .into_iter()
                .collect(),
            max_hits: 100,
            max_batch_records: 128,
            max_batch_text_bytes: 1_048_576,
        };
        assert!(!capabilities.features.contains(&SearchFeature::Regex));
        assert!(!capabilities.features.contains(&SearchFeature::Fuzzy));
    }

    #[test]
    fn batch_validation_rejects_conflicting_duplicate_identity() {
        let session_id = SessionId::new();
        let record = SessionSearchRecord {
            schema_version: CURRENT_SEARCH_RECORD_VERSION,
            record_id: "record-1".to_owned(),
            locator: SessionSearchLocator {
                session_id,
                sequence: 1,
                record_id: Some("record-1".to_owned()),
            },
            timestamp_ms: 1,
            content_kind: SearchContentKind::UserMessage,
            field: Some(SearchField::Text),
            text: Some("hello".to_owned()),
            attributes: BTreeMap::new(),
            source_bytes: 5,
            normalized_bytes: 5,
            indexed_bytes: 5,
            truncated: false,
            source_range_start: Some(0),
            source_range_end: Some(5),
            chunk_ordinal: None,
            chunk_count: None,
            normalization_version: 1,
            policy_version: 1,
        };
        let request = ApplySearchRecordsRequest {
            provider_id: "provider".to_owned(),
            batch_id: "batch-1".to_owned(),
            generation: SearchCanonicalGeneration {
                session_id,
                fingerprint: "generation".to_owned(),
                last_sequence: Some(2),
            },
            expected_previous_sequence: Some(0),
            expected_previous_session_text_bytes: 0,
            indexed_through_sequence: None,
            records: vec![
                record.clone(),
                SessionSearchRecord {
                    locator: SessionSearchLocator {
                        sequence: 2,
                        ..record.locator.clone()
                    },
                    ..record
                },
            ],
        };
        assert!(matches!(
            request.validate(),
            Err(ContractValidationError::InvalidBatch(
                "duplicate record identity in batch"
            ))
        ));
    }

    #[test]
    fn batch_validation_allows_distinct_records_at_one_canonical_sequence() {
        let session_id = SessionId::new();
        let record = SessionSearchRecord {
            schema_version: CURRENT_SEARCH_RECORD_VERSION,
            record_id: "1:reasoning-0-0:0".to_owned(),
            locator: SessionSearchLocator {
                session_id,
                sequence: 1,
                record_id: Some("1:reasoning-0-0:0".to_owned()),
            },
            timestamp_ms: 1,
            content_kind: SearchContentKind::AssistantReasoning,
            field: Some(SearchField::Text),
            text: Some("first".to_owned()),
            attributes: BTreeMap::new(),
            source_bytes: 5,
            normalized_bytes: 5,
            indexed_bytes: 5,
            truncated: false,
            source_range_start: Some(0),
            source_range_end: Some(5),
            chunk_ordinal: None,
            chunk_count: None,
            normalization_version: CURRENT_NORMALIZATION_VERSION,
            policy_version: CURRENT_SEARCH_POLICY_VERSION,
        };
        let request = ApplySearchRecordsRequest {
            provider_id: "provider".to_owned(),
            batch_id: "batch".to_owned(),
            generation: SearchCanonicalGeneration {
                session_id,
                fingerprint: "generation".to_owned(),
                last_sequence: Some(1),
            },
            expected_previous_sequence: None,
            expected_previous_session_text_bytes: 0,
            indexed_through_sequence: None,
            records: vec![
                record.clone(),
                SessionSearchRecord {
                    record_id: "1:reasoning-0-1:0".to_owned(),
                    locator: SessionSearchLocator {
                        record_id: Some("1:reasoning-0-1:0".to_owned()),
                        ..record.locator.clone()
                    },
                    ..record
                },
            ],
        };
        assert_eq!(request.validate(), Ok(()));
    }

    #[test]
    fn capability_negotiation_rejects_unsupported_features_and_content() {
        let capabilities = SessionSearchCapabilities {
            provider_id: "provider".to_owned(),
            execution: SearchExecutionKind::Indexed,
            content_kinds: std::iter::once(SearchContentKind::UserMessage).collect(),
            features: [
                SearchFeature::Terms,
                SearchFeature::StructuredFilters,
                SearchFeature::RelevanceSort,
            ]
            .into_iter()
            .collect(),
            max_hits: 20,
            max_batch_records: 20,
            max_batch_text_bytes: 1024,
        };
        let request = SessionSearchRequest {
            query: SessionSearchQuery::Text {
                text: "needle".to_owned(),
                mode: TextMatchMode::Regex,
                fields: BTreeSet::new(),
            },
            filters: SessionSearchFilters {
                content_kinds: std::iter::once(SearchContentKind::ToolOutput).collect(),
                ..SessionSearchFilters::default()
            },
            sort: SessionSearchSort::ProviderRelevance,
            limit: 10,
            cursor: None,
            deadline_ms: None,
        };
        assert!(matches!(
            capabilities.supports_request(&request),
            Err(ContractValidationError::InvalidProjection(
                "provider does not support all requested query features"
            ))
        ));

        let mut supported = capabilities;
        supported.features.insert(SearchFeature::Regex);
        assert!(matches!(
            supported.supports_request(&request),
            Err(ContractValidationError::InvalidProjection(
                "provider does not cover all requested content kinds"
            ))
        ));
    }

    #[test]
    fn aggregation_is_stable_deduplicated_and_partial_on_failure() {
        let session_id = SessionId::new();
        let hit = |provider_id: &str, sequence: u64, rank: u32| SessionSearchHit {
            locator: SessionSearchLocator {
                session_id,
                sequence,
                record_id: Some(format!("record-{sequence}")),
            },
            content_kind: SearchContentKind::UserMessage,
            matched_field: SearchField::Text,
            provider_id: provider_id.to_owned(),
            provider_rank: rank,
            provider_score: None,
            preview: None,
            preview_truncated: false,
        };
        let contribution =
            |provider_id: &str, hits: Vec<SessionSearchHit>| FederatedProviderContribution {
                report: FederatedProviderReport {
                    provider_id: provider_id.to_owned(),
                    outcome: ProviderSearchOutcome::Complete,
                    elapsed_ms: 1,
                    query_complete: true,
                    coverage_complete: true,
                    next_cursor: None,
                    searched_content: vec![SearchContentKind::UserMessage],
                    excluded_content: Vec::new(),
                    indexed_sessions: None,
                    progress: None,
                    omissions: Vec::new(),
                },
                hits,
            };
        let response = aggregate_federated_search(
            vec![
                contribution(
                    "b-provider",
                    vec![hit("b-provider", 1, 0), hit("b-provider", 2, 1)],
                ),
                contribution("a-provider", vec![hit("a-provider", 1, 0)]),
            ],
            vec![planning_failure(
                "c-provider".to_owned(),
                SearchErrorCode::DeadlineExceeded,
                "deadline exceeded",
            )],
        );
        assert_eq!(response.providers[0].provider_id, "a-provider");
        assert_eq!(response.hits.len(), 2);
        assert_eq!(response.hits[0].provider_id, "a-provider");
        assert_eq!(response.hits[1].locator.sequence, 2);
        assert!(!response.query_complete);
        assert!(!response.coverage_complete);
        assert_eq!(response.failures[0].plugin_id, "c-provider");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn explicit_routes_support_fallback_parallel_and_disjoint_selection() {
        let request = SessionSearchRequest {
            query: text_query("needle"),
            filters: SessionSearchFilters {
                content_kinds: [
                    SearchContentKind::UserMessage,
                    SearchContentKind::ShellOutput,
                ]
                .into_iter()
                .collect(),
                ..SessionSearchFilters::default()
            },
            sort: SessionSearchSort::ProviderRelevance,
            limit: 10,
            cursor: None,
            deadline_ms: None,
        };
        let make_provider =
            |id: &str, content: BTreeSet<SearchContentKind>| SessionSearchProviderInfo {
                plugin_id: id.to_owned(),
                capabilities: SessionSearchCapabilities {
                    provider_id: id.to_owned(),
                    execution: SearchExecutionKind::Indexed,
                    content_kinds: content,
                    features: [
                        SearchFeature::Terms,
                        SearchFeature::StructuredFilters,
                        SearchFeature::RelevanceSort,
                    ]
                    .into_iter()
                    .collect(),
                    max_hits: 20,
                    max_batch_records: 20,
                    max_batch_text_bytes: 1024,
                },
                status: SessionSearchStatus {
                    provider_id: id.to_owned(),
                    state: SearchProviderState::Ready,
                    record_schema_version: CURRENT_SEARCH_RECORD_VERSION,
                    normalization_version: CURRENT_NORMALIZATION_VERSION,
                    policy_version: CURRENT_SEARCH_POLICY_VERSION,
                    index_bytes: 0,
                    quota_bytes: 1024,
                    document_count: 0,
                    pending_sessions: 0,
                    coverage: Vec::new(),
                    degraded_reason: None,
                },
            };
        let discovery = ListSessionSearchProvidersResponse {
            providers: vec![
                make_provider(
                    "fallback",
                    std::iter::once(SearchContentKind::UserMessage).collect(),
                ),
                make_provider(
                    "parallel",
                    std::iter::once(SearchContentKind::UserMessage).collect(),
                ),
                make_provider(
                    "shell",
                    std::iter::once(SearchContentKind::ShellOutput).collect(),
                ),
            ],
            failures: Vec::new(),
        };
        let routes = vec![
            SessionSearchContentRoute {
                content_kinds: std::iter::once(SearchContentKind::UserMessage).collect(),
                mode: SessionSearchRouteMode::Fallback,
                provider_ids: vec!["missing".to_owned(), "fallback".to_owned()],
            },
            SessionSearchContentRoute {
                content_kinds: std::iter::once(SearchContentKind::UserMessage).collect(),
                mode: SessionSearchRouteMode::Parallel,
                provider_ids: vec!["parallel".to_owned()],
            },
            SessionSearchContentRoute {
                content_kinds: std::iter::once(SearchContentKind::ShellOutput).collect(),
                mode: SessionSearchRouteMode::Disjoint,
                provider_ids: vec!["shell".to_owned()],
            },
        ];
        let plan = plan_session_search_with_policy_and_routes(
            &request,
            discovery,
            &SessionSearchPlanPolicy {
                execution_class: SessionSearchExecutionClass::Deep,
                ..SessionSearchPlanPolicy::default()
            },
            &routes,
        );
        assert_eq!(
            plan.providers
                .iter()
                .map(|provider| provider.plugin_id.as_str())
                .collect::<Vec<_>>(),
            vec!["fallback", "parallel", "shell"]
        );
        assert!(
            plan.failures
                .iter()
                .any(|failure| failure.plugin_id == "missing")
        );
    }

    fn ready_provider(
        id: &str,
        execution: SearchExecutionKind,
        content: &[SearchContentKind],
    ) -> SessionSearchProviderInfo {
        SessionSearchProviderInfo {
            plugin_id: id.to_owned(),
            capabilities: SessionSearchCapabilities {
                provider_id: id.to_owned(),
                execution,
                content_kinds: content.iter().copied().collect(),
                features: BTreeSet::from([
                    SearchFeature::Terms,
                    SearchFeature::StructuredFilters,
                    SearchFeature::RelevanceSort,
                ]),
                max_hits: 20,
                max_batch_records: 20,
                max_batch_text_bytes: 1024,
            },
            status: SessionSearchStatus {
                provider_id: id.to_owned(),
                state: SearchProviderState::Ready,
                record_schema_version: CURRENT_SEARCH_RECORD_VERSION,
                normalization_version: CURRENT_NORMALIZATION_VERSION,
                policy_version: CURRENT_SEARCH_POLICY_VERSION,
                index_bytes: 0,
                quota_bytes: 1024,
                document_count: 0,
                pending_sessions: 0,
                coverage: Vec::new(),
                degraded_reason: None,
            },
        }
    }

    #[test]
    fn providers_that_cannot_carry_the_filtered_facts_are_left_out() {
        let one = |value: &str| BTreeSet::from([value.to_owned()]);
        let failed_shell_calls = SessionSearchFilters {
            tool_names: one("shell.run"),
            tool_statuses: one("failed"),
            ..SessionSearchFilters::default()
        };
        let user_messages = SessionSearchFilters {
            roles: BTreeSet::from([SearchMessageRole::User]),
            ..SessionSearchFilters::default()
        };
        let models = SessionSearchFilters {
            models: one("model"),
            ..SessionSearchFilters::default()
        };
        let routes = ["index", "scan"].map(|id| SessionSearchContentRoute {
            content_kinds: BTreeSet::from(SearchContentKind::ALL),
            mode: SessionSearchRouteMode::Parallel,
            provider_ids: vec![id.to_owned()],
        });
        for routes in [&[][..], &routes[..]] {
            for (filters, deep, expected) in [
                (SessionSearchFilters::default(), true, vec!["index", "scan"]),
                (failed_shell_calls.clone(), true, vec!["scan"]),
                (failed_shell_calls.clone(), false, vec![]),
                (user_messages.clone(), true, vec!["index"]),
                (models.clone(), true, vec![]),
            ] {
                let mut providers = vec![ready_provider(
                    "index",
                    SearchExecutionKind::Indexed,
                    &[
                        SearchContentKind::UserMessage,
                        SearchContentKind::ShellCommand,
                        SearchContentKind::ToolError,
                    ],
                )];
                // An ordinary search has no use for it, which a route would report as unavailable.
                if deep || routes.is_empty() {
                    providers.push(ready_provider(
                        "scan",
                        SearchExecutionKind::Scan,
                        &[
                            SearchContentKind::ShellOutput,
                            SearchContentKind::ToolOutput,
                        ],
                    ));
                }
                let plan = plan_session_search_with_policy_and_routes(
                    &SessionSearchRequest {
                        query: text_query("needle"),
                        filters: filters.clone(),
                        sort: SessionSearchSort::ProviderRelevance,
                        limit: 10,
                        cursor: None,
                        deadline_ms: None,
                    },
                    ListSessionSearchProvidersResponse {
                        providers,
                        failures: Vec::new(),
                    },
                    &SessionSearchPlanPolicy {
                        execution_class: if deep {
                            SessionSearchExecutionClass::Deep
                        } else {
                            SessionSearchExecutionClass::Ordinary
                        },
                        ..SessionSearchPlanPolicy::default()
                    },
                    if deep {
                        routes
                    } else {
                        &routes[..routes.len().min(1)]
                    },
                );
                let selected = plan
                    .providers
                    .iter()
                    .map(|provider| provider.plugin_id.as_str())
                    .collect::<Vec<_>>();
                assert_eq!(selected, expected, "{filters:?}");
                let refusals = plan
                    .failures
                    .iter()
                    .map(|failure| failure.error.code)
                    .collect::<Vec<_>>();
                let refused = [SearchErrorCode::UnsupportedQuery];
                assert_eq!(refusals, refused[usize::from(!expected.is_empty())..]);
            }
        }
    }

    #[test]
    fn provider_failures_report_stage_elapsed_and_requested_content() {
        let failure = planning_failure_with_content(
            "provider".to_owned(),
            SearchErrorCode::StaleIndex,
            "stale",
            vec![SearchContentKind::UserMessage],
        );
        assert_eq!(failure.stage, SessionSearchProviderStage::Planning);
        assert_eq!(failure.elapsed_ms, 0);
        assert_eq!(failure.content, vec![SearchContentKind::UserMessage]);

        let encoded = serde_json::to_value(&failure).expect("encode provider failure");
        assert_eq!(encoded["stage"], "planning");
        assert_eq!(encoded["elapsed_ms"], 0);
        assert_eq!(encoded["content"][0], "user_message");
    }

    #[test]
    fn status_validation_rejects_incompatible_versions_and_unexplained_degradation() {
        let mut status = SessionSearchStatus {
            provider_id: "provider".to_owned(),
            state: SearchProviderState::Ready,
            record_schema_version: CURRENT_SEARCH_RECORD_VERSION,
            normalization_version: CURRENT_NORMALIZATION_VERSION,
            policy_version: CURRENT_SEARCH_POLICY_VERSION,
            index_bytes: 0,
            quota_bytes: 1024,
            document_count: 0,
            pending_sessions: 0,
            coverage: Vec::new(),
            degraded_reason: None,
        };
        assert_eq!(status.validate(), Ok(()));
        status.record_schema_version = CURRENT_SEARCH_RECORD_VERSION.saturating_add(1);
        assert!(status.validate().is_err());
        status.record_schema_version = CURRENT_SEARCH_RECORD_VERSION;
        status.state = SearchProviderState::Degraded;
        assert!(matches!(
            status.validate(),
            Err(ContractValidationError::EmptyField("degraded_reason"))
        ));
        status.degraded_reason = Some("checkpoint is stale".to_owned());
        assert_eq!(status.validate(), Ok(()));
        status.state = SearchProviderState::Stale;
        status.degraded_reason = None;
        assert!(matches!(
            status.validate(),
            Err(ContractValidationError::EmptyField("degraded_reason"))
        ));
        status.state = SearchProviderState::Unavailable;
        status.degraded_reason = Some("configured binary is unavailable".to_owned());
        assert_eq!(status.validate(), Ok(()));
    }

    #[test]
    fn ordinary_policy_rejects_explicit_large_output_content() {
        let mut request = SessionSearchRequest {
            query: text_query("needle"),
            filters: SessionSearchFilters::default(),
            sort: SessionSearchSort::ProviderRelevance,
            limit: 10,
            cursor: None,
            deadline_ms: Some(5_000),
        };
        request
            .filters
            .content_kinds
            .insert(SearchContentKind::ShellOutput);
        let discovery = ListSessionSearchProvidersResponse {
            providers: Vec::new(),
            failures: Vec::new(),
        };
        let ordinary = plan_session_search_with_policy_and_routes(
            &request,
            discovery.clone(),
            &SessionSearchPlanPolicy::default(),
            &[],
        );
        assert_eq!(ordinary.providers, [] as [SessionSearchProviderInfo; 0]);
        assert_eq!(ordinary.failures.len(), 1);
        assert_eq!(ordinary.failures[0].plugin_id, "policy");
        assert_eq!(
            ordinary.failures[0].error.code,
            SearchErrorCode::UnsupportedQuery
        );
        assert_eq!(
            ordinary.failures[0].content,
            vec![SearchContentKind::ShellOutput]
        );

        let deep = plan_session_search_with_policy_and_routes(
            &request,
            discovery,
            &SessionSearchPlanPolicy {
                execution_class: SessionSearchExecutionClass::Deep,
                ..SessionSearchPlanPolicy::default()
            },
            &[],
        );
        assert_eq!(deep.failures, [] as [SessionSearchProviderFailure; 0]);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn plan_policy_excludes_cold_and_stale_providers_from_ordinary_search() {
        fn provider(
            id: &str,
            execution: SearchExecutionKind,
            indexed_through_sequence: u64,
        ) -> SessionSearchProviderInfo {
            let session_id = SessionId::new();
            SessionSearchProviderInfo {
                plugin_id: id.to_owned(),
                capabilities: SessionSearchCapabilities {
                    provider_id: id.to_owned(),
                    execution,
                    content_kinds: std::iter::once(SearchContentKind::UserMessage).collect(),
                    features: [
                        SearchFeature::Terms,
                        SearchFeature::StructuredFilters,
                        SearchFeature::RelevanceSort,
                    ]
                    .into_iter()
                    .collect(),
                    max_hits: 20,
                    max_batch_records: 20,
                    max_batch_text_bytes: 1024,
                },
                status: SessionSearchStatus {
                    provider_id: id.to_owned(),
                    state: SearchProviderState::Ready,
                    record_schema_version: CURRENT_SEARCH_RECORD_VERSION,
                    normalization_version: CURRENT_NORMALIZATION_VERSION,
                    policy_version: CURRENT_SEARCH_POLICY_VERSION,
                    index_bytes: 0,
                    quota_bytes: 1024,
                    document_count: 0,
                    pending_sessions: 0,
                    coverage: vec![SessionSearchCoverage {
                        generation: SearchCanonicalGeneration {
                            session_id,
                            fingerprint: "generation".to_owned(),
                            last_sequence: Some(10),
                        },
                        content_kinds: std::iter::once(SearchContentKind::UserMessage).collect(),
                        indexed_through_sequence: Some(indexed_through_sequence),
                        complete: indexed_through_sequence == 10,
                        indexed_text_bytes: 0,
                        skipped_records: 0,
                        truncated_records: 0,
                        exclusions: Vec::new(),
                    }],
                    degraded_reason: None,
                },
            }
        }

        let request = SessionSearchRequest {
            query: text_query("needle"),
            filters: SessionSearchFilters {
                content_kinds: std::iter::once(SearchContentKind::UserMessage).collect(),
                ..SessionSearchFilters::default()
            },
            sort: SessionSearchSort::ProviderRelevance,
            limit: 10,
            cursor: None,
            deadline_ms: Some(5_000),
        };
        let discovery = ListSessionSearchProvidersResponse {
            providers: vec![
                provider("fresh", SearchExecutionKind::Indexed, 10),
                provider("stale", SearchExecutionKind::Indexed, 7),
                provider("scan", SearchExecutionKind::Scan, 10),
                provider("remote", SearchExecutionKind::Remote, 10),
            ],
            failures: Vec::new(),
        };
        let policy = SessionSearchPlanPolicy {
            execution_class: SessionSearchExecutionClass::Ordinary,
            allow_remote: false,
            maximum_staleness_sequences: Some(1),
            per_provider_deadline_ms: 1_000,
        };
        let plan =
            plan_session_search_with_policy_and_routes(&request, discovery.clone(), &policy, &[]);
        assert_eq!(
            plan.providers
                .iter()
                .map(|provider| provider.plugin_id.as_str())
                .collect::<Vec<_>>(),
            vec!["fresh"]
        );
        assert_eq!(plan.per_provider_deadline_ms, 1_000);
        assert_eq!(plan.failures.len(), 2);
        assert!(
            plan.failures
                .iter()
                .all(|failure| failure.plugin_id != "scan")
        );
        assert!(plan.failures.iter().any(|failure| {
            failure.plugin_id == "remote"
                && failure.error.code == SearchErrorCode::UnsupportedQuery
                && failure.error.message.contains("explicit authorization")
        }));

        let deep = SessionSearchPlanPolicy {
            execution_class: SessionSearchExecutionClass::Deep,
            allow_remote: false,
            maximum_staleness_sequences: None,
            per_provider_deadline_ms: 4_000,
        };
        let plan =
            plan_session_search_with_policy_and_routes(&request, discovery.clone(), &deep, &[]);
        assert_eq!(plan.failures.len(), 1);
        assert_eq!(plan.failures[0].plugin_id, "remote");
        assert_eq!(plan.per_provider_deadline_ms, 4_000);

        let remote = SessionSearchPlanPolicy {
            allow_remote: true,
            ..deep
        };
        let plan = plan_session_search_with_policy_and_routes(&request, discovery, &remote, &[]);
        assert_eq!(plan.failures, [] as [SessionSearchProviderFailure; 0]);
    }

    #[test]
    fn mixed_fresh_and_stale_coverage_remains_searchable() {
        let session_id = SessionId::new();
        let stale_session_id = SessionId::new();
        let status = SessionSearchStatus {
            provider_id: "mixed".to_owned(),
            state: SearchProviderState::Ready,
            record_schema_version: CURRENT_SEARCH_RECORD_VERSION,
            normalization_version: CURRENT_NORMALIZATION_VERSION,
            policy_version: CURRENT_SEARCH_POLICY_VERSION,
            index_bytes: 0,
            quota_bytes: 1024,
            document_count: 1,
            pending_sessions: 1,
            coverage: vec![
                SessionSearchCoverage {
                    generation: SearchCanonicalGeneration {
                        session_id,
                        fingerprint: "fresh".to_owned(),
                        last_sequence: Some(10),
                    },
                    content_kinds: BTreeSet::new(),
                    indexed_through_sequence: Some(10),
                    complete: true,
                    indexed_text_bytes: 1,
                    skipped_records: 0,
                    truncated_records: 0,
                    exclusions: Vec::new(),
                },
                SessionSearchCoverage {
                    generation: SearchCanonicalGeneration {
                        session_id: stale_session_id,
                        fingerprint: "stale".to_owned(),
                        last_sequence: Some(100),
                    },
                    content_kinds: BTreeSet::new(),
                    indexed_through_sequence: Some(1),
                    complete: false,
                    indexed_text_bytes: 1,
                    skipped_records: 0,
                    truncated_records: 0,
                    exclusions: Vec::new(),
                },
            ],
            degraded_reason: None,
        };
        assert!(!coverage_exceeds_staleness(&status, Some(0)));
    }

    #[test]
    fn cursor_plan_targets_only_its_provider() {
        let session_id = SessionId::new();
        let request = SessionSearchRequest {
            query: text_query("needle"),
            filters: SessionSearchFilters {
                content_kinds: BTreeSet::from([SearchContentKind::UserMessage]),
                ..SessionSearchFilters::default()
            },
            sort: SessionSearchSort::ProviderRelevance,
            limit: 10,
            cursor: Some(SearchCursor {
                provider_id: "second".to_owned(),
                query_fingerprint: "fingerprint".to_owned(),
                value: "20".to_owned(),
            }),
            deadline_ms: Some(5_000),
        };
        let provider = |id: &str| SessionSearchProviderInfo {
            plugin_id: id.to_owned(),
            capabilities: SessionSearchCapabilities {
                provider_id: id.to_owned(),
                execution: SearchExecutionKind::Indexed,
                content_kinds: BTreeSet::from([SearchContentKind::UserMessage]),
                features: BTreeSet::from([
                    SearchFeature::Terms,
                    SearchFeature::StructuredFilters,
                    SearchFeature::RelevanceSort,
                ]),
                max_hits: 20,
                max_batch_records: 20,
                max_batch_text_bytes: 1024,
            },
            status: SessionSearchStatus {
                provider_id: id.to_owned(),
                state: SearchProviderState::Ready,
                record_schema_version: CURRENT_SEARCH_RECORD_VERSION,
                normalization_version: CURRENT_NORMALIZATION_VERSION,
                policy_version: CURRENT_SEARCH_POLICY_VERSION,
                index_bytes: 0,
                quota_bytes: 1024,
                document_count: 0,
                pending_sessions: 0,
                coverage: vec![SessionSearchCoverage {
                    generation: SearchCanonicalGeneration {
                        session_id,
                        fingerprint: "generation".to_owned(),
                        last_sequence: Some(1),
                    },
                    content_kinds: BTreeSet::from([SearchContentKind::UserMessage]),
                    indexed_through_sequence: Some(1),
                    complete: true,
                    indexed_text_bytes: 0,
                    skipped_records: 0,
                    truncated_records: 0,
                    exclusions: Vec::new(),
                }],
                degraded_reason: None,
            },
        };
        let plan = plan_session_search_with_policy_and_routes(
            &request,
            ListSessionSearchProvidersResponse {
                providers: vec![provider("first"), provider("second")],
                failures: Vec::new(),
            },
            &SessionSearchPlanPolicy::default(),
            &[],
        );
        assert_eq!(plan.providers.len(), 1);
        assert_eq!(plan.providers[0].plugin_id, "second");
        assert_eq!(plan.failures, [] as [SessionSearchProviderFailure; 0]);
    }

    #[test]
    fn query_plan_selects_stable_disjoint_coverage_without_redundant_broadcast() {
        fn provider(
            id: &str,
            content: SearchContentKind,
            state: SearchProviderState,
        ) -> SessionSearchProviderInfo {
            SessionSearchProviderInfo {
                plugin_id: id.to_owned(),
                capabilities: SessionSearchCapabilities {
                    provider_id: id.to_owned(),
                    execution: SearchExecutionKind::Indexed,
                    content_kinds: std::iter::once(content).collect(),
                    features: [
                        SearchFeature::Terms,
                        SearchFeature::StructuredFilters,
                        SearchFeature::RelevanceSort,
                    ]
                    .into_iter()
                    .collect(),
                    max_hits: 20,
                    max_batch_records: 20,
                    max_batch_text_bytes: 1024,
                },
                status: SessionSearchStatus {
                    provider_id: id.to_owned(),
                    state,
                    record_schema_version: CURRENT_SEARCH_RECORD_VERSION,
                    normalization_version: CURRENT_NORMALIZATION_VERSION,
                    policy_version: CURRENT_SEARCH_POLICY_VERSION,
                    index_bytes: 0,
                    quota_bytes: 1024,
                    document_count: 0,
                    pending_sessions: 0,
                    coverage: Vec::new(),
                    degraded_reason: None,
                },
            }
        }

        let request = SessionSearchRequest {
            query: text_query("needle"),
            filters: SessionSearchFilters {
                content_kinds: [
                    SearchContentKind::UserMessage,
                    SearchContentKind::ShellOutput,
                ]
                .into_iter()
                .collect(),
                ..SessionSearchFilters::default()
            },
            sort: SessionSearchSort::ProviderRelevance,
            limit: 10,
            cursor: None,
            deadline_ms: None,
        };
        let plan = plan_session_search_with_policy_and_routes(
            &request,
            ListSessionSearchProvidersResponse {
                providers: vec![
                    provider(
                        "z-redundant",
                        SearchContentKind::UserMessage,
                        SearchProviderState::Ready,
                    ),
                    provider(
                        "b-shell",
                        SearchContentKind::ShellOutput,
                        SearchProviderState::CatchingUp,
                    ),
                    provider(
                        "a-transcript",
                        SearchContentKind::UserMessage,
                        SearchProviderState::Ready,
                    ),
                    provider(
                        "c-disabled",
                        SearchContentKind::ShellOutput,
                        SearchProviderState::Disabled,
                    ),
                ],
                failures: Vec::new(),
            },
            &SessionSearchPlanPolicy {
                execution_class: SessionSearchExecutionClass::Deep,
                ..SessionSearchPlanPolicy::default()
            },
            &[],
        );
        assert_eq!(
            plan.providers
                .iter()
                .map(|provider| provider.plugin_id.as_str())
                .collect::<Vec<_>>(),
            vec!["a-transcript", "b-shell"]
        );
        assert_eq!(plan.failures.len(), 1);
        assert_eq!(plan.failures[0].plugin_id, "c-disabled");
    }

    #[test]
    fn duplicate_delivery_classification_uses_persisted_operation_digest() {
        let fixture = include_str!("../tests/fixtures/apply-search-records-v1.json");
        let request: ApplySearchRecordsRequest =
            serde_json::from_str(fixture).expect("decode retained ingestion fixture");
        let digest = request.operation_digest_sha256();
        assert!(matches!(
            classify_batch_delivery(&request, None),
            BatchDeliveryClassification::New { operation_digest } if operation_digest == digest
        ));
        assert!(matches!(
            classify_batch_delivery(&request, Some(&digest)),
            BatchDeliveryClassification::Duplicate { operation_digest }
                if operation_digest == digest
        ));
        assert!(matches!(
            classify_batch_delivery(&request, Some("different")),
            BatchDeliveryClassification::ConflictingDuplicate { operation_digest }
                if operation_digest == digest
        ));
    }

    #[test]
    fn explicit_route_can_disable_an_available_provider() {
        fn provider(id: &str) -> SessionSearchProviderInfo {
            SessionSearchProviderInfo {
                plugin_id: id.to_owned(),
                capabilities: SessionSearchCapabilities {
                    provider_id: id.to_owned(),
                    execution: SearchExecutionKind::Indexed,
                    content_kinds: BTreeSet::from([SearchContentKind::UserMessage]),
                    features: BTreeSet::from([
                        SearchFeature::Terms,
                        SearchFeature::StructuredFilters,
                        SearchFeature::RelevanceSort,
                    ]),
                    max_hits: 20,
                    max_batch_records: 20,
                    max_batch_text_bytes: 1024,
                },
                status: SessionSearchStatus {
                    provider_id: id.to_owned(),
                    state: SearchProviderState::Ready,
                    record_schema_version: CURRENT_SEARCH_RECORD_VERSION,
                    normalization_version: CURRENT_NORMALIZATION_VERSION,
                    policy_version: CURRENT_SEARCH_POLICY_VERSION,
                    index_bytes: 0,
                    quota_bytes: 1024,
                    document_count: 0,
                    pending_sessions: 0,
                    coverage: Vec::new(),
                    degraded_reason: None,
                },
            }
        }

        let request = SessionSearchRequest {
            query: text_query("needle"),
            filters: SessionSearchFilters {
                content_kinds: std::iter::once(SearchContentKind::UserMessage).collect(),
                ..SessionSearchFilters::default()
            },
            sort: SessionSearchSort::ProviderRelevance,
            limit: 10,
            cursor: None,
            deadline_ms: Some(5_000),
        };
        let discovery = ListSessionSearchProvidersResponse {
            providers: vec![provider("enabled"), provider("route-disabled")],
            failures: Vec::new(),
        };
        let routes = [SessionSearchContentRoute {
            content_kinds: BTreeSet::from([SearchContentKind::UserMessage]),
            mode: SessionSearchRouteMode::Primary,
            provider_ids: vec!["enabled".to_owned()],
        }];
        let plan = plan_session_search_with_routes(&request, discovery, &routes);
        assert_eq!(plan.providers.len(), 1);
        assert_eq!(plan.providers[0].plugin_id, "enabled");
        assert!(
            plan.providers
                .iter()
                .all(|provider| provider.plugin_id != "route-disabled")
        );
    }

    #[test]
    fn retained_v1_request_fixture_decodes_validates_and_reencodes() {
        let fixture = include_str!("../tests/fixtures/session-search-request-v1.json");
        let request: SessionSearchRequest =
            serde_json::from_str(fixture).expect("decode retained request fixture");
        request
            .validate()
            .expect("validate retained request fixture");
        let expected: serde_json::Value =
            serde_json::from_str(fixture).expect("decode fixture value");
        let actual = serde_json::to_value(request).expect("encode request fixture");
        assert_eq!(actual, expected);
    }

    #[test]
    fn retained_v1_capabilities_fixture_decodes_validates_and_reencodes() {
        let fixture = include_str!("../tests/fixtures/session-search-capabilities-v1.json");
        let capabilities: SessionSearchCapabilities =
            serde_json::from_str(fixture).expect("decode retained capabilities fixture");
        capabilities
            .validate()
            .expect("validate retained capabilities fixture");
        let expected: serde_json::Value =
            serde_json::from_str(fixture).expect("decode fixture value");
        let actual = serde_json::to_value(capabilities).expect("encode capabilities fixture");
        assert_eq!(actual, expected);
    }

    #[test]
    fn retained_v1_status_fixture_decodes_validates_and_reencodes() {
        let fixture = include_str!("../tests/fixtures/session-search-status-v1.json");
        let status: SessionSearchStatus =
            serde_json::from_str(fixture).expect("decode retained status fixture");
        status.validate().expect("validate retained status fixture");
        let expected: serde_json::Value =
            serde_json::from_str(fixture).expect("decode fixture value");
        let actual = serde_json::to_value(status).expect("encode status fixture");
        assert_eq!(actual, expected);
    }

    #[test]
    fn retained_v1_response_fixture_decodes_validates_and_reencodes() {
        let fixture = include_str!("../tests/fixtures/session-search-response-v1.json");
        let response: SessionSearchResponse =
            serde_json::from_str(fixture).expect("decode retained response fixture");
        let expected: serde_json::Value =
            serde_json::from_str(fixture).expect("decode fixture value");
        let actual = serde_json::to_value(response).expect("encode response fixture");
        assert_eq!(actual, expected);
    }

    #[test]
    fn retained_v1_ingestion_acknowledgment_fixture_decodes_and_reencodes() {
        let fixture = include_str!("../tests/fixtures/apply-search-records-response-v1.json");
        let response: ApplySearchRecordsResponse =
            serde_json::from_str(fixture).expect("decode retained ingestion acknowledgment");
        let expected: serde_json::Value =
            serde_json::from_str(fixture).expect("decode fixture value");
        let actual = serde_json::to_value(response).expect("encode ingestion acknowledgment");
        assert_eq!(actual, expected);
    }

    #[test]
    fn future_shared_versions_fail_closed_across_contract_surfaces() {
        let status_fixture = include_str!("../tests/fixtures/session-search-status-v1.json");
        for field in [
            "record_schema_version",
            "normalization_version",
            "policy_version",
        ] {
            let mut value: serde_json::Value =
                serde_json::from_str(status_fixture).expect("decode status fixture value");
            value[field] = serde_json::json!(u64::from(u16::MAX));
            let status: SessionSearchStatus =
                serde_json::from_value(value).expect("decode structurally valid future status");
            assert!(matches!(
                status.validate(),
                Err(ContractValidationError::InvalidProjection(
                    "provider status uses unsupported projection versions"
                ))
            ));
        }

        let ingestion_fixture = include_str!("../tests/fixtures/apply-search-records-v1.json");
        for field in ["schema_version", "normalization_version", "policy_version"] {
            let mut value: serde_json::Value =
                serde_json::from_str(ingestion_fixture).expect("decode ingestion fixture value");
            value["records"][0][field] = serde_json::json!(u64::from(u16::MAX));
            let request: ApplySearchRecordsRequest =
                serde_json::from_value(value).expect("decode structurally valid future batch");
            assert!(
                request.validate().is_err(),
                "future {field} must fail closed"
            );
        }
    }

    #[test]
    fn future_enum_variants_fail_closed_across_contract_surfaces() {
        for (fixture, pointer, replacement) in [
            (
                include_str!("../tests/fixtures/session-search-request-v1.json"),
                "/query/mode",
                "future_match_mode",
            ),
            (
                include_str!("../tests/fixtures/session-search-capabilities-v1.json"),
                "/execution",
                "future_execution",
            ),
            (
                include_str!("../tests/fixtures/session-search-response-v1.json"),
                "/outcome",
                "future_outcome",
            ),
            (
                include_str!("../tests/fixtures/apply-search-records-response-v1.json"),
                "/outcome",
                "future_batch_outcome",
            ),
        ] {
            let mut value: serde_json::Value =
                serde_json::from_str(fixture).expect("decode retained fixture value");
            *value
                .pointer_mut(pointer)
                .expect("fixture pointer must identify an enum field") =
                serde_json::Value::String(replacement.to_owned());
            let encoded = serde_json::to_vec(&value).expect("encode future fixture");
            let error = match pointer {
                "/query/mode" => serde_json::from_slice::<SessionSearchRequest>(&encoded)
                    .expect_err("future match mode must fail closed"),
                "/execution" => serde_json::from_slice::<SessionSearchCapabilities>(&encoded)
                    .expect_err("future execution mode must fail closed"),
                "/outcome" if replacement == "future_outcome" => {
                    serde_json::from_slice::<SessionSearchResponse>(&encoded)
                        .expect_err("future provider outcome must fail closed")
                }
                "/outcome" => serde_json::from_slice::<ApplySearchRecordsResponse>(&encoded)
                    .expect_err("future batch outcome must fail closed"),
                _ => unreachable!("all compatibility cases are explicit"),
            };
            assert!(
                error.to_string().contains("unknown variant")
                    || error.to_string().contains("expected one of"),
                "future enum must be rejected explicitly: {error}"
            );
        }
    }

    #[test]
    fn ingestion_validation_bounds_cumulative_session_text() {
        let fixture = include_str!("../tests/fixtures/apply-search-records-v1.json");
        let mut request: ApplySearchRecordsRequest =
            serde_json::from_str(fixture).expect("decode retained ingestion fixture");
        request.expected_previous_session_text_bytes = MAX_SESSION_INGEST_TEXT_BYTES - 4;
        assert!(matches!(
            request.validate(),
            Err(ContractValidationError::LimitExceeded {
                field: "session_text_bytes",
                ..
            })
        ));
    }

    #[test]
    fn ingestion_validation_bounds_serialized_payload_metadata() {
        let fixture = include_str!("../tests/fixtures/apply-search-records-v1.json");
        let mut request: ApplySearchRecordsRequest =
            serde_json::from_str(fixture).expect("decode retained ingestion fixture");
        request.records[0].attributes.insert(
            "oversized-metadata".to_owned(),
            "x".repeat(MAX_INGEST_PAYLOAD_BYTES),
        );
        assert!(matches!(
            request.validate(),
            Err(ContractValidationError::LimitExceeded {
                field: "batch_payload_bytes",
                ..
            })
        ));
    }

    #[test]
    fn retained_v1_ingestion_fixture_decodes_validates_and_reencodes() {
        let fixture = include_str!("../tests/fixtures/apply-search-records-v1.json");
        let request: ApplySearchRecordsRequest =
            serde_json::from_str(fixture).expect("decode retained ingestion fixture");
        request
            .validate()
            .expect("validate retained ingestion fixture");
        let expected: serde_json::Value =
            serde_json::from_str(fixture).expect("decode fixture value");
        let actual = serde_json::to_value(&request).expect("encode ingestion fixture");
        assert_eq!(actual, expected);

        let mut future = request;
        future.records[0].schema_version = CURRENT_SEARCH_RECORD_VERSION.saturating_add(1);
        assert!(matches!(
            future.validate(),
            Err(ContractValidationError::InvalidBatch(
                "record schema version is unsupported"
            ))
        ));
    }

    #[test]
    fn structured_filters_validate_bounds_and_timestamp_order() {
        let mut request = SessionSearchRequest {
            query: text_query("needle"),
            filters: SessionSearchFilters::default(),
            sort: SessionSearchSort::ProviderRelevance,
            limit: 20,
            cursor: None,
            deadline_ms: Some(1_000),
        };
        request.filters.after_timestamp_ms = Some(20);
        request.filters.before_timestamp_ms = Some(10);
        assert!(matches!(
            request.validate(),
            Err(ContractValidationError::InvalidFilter(_))
        ));

        request.filters.after_timestamp_ms = None;
        request.filters.before_timestamp_ms = None;
        request.filters.tool_names = (0..=MAX_FILTER_VALUES)
            .map(|index| format!("tool-{index}"))
            .collect();
        assert!(matches!(
            request.validate(),
            Err(ContractValidationError::LimitExceeded {
                field: "tool_names",
                maximum: MAX_FILTER_VALUES,
                ..
            })
        ));

        request.filters.tool_names = BTreeSet::from([" ".to_owned()]);
        assert!(matches!(
            request.validate(),
            Err(ContractValidationError::EmptyField("tool_names"))
        ));
    }

    #[test]
    fn rebuild_contract_round_trips_without_backend_details() {
        let request = RebuildSessionSearchRequest {
            provider_id: "bcode.example-session-search".to_owned(),
            confirmation: "provider-owned-confirmation".to_owned(),
        };
        let encoded = serde_json::to_vec(&request).expect("encode request");
        let decoded: RebuildSessionSearchRequest =
            serde_json::from_slice(&encoded).expect("decode request");
        assert_eq!(decoded, request);

        let response = RebuildSessionSearchResponse {
            provider_id: request.provider_id,
            record_schema_version: CURRENT_SEARCH_RECORD_VERSION,
            normalization_version: CURRENT_NORMALIZATION_VERSION,
            policy_version: CURRENT_SEARCH_POLICY_VERSION,
        };
        let encoded = serde_json::to_vec(&response).expect("encode response");
        let decoded: RebuildSessionSearchResponse =
            serde_json::from_slice(&encoded).expect("decode response");
        assert_eq!(decoded, response);
    }

    #[test]
    fn ordinary_scan_planning_retains_only_milestones() {
        let capabilities = SessionSearchCapabilities {
            provider_id: "compressed".to_owned(),
            execution: SearchExecutionKind::Scan,
            content_kinds: BTreeSet::from([
                SearchContentKind::Milestone,
                SearchContentKind::ShellOutput,
                SearchContentKind::ToolOutput,
            ]),
            features: BTreeSet::new(),
            max_hits: 20,
            max_batch_records: 20,
            max_batch_text_bytes: 1024,
        };
        let provider = SessionSearchProviderInfo {
            plugin_id: "compressed".to_owned(),
            capabilities,
            status: SessionSearchStatus {
                provider_id: "compressed".to_owned(),
                state: SearchProviderState::Ready,
                record_schema_version: CURRENT_SEARCH_RECORD_VERSION,
                normalization_version: CURRENT_NORMALIZATION_VERSION,
                policy_version: CURRENT_SEARCH_POLICY_VERSION,
                index_bytes: 0,
                quota_bytes: 1024,
                document_count: 0,
                pending_sessions: 0,
                coverage: Vec::new(),
                degraded_reason: None,
            },
        };
        let discovery = ListSessionSearchProvidersResponse {
            providers: vec![provider],
            failures: Vec::new(),
        };
        let ordinary =
            filter_discovery_for_policy(discovery.clone(), &SessionSearchPlanPolicy::default());
        assert_eq!(ordinary.providers.len(), 1);
        assert_eq!(
            ordinary.providers[0].capabilities.content_kinds,
            BTreeSet::from([SearchContentKind::Milestone])
        );
        let deep = filter_discovery_for_policy(
            discovery,
            &SessionSearchPlanPolicy {
                execution_class: SessionSearchExecutionClass::Deep,
                ..SessionSearchPlanPolicy::default()
            },
        );
        assert!(
            deep.providers[0]
                .capabilities
                .content_kinds
                .contains(&SearchContentKind::ShellOutput)
        );
        assert!(
            deep.providers[0]
                .capabilities
                .content_kinds
                .contains(&SearchContentKind::ToolOutput)
        );
    }

    #[test]
    fn milestone_category_and_fields_round_trip_and_reject_future_variants() {
        let filters = SessionSearchFilters {
            content_kinds: BTreeSet::from([SearchContentKind::Milestone]),
            ..SessionSearchFilters::default()
        };
        let encoded = serde_json::to_value(&filters).expect("encode milestone filters");
        assert_eq!(encoded["content_kinds"], serde_json::json!(["milestone"]));
        assert_eq!(
            serde_json::from_value::<SessionSearchFilters>(encoded).expect("decode filters"),
            filters
        );
        for field in [SearchField::Title, SearchField::Text] {
            let query = SessionSearchQuery::Text {
                text: "checkpoint".to_owned(),
                mode: TextMatchMode::Terms,
                fields: BTreeSet::from([field]),
            };
            let encoded = serde_json::to_value(&query).expect("encode query");
            assert_eq!(
                serde_json::from_value::<SessionSearchQuery>(encoded).expect("decode query"),
                query
            );
        }
        assert!(serde_json::from_str::<SearchContentKind>("\"future_milestone\"").is_err());
        assert!(serde_json::from_str::<SearchField>("\"future_milestone_field\"").is_err());
    }

    #[test]
    fn unknown_future_enum_variant_is_not_guessed() {
        let error = serde_json::from_str::<SearchProviderState>("\"future_ready\"")
            .expect_err("future state must not decode as known");
        assert!(error.to_string().contains("unknown variant"));
    }
}
