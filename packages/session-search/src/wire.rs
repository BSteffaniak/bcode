//! Conversions between the session-search domain types and `session-search/v1`'s generated
//! wire types.
//!
//! Providers and the daemon keep the domain types: their sets, bounds and validation, and the
//! request digests providers retain for duplicate detection. The provider contract carries the
//! generated types; each side converts at the boundary. Reading some wire values back is
//! fallible: a `not` clause without its clause, or a count beyond this platform's `usize`, is
//! refused with a [`WireError`].

use std::path::PathBuf;

use bcode_session_models::SessionInspectionCategory;

use crate::contract as wire;
use crate::{
    ApplyBatchOutcome, ApplySearchRecordsRequest, ApplySearchRecordsResponse,
    ProviderSearchOutcome, PurgeSessionSearchRequest, RebuildSessionSearchRequest,
    RebuildSessionSearchResponse, RemoveSessionSearchRequest, SearchCanonicalGeneration,
    SearchContentKind, SearchCursor, SearchExecutionKind, SearchFeature, SearchField,
    SearchMessageRole, SearchOmission, SearchOmissionReason, SearchProgress, SearchProviderState,
    SessionSearchCapabilities, SessionSearchCoverage, SessionSearchFilters, SessionSearchHit,
    SessionSearchLocator, SessionSearchQuery, SessionSearchRecord, SessionSearchRequest,
    SessionSearchResponse, SessionSearchSort, SessionSearchStatus, TextMatchMode,
};

/// A wire value the domain cannot represent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireError {
    /// A `not` query clause without the clause it negates.
    MissingNotClause,
    /// A count larger than this platform's `usize`.
    CountOutOfRange(&'static str),
}

impl std::fmt::Display for WireError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingNotClause => formatter.write_str("a `not` query clause has no clause"),
            Self::CountOutOfRange(field) => write!(formatter, "{field} is out of range"),
        }
    }
}

impl std::error::Error for WireError {}

fn count(field: &'static str, value: u64) -> Result<usize, WireError> {
    usize::try_from(value).map_err(|_| WireError::CountOutOfRange(field))
}

fn wide(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

/// Unit-only enums whose domain and wire cases correspond one to one.
macro_rules! same_cases {
    ($domain:ty, $wire:ty, [$($case:ident),+ $(,)?]) => {
        impl From<$domain> for $wire {
            fn from(value: $domain) -> Self {
                match value {
                    $(<$domain>::$case => Self::$case,)+
                }
            }
        }

        impl From<$wire> for $domain {
            fn from(value: $wire) -> Self {
                match value {
                    $(<$wire>::$case => Self::$case,)+
                }
            }
        }
    };
}

same_cases!(
    SearchContentKind,
    wire::SearchContentKind,
    [
        SessionTitle,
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
    ]
);
same_cases!(
    SearchField,
    wire::SearchField,
    [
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
    ]
);
same_cases!(
    TextMatchMode,
    wire::TextMatchMode,
    [Terms, Phrase, Prefix, Regex, Fuzzy]
);
same_cases!(
    SearchMessageRole,
    wire::SearchMessageRole,
    [User, Assistant, System, Reasoning]
);
same_cases!(
    SessionInspectionCategory,
    wire::InspectionCategory,
    [
        FailedToolCalls,
        Permissions,
        SelectionChanges,
        RuntimeWork,
        Compactions,
        TerminalOutcomes,
    ]
);
same_cases!(
    SessionSearchSort,
    wire::SessionSearchSort,
    [
        ProviderRelevance,
        NewestFirst,
        OldestFirst,
        SessionThenSequence
    ]
);
same_cases!(
    SearchExecutionKind,
    wire::SearchExecutionKind,
    [Indexed, Scan, Remote]
);
same_cases!(
    SearchFeature,
    wire::SearchFeature,
    [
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
    ]
);
same_cases!(
    SearchProviderState,
    wire::SearchProviderState,
    [
        Ready,
        CatchingUp,
        Stale,
        Rebuilding,
        Degraded,
        QuotaExceeded,
        Corrupt,
        Disabled,
        Unavailable,
    ]
);
same_cases!(
    ProviderSearchOutcome,
    wire::ProviderSearchOutcome,
    [
        Complete,
        Partial,
        TimedOut,
        Cancelled,
        ConflictingDuplicate,
        Unsupported,
        Stale,
        Degraded,
    ]
);
same_cases!(
    SearchOmissionReason,
    wire::SearchOmissionReason,
    [
        NotIndexed,
        BehindHistory,
        OutdatedIndex,
        TruncatedText,
        UnreadableIndex,
        UnknownSessions,
        NotVerified,
        IndexChanged,
        RebuildRequired,
    ]
);
same_cases!(
    ApplyBatchOutcome,
    wire::ApplyBatchOutcome,
    [Applied, Duplicate, ConflictingDuplicate]
);

fn listed<D, W: From<D>>(values: impl IntoIterator<Item = D>) -> Vec<W> {
    values.into_iter().map(W::from).collect()
}

fn collected<W, D: From<W>, C: FromIterator<D>>(values: impl IntoIterator<Item = W>) -> C {
    values.into_iter().map(D::from).collect()
}

impl From<SessionSearchQuery> for wire::SessionSearchQuery {
    fn from(query: SessionSearchQuery) -> Self {
        match query {
            SessionSearchQuery::Text { text, mode, fields } => Self::Text {
                text,
                mode: mode.into(),
                fields: listed(fields),
            },
            SessionSearchQuery::And { clauses } => Self::And {
                clauses: listed(clauses),
            },
            SessionSearchQuery::Or { clauses } => Self::Or {
                clauses: listed(clauses),
            },
            SessionSearchQuery::Not { clause } => Self::Not {
                clause: Some(Box::new((*clause).into())),
            },
        }
    }
}

impl TryFrom<wire::SessionSearchQuery> for SessionSearchQuery {
    type Error = WireError;

    /// # Errors
    ///
    /// Returns [`WireError::MissingNotClause`] when any `not` node lacks its clause.
    fn try_from(query: wire::SessionSearchQuery) -> Result<Self, WireError> {
        let clauses = |clauses: Vec<wire::SessionSearchQuery>| {
            clauses
                .into_iter()
                .map(Self::try_from)
                .collect::<Result<Vec<_>, _>>()
        };
        Ok(match query {
            wire::SessionSearchQuery::Text { text, mode, fields } => Self::Text {
                text,
                mode: mode.into(),
                fields: collected(fields),
            },
            wire::SessionSearchQuery::And { clauses: inner } => Self::And {
                clauses: clauses(inner)?,
            },
            wire::SessionSearchQuery::Or { clauses: inner } => Self::Or {
                clauses: clauses(inner)?,
            },
            wire::SessionSearchQuery::Not { clause } => Self::Not {
                clause: Box::new(Self::try_from(*clause.ok_or(WireError::MissingNotClause)?)?),
            },
        })
    }
}

impl From<SessionSearchFilters> for wire::SessionSearchFilters {
    fn from(filters: SessionSearchFilters) -> Self {
        Self {
            session_ids: filters.session_ids.into_iter().map(Into::into).collect(),
            working_directory: filters
                .working_directory
                .map(|path| path.to_string_lossy().into_owned()),
            after_timestamp_ms: filters.after_timestamp_ms,
            before_timestamp_ms: filters.before_timestamp_ms,
            content_kinds: listed(filters.content_kinds),
            roles: listed(filters.roles),
            inspection_categories: listed(filters.inspection_categories),
            tool_names: filters.tool_names.into_iter().collect(),
            tool_statuses: filters.tool_statuses.into_iter().collect(),
            providers: filters.providers.into_iter().collect(),
            models: filters.models.into_iter().collect(),
            agents: filters.agents.into_iter().collect(),
            sources: filters.sources.into_iter().collect(),
        }
    }
}

impl From<wire::SessionSearchFilters> for SessionSearchFilters {
    fn from(filters: wire::SessionSearchFilters) -> Self {
        Self {
            session_ids: filters.session_ids.into_iter().map(Into::into).collect(),
            working_directory: filters.working_directory.map(PathBuf::from),
            after_timestamp_ms: filters.after_timestamp_ms,
            before_timestamp_ms: filters.before_timestamp_ms,
            content_kinds: collected(filters.content_kinds),
            roles: collected(filters.roles),
            inspection_categories: collected(filters.inspection_categories),
            tool_names: filters.tool_names.into_iter().collect(),
            tool_statuses: filters.tool_statuses.into_iter().collect(),
            providers: filters.providers.into_iter().collect(),
            models: filters.models.into_iter().collect(),
            agents: filters.agents.into_iter().collect(),
            sources: filters.sources.into_iter().collect(),
        }
    }
}

impl From<SearchCursor> for wire::SearchCursor {
    fn from(cursor: SearchCursor) -> Self {
        Self {
            provider_id: cursor.provider_id,
            query_fingerprint: cursor.query_fingerprint,
            value: cursor.value,
        }
    }
}

impl From<wire::SearchCursor> for SearchCursor {
    fn from(cursor: wire::SearchCursor) -> Self {
        Self {
            provider_id: cursor.provider_id,
            query_fingerprint: cursor.query_fingerprint,
            value: cursor.value,
        }
    }
}

impl From<SessionSearchRequest> for wire::SessionSearchRequest {
    fn from(request: SessionSearchRequest) -> Self {
        Self {
            query: request.query.into(),
            filters: request.filters.into(),
            sort: request.sort.into(),
            limit: wide(request.limit),
            cursor: request.cursor.map(Into::into),
            deadline_ms: request.deadline_ms,
        }
    }
}

impl TryFrom<wire::SessionSearchRequest> for SessionSearchRequest {
    type Error = WireError;

    /// # Errors
    ///
    /// Returns an error when a `not` query node lacks its clause or `limit` does not fit `usize`.
    fn try_from(request: wire::SessionSearchRequest) -> Result<Self, WireError> {
        Ok(Self {
            query: request.query.try_into()?,
            filters: request.filters.into(),
            sort: request.sort.into(),
            limit: count("limit", request.limit)?,
            cursor: request.cursor.map(Into::into),
            deadline_ms: request.deadline_ms,
        })
    }
}

impl From<SessionSearchLocator> for wire::SessionSearchLocator {
    fn from(locator: SessionSearchLocator) -> Self {
        Self {
            session_id: locator.session_id.into(),
            sequence: locator.sequence,
            record_id: locator.record_id,
        }
    }
}

impl From<wire::SessionSearchLocator> for SessionSearchLocator {
    fn from(locator: wire::SessionSearchLocator) -> Self {
        Self {
            session_id: locator.session_id.into(),
            sequence: locator.sequence,
            record_id: locator.record_id,
        }
    }
}

impl From<SessionSearchHit> for wire::SessionSearchHit {
    fn from(hit: SessionSearchHit) -> Self {
        Self {
            locator: hit.locator.into(),
            content_kind: hit.content_kind.into(),
            matched_field: hit.matched_field.into(),
            provider_id: hit.provider_id,
            provider_rank: hit.provider_rank,
            provider_score: hit.provider_score,
            preview: hit.preview,
            preview_truncated: hit.preview_truncated,
        }
    }
}

impl From<wire::SessionSearchHit> for SessionSearchHit {
    fn from(hit: wire::SessionSearchHit) -> Self {
        Self {
            locator: hit.locator.into(),
            content_kind: hit.content_kind.into(),
            matched_field: hit.matched_field.into(),
            provider_id: hit.provider_id,
            provider_rank: hit.provider_rank,
            provider_score: hit.provider_score,
            preview: hit.preview,
            preview_truncated: hit.preview_truncated,
        }
    }
}

impl From<SessionSearchResponse> for wire::SessionSearchResponse {
    fn from(response: SessionSearchResponse) -> Self {
        Self {
            provider_id: response.provider_id,
            outcome: response.outcome.into(),
            hits: listed(response.hits),
            next_cursor: response.next_cursor.map(Into::into),
            query_complete: response.query_complete,
            coverage_complete: response.coverage_complete,
            searched_content: listed(response.searched_content),
            excluded_content: listed(response.excluded_content),
            message: response.message,
            progress: response.progress.map(Into::into),
            omissions: listed(response.omissions),
        }
    }
}

impl From<SearchProgress> for wire::SearchProgress {
    fn from(progress: SearchProgress) -> Self {
        Self {
            searched_parts: progress.searched_parts,
            total_parts: progress.total_parts,
        }
    }
}

impl From<wire::SearchProgress> for SearchProgress {
    fn from(progress: wire::SearchProgress) -> Self {
        Self {
            searched_parts: progress.searched_parts,
            total_parts: progress.total_parts,
        }
    }
}

impl From<SearchOmission> for wire::SearchOmission {
    fn from(omission: SearchOmission) -> Self {
        Self {
            reason: omission.reason.into(),
            count: omission.count,
        }
    }
}

impl From<wire::SearchOmission> for SearchOmission {
    fn from(omission: wire::SearchOmission) -> Self {
        Self {
            reason: omission.reason.into(),
            count: omission.count,
        }
    }
}

impl From<wire::SessionSearchResponse> for SessionSearchResponse {
    fn from(response: wire::SessionSearchResponse) -> Self {
        Self {
            provider_id: response.provider_id,
            outcome: response.outcome.into(),
            hits: collected(response.hits),
            next_cursor: response.next_cursor.map(Into::into),
            query_complete: response.query_complete,
            coverage_complete: response.coverage_complete,
            searched_content: collected(response.searched_content),
            excluded_content: collected(response.excluded_content),
            message: response.message,
            progress: response.progress.map(Into::into),
            omissions: collected(response.omissions),
        }
    }
}

impl From<SessionSearchCapabilities> for wire::SessionSearchCapabilities {
    fn from(capabilities: SessionSearchCapabilities) -> Self {
        Self {
            provider_id: capabilities.provider_id,
            execution: capabilities.execution.into(),
            content_kinds: listed(capabilities.content_kinds),
            features: listed(capabilities.features),
            max_hits: wide(capabilities.max_hits),
            max_batch_records: wide(capabilities.max_batch_records),
            max_batch_text_bytes: wide(capabilities.max_batch_text_bytes),
        }
    }
}

impl TryFrom<wire::SessionSearchCapabilities> for SessionSearchCapabilities {
    type Error = WireError;

    /// # Errors
    ///
    /// Returns [`WireError::CountOutOfRange`] when an advertised limit does not fit `usize`.
    fn try_from(capabilities: wire::SessionSearchCapabilities) -> Result<Self, WireError> {
        Ok(Self {
            provider_id: capabilities.provider_id,
            execution: capabilities.execution.into(),
            content_kinds: collected(capabilities.content_kinds),
            features: collected(capabilities.features),
            max_hits: count("max_hits", capabilities.max_hits)?,
            max_batch_records: count("max_batch_records", capabilities.max_batch_records)?,
            max_batch_text_bytes: count("max_batch_text_bytes", capabilities.max_batch_text_bytes)?,
        })
    }
}

impl From<SearchCanonicalGeneration> for wire::SearchCanonicalGeneration {
    fn from(generation: SearchCanonicalGeneration) -> Self {
        Self {
            session_id: generation.session_id.into(),
            fingerprint: generation.fingerprint,
            last_sequence: generation.last_sequence,
        }
    }
}

impl From<wire::SearchCanonicalGeneration> for SearchCanonicalGeneration {
    fn from(generation: wire::SearchCanonicalGeneration) -> Self {
        Self {
            session_id: generation.session_id.into(),
            fingerprint: generation.fingerprint,
            last_sequence: generation.last_sequence,
        }
    }
}

impl From<SessionSearchCoverage> for wire::SessionSearchCoverage {
    fn from(coverage: SessionSearchCoverage) -> Self {
        Self {
            generation: coverage.generation.into(),
            content_kinds: listed(coverage.content_kinds),
            indexed_through_sequence: coverage.indexed_through_sequence,
            complete: coverage.complete,
            indexed_text_bytes: coverage.indexed_text_bytes,
            skipped_records: coverage.skipped_records,
            truncated_records: coverage.truncated_records,
            exclusions: coverage.exclusions,
        }
    }
}

impl From<wire::SessionSearchCoverage> for SessionSearchCoverage {
    fn from(coverage: wire::SessionSearchCoverage) -> Self {
        Self {
            generation: coverage.generation.into(),
            content_kinds: collected(coverage.content_kinds),
            indexed_through_sequence: coverage.indexed_through_sequence,
            complete: coverage.complete,
            indexed_text_bytes: coverage.indexed_text_bytes,
            skipped_records: coverage.skipped_records,
            truncated_records: coverage.truncated_records,
            exclusions: coverage.exclusions,
        }
    }
}

impl From<SessionSearchStatus> for wire::SessionSearchStatus {
    fn from(status: SessionSearchStatus) -> Self {
        Self {
            provider_id: status.provider_id,
            state: status.state.into(),
            record_schema_version: status.record_schema_version,
            normalization_version: status.normalization_version,
            policy_version: status.policy_version,
            index_bytes: status.index_bytes,
            quota_bytes: status.quota_bytes,
            document_count: status.document_count,
            pending_sessions: status.pending_sessions,
            coverage: listed(status.coverage),
            degraded_reason: status.degraded_reason,
        }
    }
}

impl From<wire::SessionSearchStatus> for SessionSearchStatus {
    fn from(status: wire::SessionSearchStatus) -> Self {
        Self {
            provider_id: status.provider_id,
            state: status.state.into(),
            record_schema_version: status.record_schema_version,
            normalization_version: status.normalization_version,
            policy_version: status.policy_version,
            index_bytes: status.index_bytes,
            quota_bytes: status.quota_bytes,
            document_count: status.document_count,
            pending_sessions: status.pending_sessions,
            coverage: collected(status.coverage),
            degraded_reason: status.degraded_reason,
        }
    }
}

impl From<SessionSearchRecord> for wire::SessionSearchRecord {
    fn from(record: SessionSearchRecord) -> Self {
        Self {
            schema_version: record.schema_version,
            record_id: record.record_id,
            locator: record.locator.into(),
            timestamp_ms: record.timestamp_ms,
            content_kind: record.content_kind.into(),
            field: record.field.map(Into::into),
            text: record.text,
            attributes: record.attributes,
            source_bytes: record.source_bytes,
            normalized_bytes: record.normalized_bytes,
            indexed_bytes: record.indexed_bytes,
            truncated: record.truncated,
            source_range_start: record.source_range_start,
            source_range_end: record.source_range_end,
            chunk_ordinal: record.chunk_ordinal,
            chunk_count: record.chunk_count,
            normalization_version: record.normalization_version,
            policy_version: record.policy_version,
        }
    }
}

impl From<wire::SessionSearchRecord> for SessionSearchRecord {
    fn from(record: wire::SessionSearchRecord) -> Self {
        Self {
            schema_version: record.schema_version,
            record_id: record.record_id,
            locator: record.locator.into(),
            timestamp_ms: record.timestamp_ms,
            content_kind: record.content_kind.into(),
            field: record.field.map(Into::into),
            text: record.text,
            attributes: record.attributes,
            source_bytes: record.source_bytes,
            normalized_bytes: record.normalized_bytes,
            indexed_bytes: record.indexed_bytes,
            truncated: record.truncated,
            source_range_start: record.source_range_start,
            source_range_end: record.source_range_end,
            chunk_ordinal: record.chunk_ordinal,
            chunk_count: record.chunk_count,
            normalization_version: record.normalization_version,
            policy_version: record.policy_version,
        }
    }
}

impl From<ApplySearchRecordsRequest> for wire::ApplySearchRecordsRequest {
    fn from(request: ApplySearchRecordsRequest) -> Self {
        Self {
            provider_id: request.provider_id,
            batch_id: request.batch_id,
            generation: request.generation.into(),
            expected_previous_sequence: request.expected_previous_sequence,
            expected_previous_session_text_bytes: request.expected_previous_session_text_bytes,
            indexed_through_sequence: request.indexed_through_sequence,
            records: listed(request.records),
        }
    }
}

impl From<wire::ApplySearchRecordsRequest> for ApplySearchRecordsRequest {
    fn from(request: wire::ApplySearchRecordsRequest) -> Self {
        Self {
            provider_id: request.provider_id,
            batch_id: request.batch_id,
            generation: request.generation.into(),
            expected_previous_sequence: request.expected_previous_sequence,
            expected_previous_session_text_bytes: request.expected_previous_session_text_bytes,
            indexed_through_sequence: request.indexed_through_sequence,
            records: collected(request.records),
        }
    }
}

impl From<ApplySearchRecordsResponse> for wire::ApplySearchRecordsResponse {
    fn from(response: ApplySearchRecordsResponse) -> Self {
        Self {
            batch_id: response.batch_id,
            outcome: response.outcome.into(),
            applied_records: wide(response.applied_records),
            indexed_through_sequence: response.indexed_through_sequence,
        }
    }
}

impl TryFrom<wire::ApplySearchRecordsResponse> for ApplySearchRecordsResponse {
    type Error = WireError;

    /// # Errors
    ///
    /// Returns [`WireError::CountOutOfRange`] when `applied_records` does not fit `usize`.
    fn try_from(response: wire::ApplySearchRecordsResponse) -> Result<Self, WireError> {
        Ok(Self {
            batch_id: response.batch_id,
            outcome: response.outcome.into(),
            applied_records: count("applied_records", response.applied_records)?,
            indexed_through_sequence: response.indexed_through_sequence,
        })
    }
}

impl From<RemoveSessionSearchRequest> for wire::RemoveSessionSearchRequest {
    fn from(request: RemoveSessionSearchRequest) -> Self {
        Self {
            session_id: request.session_id.into(),
            expected_generation_fingerprint: request.expected_generation_fingerprint,
        }
    }
}

impl From<wire::RemoveSessionSearchRequest> for RemoveSessionSearchRequest {
    fn from(request: wire::RemoveSessionSearchRequest) -> Self {
        Self {
            session_id: request.session_id.into(),
            expected_generation_fingerprint: request.expected_generation_fingerprint,
        }
    }
}

impl From<PurgeSessionSearchRequest> for wire::PurgeSessionSearchRequest {
    fn from(request: PurgeSessionSearchRequest) -> Self {
        Self {
            provider_id: request.provider_id,
            confirmation: request.confirmation,
        }
    }
}

impl From<wire::PurgeSessionSearchRequest> for PurgeSessionSearchRequest {
    fn from(request: wire::PurgeSessionSearchRequest) -> Self {
        Self {
            provider_id: request.provider_id,
            confirmation: request.confirmation,
        }
    }
}

impl From<RebuildSessionSearchRequest> for wire::RebuildSessionSearchRequest {
    fn from(request: RebuildSessionSearchRequest) -> Self {
        Self {
            provider_id: request.provider_id,
            confirmation: request.confirmation,
        }
    }
}

impl From<wire::RebuildSessionSearchRequest> for RebuildSessionSearchRequest {
    fn from(request: wire::RebuildSessionSearchRequest) -> Self {
        Self {
            provider_id: request.provider_id,
            confirmation: request.confirmation,
        }
    }
}

impl From<RebuildSessionSearchResponse> for wire::RebuildSessionSearchResponse {
    fn from(response: RebuildSessionSearchResponse) -> Self {
        Self {
            provider_id: response.provider_id,
            record_schema_version: response.record_schema_version,
            normalization_version: response.normalization_version,
            policy_version: response.policy_version,
        }
    }
}

impl From<wire::RebuildSessionSearchResponse> for RebuildSessionSearchResponse {
    fn from(response: wire::RebuildSessionSearchResponse) -> Self {
        Self {
            provider_id: response.provider_id,
            record_schema_version: response.record_schema_version,
            normalization_version: response.normalization_version,
            policy_version: response.policy_version,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_not_clause_without_its_clause_is_refused() {
        let missing = wire::SessionSearchQuery::Not { clause: None };
        assert_eq!(
            SessionSearchQuery::try_from(missing),
            Err(WireError::MissingNotClause)
        );
        let nested = wire::SessionSearchQuery::And {
            clauses: vec![wire::SessionSearchQuery::Not { clause: None }],
        };
        assert_eq!(
            SessionSearchQuery::try_from(nested),
            Err(WireError::MissingNotClause)
        );
    }

    #[test]
    fn queries_round_trip_through_the_wire() {
        let query = SessionSearchQuery::And {
            clauses: vec![
                SessionSearchQuery::Text {
                    text: "deploy".to_owned(),
                    mode: TextMatchMode::Phrase,
                    fields: [SearchField::Command, SearchField::Text].into(),
                },
                SessionSearchQuery::Not {
                    clause: Box::new(SessionSearchQuery::Text {
                        text: "dry-run".to_owned(),
                        mode: TextMatchMode::Terms,
                        fields: std::collections::BTreeSet::new(),
                    }),
                },
            ],
        };
        let wire = wire::SessionSearchQuery::from(query.clone());
        assert_eq!(SessionSearchQuery::try_from(wire), Ok(query));
    }
}
