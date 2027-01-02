//! Conversions between the feedback domain types and `feedback/v1`'s generated wire types,
//! and the operations that carry them.
//!
//! The store, the client and the command line keep the domain types: their validation, their
//! sets, and the forms the store writes (triage, status changes, history events and overrides
//! are stored as their JSON). The service contract carries the generated types, and each side
//! converts at the boundary. Reading a wire value back is fallible: a fingerprint that does
//! not parse is refused with a [`WireError`].

use crate::bpdl::feedback as wire;

#[allow(clippy::wildcard_imports)]
use crate::*;

/// A wire value the domain cannot represent.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WireError {
    /// A fingerprint that is not `kind:subject` in the canonical vocabulary.
    #[error("invalid fingerprint: {0}")]
    Fingerprint(String),
}

impl From<FeedbackId> for wire::FeedbackId {
    fn from(value: FeedbackId) -> Self {
        Self(value.0)
    }
}

impl TryFrom<wire::FeedbackId> for FeedbackId {
    type Error = WireError;

    fn try_from(value: wire::FeedbackId) -> Result<Self, WireError> {
        Ok(Self(value.0))
    }
}

impl From<ReportId> for wire::ReportId {
    fn from(value: ReportId) -> Self {
        Self(value.0)
    }
}

impl TryFrom<wire::ReportId> for ReportId {
    type Error = WireError;

    fn try_from(value: wire::ReportId) -> Result<Self, WireError> {
        Ok(Self(value.0))
    }
}

impl From<Fingerprint> for wire::Fingerprint {
    fn from(value: Fingerprint) -> Self {
        Self(value.to_string())
    }
}

impl TryFrom<wire::Fingerprint> for Fingerprint {
    type Error = WireError;

    fn try_from(value: wire::Fingerprint) -> Result<Self, WireError> {
        value
            .0
            .parse()
            .map_err(|error: FeedbackValidationError| WireError::Fingerprint(error.to_string()))
    }
}

impl From<FeedbackStats> for wire::FeedbackStats {
    fn from(value: FeedbackStats) -> Self {
        Self {
            reports: value.reports,
            filter_attached: value.filter_attached,
            filter_filed: value.filter_filed,
            llm_decided: value.llm_decided,
            llm_attached: value.llm_attached,
            manual: value.manual,
            pending: value.pending,
            held: value.held,
            automatic_attaches: value.automatic_attaches,
            automatic_detached: value.automatic_detached,
            merges: value.merges,
            merges_undone: value.merges_undone,
            llm_turns: value.llm_turns,
            llm_tokens: value.llm_tokens,
            audits: value.audits,
            audit_disagreements: value.audit_disagreements,
            policy_problems: value.policy_problems,
        }
    }
}

impl TryFrom<wire::FeedbackStats> for FeedbackStats {
    type Error = WireError;
    fn try_from(value: wire::FeedbackStats) -> Result<Self, WireError> {
        Ok(Self {
            reports: value.reports,
            filter_attached: value.filter_attached,
            filter_filed: value.filter_filed,
            llm_decided: value.llm_decided,
            llm_attached: value.llm_attached,
            manual: value.manual,
            pending: value.pending,
            held: value.held,
            automatic_attaches: value.automatic_attaches,
            automatic_detached: value.automatic_detached,
            merges: value.merges,
            merges_undone: value.merges_undone,
            llm_turns: value.llm_turns,
            llm_tokens: value.llm_tokens,
            audits: value.audits,
            audit_disagreements: value.audit_disagreements,
            policy_problems: value.policy_problems,
        })
    }
}

impl From<NoticesShownRequest> for wire::NoticesShownRequest {
    fn from(value: NoticesShownRequest) -> Self {
        Self {
            reports: value.reports.into_iter().map(Into::into).collect(),
            session_authority: value.session_authority,
        }
    }
}

impl TryFrom<wire::NoticesShownRequest> for NoticesShownRequest {
    type Error = WireError;
    fn try_from(value: wire::NoticesShownRequest) -> Result<Self, WireError> {
        Ok(Self {
            reports: value
                .reports
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            session_authority: value.session_authority,
        })
    }
}

impl From<ReportNotice> for wire::ReportNotice {
    fn from(value: ReportNotice) -> Self {
        Self {
            report: value.report.into(),
            session_id: value.session_id,
            machine: value.machine,
            session_authority: value.session_authority,
            text: value.text,
        }
    }
}

impl TryFrom<wire::ReportNotice> for ReportNotice {
    type Error = WireError;
    fn try_from(value: wire::ReportNotice) -> Result<Self, WireError> {
        Ok(Self {
            report: value.report.try_into()?,
            session_id: value.session_id,
            machine: value.machine,
            session_authority: value.session_authority,
            text: value.text,
        })
    }
}

impl From<NoticeQuery> for wire::NoticeQuery {
    fn from(value: NoticeQuery) -> Self {
        Self {
            limit: u64::try_from(value.limit).unwrap_or(u64::MAX),
            session_authority: value.session_authority,
        }
    }
}

impl TryFrom<wire::NoticeQuery> for NoticeQuery {
    type Error = WireError;
    fn try_from(value: wire::NoticeQuery) -> Result<Self, WireError> {
        Ok(Self {
            limit: usize::try_from(value.limit).unwrap_or(usize::MAX),
            session_authority: value.session_authority,
        })
    }
}

impl From<AdjudicationTurnEndedRequest> for wire::AdjudicationTurnEndedRequest {
    fn from(value: AdjudicationTurnEndedRequest) -> Self {
        Self {
            key: value.key,
            turn_id: value.turn_id,
            ending: value.ending.into(),
            detail: value.detail,
            tokens: value.tokens,
            session_authority: value.session_authority,
        }
    }
}

impl TryFrom<wire::AdjudicationTurnEndedRequest> for AdjudicationTurnEndedRequest {
    type Error = WireError;
    fn try_from(value: wire::AdjudicationTurnEndedRequest) -> Result<Self, WireError> {
        Ok(Self {
            key: value.key,
            turn_id: value.turn_id,
            ending: value.ending.try_into()?,
            detail: value.detail,
            tokens: value.tokens,
            session_authority: value.session_authority,
        })
    }
}

impl From<IntakeTurnEnding> for wire::IntakeTurnEnding {
    fn from(value: IntakeTurnEnding) -> Self {
        match value {
            IntakeTurnEnding::Failed => Self::Failed,
            IntakeTurnEnding::Untriaged => Self::Untriaged,
            IntakeTurnEnding::Cancelled => Self::Cancelled,
            IntakeTurnEnding::NotStarted => Self::NotStarted,
        }
    }
}

impl TryFrom<wire::IntakeTurnEnding> for IntakeTurnEnding {
    type Error = WireError;
    fn try_from(value: wire::IntakeTurnEnding) -> Result<Self, WireError> {
        Ok(match value {
            wire::IntakeTurnEnding::Failed => Self::Failed,
            wire::IntakeTurnEnding::Untriaged => Self::Untriaged,
            wire::IntakeTurnEnding::Cancelled => Self::Cancelled,
            wire::IntakeTurnEnding::NotStarted => Self::NotStarted,
        })
    }
}

impl From<StartedAdjudication> for wire::StartedAdjudication {
    fn from(value: StartedAdjudication) -> Self {
        Self {
            key: value.key,
            session_id: value.session_id,
            turn_id: value.turn_id,
            session_authority: value.session_authority,
        }
    }
}

impl TryFrom<wire::StartedAdjudication> for StartedAdjudication {
    type Error = WireError;
    fn try_from(value: wire::StartedAdjudication) -> Result<Self, WireError> {
        Ok(Self {
            key: value.key,
            session_id: value.session_id,
            turn_id: value.turn_id,
            session_authority: value.session_authority,
        })
    }
}

impl From<AdjudicationDeliveryRequest> for wire::AdjudicationDeliveryRequest {
    fn from(value: AdjudicationDeliveryRequest) -> Self {
        Self {
            key: value.key,
            generation: value.generation,
        }
    }
}

impl TryFrom<wire::AdjudicationDeliveryRequest> for AdjudicationDeliveryRequest {
    type Error = WireError;
    fn try_from(value: wire::AdjudicationDeliveryRequest) -> Result<Self, WireError> {
        Ok(Self {
            key: value.key,
            generation: value.generation,
        })
    }
}

impl From<AdjudicationDelivery> for wire::AdjudicationDelivery {
    fn from(value: AdjudicationDelivery) -> Self {
        Self {
            turn_id: value.turn_id,
        }
    }
}

impl TryFrom<wire::AdjudicationDelivery> for AdjudicationDelivery {
    type Error = WireError;
    fn try_from(value: wire::AdjudicationDelivery) -> Result<Self, WireError> {
        Ok(Self {
            turn_id: value.turn_id,
        })
    }
}

impl From<AdjudicationFailedRequest> for wire::AdjudicationFailedRequest {
    fn from(value: AdjudicationFailedRequest) -> Self {
        Self {
            key: value.key,
            holder: value.holder,
            reason: value.reason,
            retry: value.retry,
        }
    }
}

impl TryFrom<wire::AdjudicationFailedRequest> for AdjudicationFailedRequest {
    type Error = WireError;
    fn try_from(value: wire::AdjudicationFailedRequest) -> Result<Self, WireError> {
        Ok(Self {
            key: value.key,
            holder: value.holder,
            reason: value.reason,
            retry: value.retry,
        })
    }
}

impl From<AdjudicationStartedRequest> for wire::AdjudicationStartedRequest {
    fn from(value: AdjudicationStartedRequest) -> Self {
        Self {
            key: value.key,
            holder: value.holder,
            session_id: value.session_id,
            turn_id: value.turn_id,
            session_authority: value.session_authority,
        }
    }
}

impl TryFrom<wire::AdjudicationStartedRequest> for AdjudicationStartedRequest {
    type Error = WireError;
    fn try_from(value: wire::AdjudicationStartedRequest) -> Result<Self, WireError> {
        Ok(Self {
            key: value.key,
            holder: value.holder,
            session_id: value.session_id,
            turn_id: value.turn_id,
            session_authority: value.session_authority,
        })
    }
}

impl From<AdjudicationBatch> for wire::AdjudicationBatch {
    fn from(value: AdjudicationBatch) -> Self {
        Self {
            key: value.key,
            generation: value.generation,
            holder: value.holder,
            cases: value.cases.into_iter().map(Into::into).collect(),
        }
    }
}

impl TryFrom<wire::AdjudicationBatch> for AdjudicationBatch {
    type Error = WireError;
    fn try_from(value: wire::AdjudicationBatch) -> Result<Self, WireError> {
        Ok(Self {
            key: value.key,
            generation: value.generation,
            holder: value.holder,
            cases: value
                .cases
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
        })
    }
}

impl From<AdjudicationCase> for wire::AdjudicationCase {
    fn from(value: AdjudicationCase) -> Self {
        Self {
            report: value.report.into(),
            candidates: value.candidates.into_iter().map(Into::into).collect(),
            audit: value.audit,
        }
    }
}

impl TryFrom<wire::AdjudicationCase> for AdjudicationCase {
    type Error = WireError;
    fn try_from(value: wire::AdjudicationCase) -> Result<Self, WireError> {
        Ok(Self {
            report: value.report.try_into()?,
            candidates: value
                .candidates
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            audit: value.audit,
        })
    }
}

impl From<AdjudicationCandidate> for wire::AdjudicationCandidate {
    fn from(value: AdjudicationCandidate) -> Self {
        Self {
            item: value.item.into(),
            score_permille: value.score_permille,
            signals: value.signals,
        }
    }
}

impl TryFrom<wire::AdjudicationCandidate> for AdjudicationCandidate {
    type Error = WireError;
    fn try_from(value: wire::AdjudicationCandidate) -> Result<Self, WireError> {
        Ok(Self {
            item: value.item.try_into()?,
            score_permille: value.score_permille,
            signals: value.signals,
        })
    }
}

impl From<FeedbackItem> for wire::FeedbackItem {
    fn from(value: FeedbackItem) -> Self {
        Self {
            id: value.id.into(),
            app: value.app,
            text: value.text,
            facets: value.facets.into_iter().map(Into::into).collect(),
            created_at_ms: value.created_at_ms,
            updated_at_ms: value.updated_at_ms,
            triage_state: value.triage_state.into(),
            triage: value.triage.map(Into::into),
            status: value.status.into(),
            status_change: value.status_change.map(Into::into),
            links: value.links.into_iter().map(Into::into).collect(),
            attachments: value.attachments.into_iter().map(Into::into).collect(),
            triage_dispatch: value.triage_dispatch.map(Into::into),
            overrides: value.overrides.into(),
            answers: value.answers.into_iter().map(Into::into).collect(),
            history: value.history.into_iter().map(Into::into).collect(),
            reporter: value.reporter.map(Into::into),
            fingerprint: value.fingerprint.map(Into::into),
            occurrence_summary: value.occurrence_summary.map(Into::into),
            merged_into: value.merged_into.map(Into::into),
            suspected_regression: value.suspected_regression,
            occurrences: value.occurrences.into_iter().map(Into::into).collect(),
        }
    }
}

impl TryFrom<wire::FeedbackItem> for FeedbackItem {
    type Error = WireError;
    fn try_from(value: wire::FeedbackItem) -> Result<Self, WireError> {
        Ok(Self {
            id: value.id.try_into()?,
            app: value.app,
            text: value.text,
            facets: value
                .facets
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            created_at_ms: value.created_at_ms,
            updated_at_ms: value.updated_at_ms,
            triage_state: value.triage_state.try_into()?,
            triage: value.triage.map(TryInto::try_into).transpose()?,
            status: value.status.try_into()?,
            status_change: value.status_change.map(TryInto::try_into).transpose()?,
            links: value
                .links
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            attachments: value
                .attachments
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            triage_dispatch: value.triage_dispatch.map(TryInto::try_into).transpose()?,
            overrides: value.overrides.try_into()?,
            answers: value
                .answers
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            history: value
                .history
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            reporter: value.reporter.map(TryInto::try_into).transpose()?,
            fingerprint: value.fingerprint.map(TryInto::try_into).transpose()?,
            occurrence_summary: value
                .occurrence_summary
                .map(TryInto::try_into)
                .transpose()?,
            merged_into: value.merged_into.map(TryInto::try_into).transpose()?,
            suspected_regression: value.suspected_regression,
            occurrences: value
                .occurrences
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
        })
    }
}

impl From<Occurrence> for wire::Occurrence {
    fn from(value: Occurrence) -> Self {
        Self {
            id: value.id,
            report: value.report.map(Into::into),
            reporter: value.reporter.into(),
            app: value.app,
            at_ms: value.at_ms,
            last_at_ms: value.last_at_ms,
            repeat_count: value.repeat_count,
            context: value.context,
            evidence: value.evidence,
            matcher: value.matcher.into(),
            score_permille: value.score_permille,
            signals: value.signals,
            moved_from: value.moved_from.map(Into::into),
            has_transcript: value.has_transcript,
            transcript_bytes: value.transcript_bytes,
            transcript_truncated: value.transcript_truncated,
        }
    }
}

impl TryFrom<wire::Occurrence> for Occurrence {
    type Error = WireError;
    fn try_from(value: wire::Occurrence) -> Result<Self, WireError> {
        Ok(Self {
            id: value.id,
            report: value.report.map(TryInto::try_into).transpose()?,
            reporter: value.reporter.try_into()?,
            app: value.app,
            at_ms: value.at_ms,
            last_at_ms: value.last_at_ms,
            repeat_count: value.repeat_count,
            context: value.context,
            evidence: value.evidence,
            matcher: value.matcher.try_into()?,
            score_permille: value.score_permille,
            signals: value.signals,
            moved_from: value.moved_from.map(TryInto::try_into).transpose()?,
            has_transcript: value.has_transcript,
            transcript_bytes: value.transcript_bytes,
            transcript_truncated: value.transcript_truncated,
        })
    }
}

impl From<Matcher> for wire::Matcher {
    fn from(value: Matcher) -> Self {
        match value {
            Matcher::Origin => Self::Origin,
            Matcher::Fingerprint => Self::Fingerprint,
            Matcher::Alias => Self::Alias,
            Matcher::Similarity => Self::Similarity,
            Matcher::Llm => Self::Llm,
            Matcher::Manual => Self::Manual,
        }
    }
}

impl TryFrom<wire::Matcher> for Matcher {
    type Error = WireError;
    fn try_from(value: wire::Matcher) -> Result<Self, WireError> {
        Ok(match value {
            wire::Matcher::Origin => Self::Origin,
            wire::Matcher::Fingerprint => Self::Fingerprint,
            wire::Matcher::Alias => Self::Alias,
            wire::Matcher::Similarity => Self::Similarity,
            wire::Matcher::Llm => Self::Llm,
            wire::Matcher::Manual => Self::Manual,
        })
    }
}

impl From<FingerprintKind> for wire::FingerprintKind {
    fn from(value: FingerprintKind) -> Self {
        match value {
            FingerprintKind::ToolUnavailable => Self::ToolUnavailable,
            FingerprintKind::ToolError => Self::ToolError,
            FingerprintKind::SchemaRejected => Self::SchemaRejected,
            FingerprintKind::PluginLoadFailed => Self::PluginLoadFailed,
            FingerprintKind::DocsMismatch => Self::DocsMismatch,
            FingerprintKind::OutputTruncated => Self::OutputTruncated,
            FingerprintKind::PermissionFriction => Self::PermissionFriction,
            FingerprintKind::ConfusingOutput => Self::ConfusingOutput,
            FingerprintKind::Workaround => Self::Workaround,
        }
    }
}

impl TryFrom<wire::FingerprintKind> for FingerprintKind {
    type Error = WireError;
    fn try_from(value: wire::FingerprintKind) -> Result<Self, WireError> {
        Ok(match value {
            wire::FingerprintKind::ToolUnavailable => Self::ToolUnavailable,
            wire::FingerprintKind::ToolError => Self::ToolError,
            wire::FingerprintKind::SchemaRejected => Self::SchemaRejected,
            wire::FingerprintKind::PluginLoadFailed => Self::PluginLoadFailed,
            wire::FingerprintKind::DocsMismatch => Self::DocsMismatch,
            wire::FingerprintKind::OutputTruncated => Self::OutputTruncated,
            wire::FingerprintKind::PermissionFriction => Self::PermissionFriction,
            wire::FingerprintKind::ConfusingOutput => Self::ConfusingOutput,
            wire::FingerprintKind::Workaround => Self::Workaround,
        })
    }
}

impl From<Reporter> for wire::Reporter {
    fn from(value: Reporter) -> Self {
        Self {
            kind: value.kind.into(),
            session_id: value.session_id,
            model: value.model,
            profile: value.profile,
            app_version: value.app_version,
            machine: value.machine,
            collected_by: value.collected_by,
            repository: value.repository,
        }
    }
}

impl TryFrom<wire::Reporter> for Reporter {
    type Error = WireError;
    fn try_from(value: wire::Reporter) -> Result<Self, WireError> {
        Ok(Self {
            kind: value.kind.try_into()?,
            session_id: value.session_id,
            model: value.model,
            profile: value.profile,
            app_version: value.app_version,
            machine: value.machine,
            collected_by: value.collected_by,
            repository: value.repository,
        })
    }
}

impl From<ReporterKind> for wire::ReporterKind {
    fn from(value: ReporterKind) -> Self {
        match value {
            ReporterKind::Person => Self::Person,
            ReporterKind::Agent => Self::Agent,
            ReporterKind::Detector => Self::Detector,
        }
    }
}

impl TryFrom<wire::ReporterKind> for ReporterKind {
    type Error = WireError;
    fn try_from(value: wire::ReporterKind) -> Result<Self, WireError> {
        Ok(match value {
            wire::ReporterKind::Person => Self::Person,
            wire::ReporterKind::Agent => Self::Agent,
            wire::ReporterKind::Detector => Self::Detector,
        })
    }
}

impl From<OccurrenceSummary> for wire::OccurrenceSummary {
    fn from(value: OccurrenceSummary) -> Self {
        Self {
            count: value.count,
            sessions: value.sessions,
            first_seen_ms: value.first_seen_ms,
            last_seen_ms: value.last_seen_ms,
        }
    }
}

impl TryFrom<wire::OccurrenceSummary> for OccurrenceSummary {
    type Error = WireError;
    fn try_from(value: wire::OccurrenceSummary) -> Result<Self, WireError> {
        Ok(Self {
            count: value.count,
            sessions: value.sessions,
            first_seen_ms: value.first_seen_ms,
            last_seen_ms: value.last_seen_ms,
        })
    }
}

impl From<FeedbackEvent> for wire::FeedbackEvent {
    fn from(value: FeedbackEvent) -> Self {
        Self {
            at_ms: value.at_ms,
            by: value.by.into(),
            change: value.change.into(),
        }
    }
}

impl TryFrom<wire::FeedbackEvent> for FeedbackEvent {
    type Error = WireError;
    fn try_from(value: wire::FeedbackEvent) -> Result<Self, WireError> {
        Ok(Self {
            at_ms: value.at_ms,
            by: value.by.try_into()?,
            change: value.change.try_into()?,
        })
    }
}

impl From<FeedbackChange> for wire::FeedbackChange {
    fn from(value: FeedbackChange) -> Self {
        match value {
            FeedbackChange::Edited { previous, text } => Self::Edited { previous, text },
            FeedbackChange::Note { text } => Self::Note { text },
            FeedbackChange::Answered { question, answer } => Self::Answered { question, answer },
            FeedbackChange::FieldsSet { fields } => Self::FieldsSet {
                fields: fields.into(),
            },
            FeedbackChange::FieldsCleared { fields } => Self::FieldsCleared {
                fields: fields.into_iter().map(Into::into).collect(),
            },
            FeedbackChange::FacetSet { facet } => Self::FacetSet {
                facet: facet.into(),
            },
            FeedbackChange::FacetRemoved { key } => Self::FacetRemoved { key },
            FeedbackChange::Attached { ordinal, name } => Self::Attached { ordinal, name },
            FeedbackChange::Detached { ordinal, name } => Self::Detached { ordinal, name },
            FeedbackChange::StatusChanged { from, to, note } => Self::StatusChanged {
                from: from.into(),
                to: to.into(),
                note,
            },
            FeedbackChange::Linked { kind, target } => Self::Linked {
                kind: kind.into(),
                target: target.into(),
            },
            FeedbackChange::Triaged { title } => Self::Triaged { title },
            FeedbackChange::RetriageRequested { reason } => Self::RetriageRequested { reason },
            FeedbackChange::Filed { report, reporter } => Self::Filed {
                report: report.into(),
                reporter: reporter.into(),
            },
            FeedbackChange::Occurred {
                occurrence,
                report,
                matcher,
                score_permille,
                signals,
                repeat,
            } => Self::Occurred {
                occurrence,
                report: report.map(Into::into),
                matcher: matcher.into(),
                score_permille,
                signals,
                repeat,
            },
            FeedbackChange::OccurrenceDetached {
                occurrence,
                report,
                reason,
            } => Self::OccurrenceDetached {
                occurrence,
                report: report.map(Into::into),
                reason,
            },
            FeedbackChange::Decided {
                report,
                decision,
                reasoning,
            } => Self::Decided {
                report: report.into(),
                decision,
                reasoning,
            },
            FeedbackChange::MergedInto {
                survivor,
                merge,
                reasoning,
            } => Self::MergedInto {
                survivor: survivor.into(),
                merge,
                reasoning,
            },
            FeedbackChange::Absorbed {
                loser,
                merge,
                occurrences,
                notes,
            } => Self::Absorbed {
                loser: loser.into(),
                merge,
                occurrences,
                notes,
            },
            FeedbackChange::MergeUndone { merge, other } => Self::MergeUndone {
                merge,
                other: other.into(),
            },
            FeedbackChange::RegressionSuspected { report } => Self::RegressionSuspected {
                report: report.map(Into::into),
            },
            FeedbackChange::RegressionCleared => Self::RegressionCleared,
            FeedbackChange::Unrecognized => Self::Unrecognized,
        }
    }
}

impl TryFrom<wire::FeedbackChange> for FeedbackChange {
    type Error = WireError;
    // One arm per change kind, mirroring the declaration; splitting it would only scatter them.
    #[allow(clippy::too_many_lines)]
    fn try_from(value: wire::FeedbackChange) -> Result<Self, WireError> {
        Ok(match value {
            wire::FeedbackChange::Edited { previous, text } => Self::Edited { previous, text },
            wire::FeedbackChange::Note { text } => Self::Note { text },
            wire::FeedbackChange::Answered { question, answer } => {
                Self::Answered { question, answer }
            }
            wire::FeedbackChange::FieldsSet { fields } => Self::FieldsSet {
                fields: fields.try_into()?,
            },
            wire::FeedbackChange::FieldsCleared { fields } => Self::FieldsCleared {
                fields: fields
                    .into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<_, _>>()?,
            },
            wire::FeedbackChange::FacetSet { facet } => Self::FacetSet {
                facet: facet.try_into()?,
            },
            wire::FeedbackChange::FacetRemoved { key } => Self::FacetRemoved { key },
            wire::FeedbackChange::Attached { ordinal, name } => Self::Attached { ordinal, name },
            wire::FeedbackChange::Detached { ordinal, name } => Self::Detached { ordinal, name },
            wire::FeedbackChange::StatusChanged { from, to, note } => Self::StatusChanged {
                from: from.try_into()?,
                to: to.try_into()?,
                note,
            },
            wire::FeedbackChange::Linked { kind, target } => Self::Linked {
                kind: kind.try_into()?,
                target: target.try_into()?,
            },
            wire::FeedbackChange::Triaged { title } => Self::Triaged { title },
            wire::FeedbackChange::RetriageRequested { reason } => {
                Self::RetriageRequested { reason }
            }
            wire::FeedbackChange::Filed { report, reporter } => Self::Filed {
                report: report.try_into()?,
                reporter: reporter.try_into()?,
            },
            wire::FeedbackChange::Occurred {
                occurrence,
                report,
                matcher,
                score_permille,
                signals,
                repeat,
            } => Self::Occurred {
                occurrence,
                report: report.map(TryInto::try_into).transpose()?,
                matcher: matcher.try_into()?,
                score_permille,
                signals,
                repeat,
            },
            wire::FeedbackChange::OccurrenceDetached {
                occurrence,
                report,
                reason,
            } => Self::OccurrenceDetached {
                occurrence,
                report: report.map(TryInto::try_into).transpose()?,
                reason,
            },
            wire::FeedbackChange::Decided {
                report,
                decision,
                reasoning,
            } => Self::Decided {
                report: report.try_into()?,
                decision,
                reasoning,
            },
            wire::FeedbackChange::MergedInto {
                survivor,
                merge,
                reasoning,
            } => Self::MergedInto {
                survivor: survivor.try_into()?,
                merge,
                reasoning,
            },
            wire::FeedbackChange::Absorbed {
                loser,
                merge,
                occurrences,
                notes,
            } => Self::Absorbed {
                loser: loser.try_into()?,
                merge,
                occurrences,
                notes,
            },
            wire::FeedbackChange::MergeUndone { merge, other } => Self::MergeUndone {
                merge,
                other: other.try_into()?,
            },
            wire::FeedbackChange::RegressionSuspected { report } => Self::RegressionSuspected {
                report: report.map(TryInto::try_into).transpose()?,
            },
            wire::FeedbackChange::RegressionCleared => Self::RegressionCleared,
            wire::FeedbackChange::Unrecognized => Self::Unrecognized,
        })
    }
}

impl From<LinkKind> for wire::LinkKind {
    fn from(value: LinkKind) -> Self {
        match value {
            LinkKind::Duplicate => Self::Duplicate,
            LinkKind::Related => Self::Related,
            LinkKind::CausedBy => Self::CausedBy,
        }
    }
}

impl TryFrom<wire::LinkKind> for LinkKind {
    type Error = WireError;
    fn try_from(value: wire::LinkKind) -> Result<Self, WireError> {
        Ok(match value {
            wire::LinkKind::Duplicate => Self::Duplicate,
            wire::LinkKind::Related => Self::Related,
            wire::LinkKind::CausedBy => Self::CausedBy,
        })
    }
}

impl From<FeedbackStatus> for wire::FeedbackStatus {
    fn from(value: FeedbackStatus) -> Self {
        match value {
            FeedbackStatus::Open => Self::Open,
            FeedbackStatus::AgentResolved => Self::AgentResolved,
            FeedbackStatus::Verified => Self::Verified,
            FeedbackStatus::Dismissed => Self::Dismissed,
            FeedbackStatus::Merged => Self::Merged,
            FeedbackStatus::Unrecognized => Self::Unrecognized,
        }
    }
}

impl TryFrom<wire::FeedbackStatus> for FeedbackStatus {
    type Error = WireError;
    fn try_from(value: wire::FeedbackStatus) -> Result<Self, WireError> {
        Ok(match value {
            wire::FeedbackStatus::Open => Self::Open,
            wire::FeedbackStatus::AgentResolved => Self::AgentResolved,
            wire::FeedbackStatus::Verified => Self::Verified,
            wire::FeedbackStatus::Dismissed => Self::Dismissed,
            wire::FeedbackStatus::Merged => Self::Merged,
            wire::FeedbackStatus::Unrecognized => Self::Unrecognized,
        })
    }
}

impl From<Facet> for wire::Facet {
    fn from(value: Facet) -> Self {
        Self {
            key: value.key,
            value: value.value,
            sensitive: value.sensitive,
        }
    }
}

impl TryFrom<wire::Facet> for Facet {
    type Error = WireError;
    fn try_from(value: wire::Facet) -> Result<Self, WireError> {
        Ok(Self {
            key: value.key,
            value: value.value,
            sensitive: value.sensitive,
        })
    }
}

impl From<TriageField> for wire::TriageField {
    fn from(value: TriageField) -> Self {
        match value {
            TriageField::Title => Self::Title,
            TriageField::Category => Self::Category,
            TriageField::Severity => Self::Severity,
            TriageField::Tags => Self::Tags,
        }
    }
}

impl TryFrom<wire::TriageField> for TriageField {
    type Error = WireError;
    fn try_from(value: wire::TriageField) -> Result<Self, WireError> {
        Ok(match value {
            wire::TriageField::Title => Self::Title,
            wire::TriageField::Category => Self::Category,
            wire::TriageField::Severity => Self::Severity,
            wire::TriageField::Tags => Self::Tags,
        })
    }
}

impl From<Severity> for wire::Severity {
    fn from(value: Severity) -> Self {
        match value {
            Severity::Low => Self::Low,
            Severity::Medium => Self::Medium,
            Severity::High => Self::High,
            Severity::Critical => Self::Critical,
        }
    }
}

impl TryFrom<wire::Severity> for Severity {
    type Error = WireError;
    fn try_from(value: wire::Severity) -> Result<Self, WireError> {
        Ok(match value {
            wire::Severity::Low => Self::Low,
            wire::Severity::Medium => Self::Medium,
            wire::Severity::High => Self::High,
            wire::Severity::Critical => Self::Critical,
        })
    }
}

impl From<TriageOverrides> for wire::TriageOverrides {
    fn from(value: TriageOverrides) -> Self {
        Self {
            title: value.title,
            category: value.category,
            severity: value.severity.map(Into::into),
            tags: value.tags.map(|value| value.into_iter().collect()),
        }
    }
}

impl TryFrom<wire::TriageOverrides> for TriageOverrides {
    type Error = WireError;
    fn try_from(value: wire::TriageOverrides) -> Result<Self, WireError> {
        Ok(Self {
            title: value.title,
            category: value.category,
            severity: value.severity.map(TryInto::try_into).transpose()?,
            tags: value
                .tags
                .map(|value| Ok::<_, WireError>(value.into_iter().collect()))
                .transpose()?,
        })
    }
}

impl From<Actor> for wire::Actor {
    fn from(value: Actor) -> Self {
        match value {
            Actor::User => Self::User,
            Actor::Agent => Self::Agent,
        }
    }
}

impl TryFrom<wire::Actor> for Actor {
    type Error = WireError;
    fn try_from(value: wire::Actor) -> Result<Self, WireError> {
        Ok(match value {
            wire::Actor::User => Self::User,
            wire::Actor::Agent => Self::Agent,
        })
    }
}

impl From<FeedbackAnswer> for wire::FeedbackAnswer {
    fn from(value: FeedbackAnswer) -> Self {
        Self {
            question: value.question,
            answer: value.answer,
            at_ms: value.at_ms,
        }
    }
}

impl TryFrom<wire::FeedbackAnswer> for FeedbackAnswer {
    type Error = WireError;
    fn try_from(value: wire::FeedbackAnswer) -> Result<Self, WireError> {
        Ok(Self {
            question: value.question,
            answer: value.answer,
            at_ms: value.at_ms,
        })
    }
}

impl From<TriageDispatch> for wire::TriageDispatch {
    fn from(value: TriageDispatch) -> Self {
        Self {
            state: value.state.into(),
            generation: value.generation,
            attempts: value.attempts,
            requested_at_ms: value.requested_at_ms,
            updated_at_ms: value.updated_at_ms,
            next_attempt_at_ms: value.next_attempt_at_ms,
            last_error: value.last_error,
            blocked_reason: value.blocked_reason,
            session_id: value.session_id,
            turn_id: value.turn_id,
        }
    }
}

impl TryFrom<wire::TriageDispatch> for TriageDispatch {
    type Error = WireError;
    fn try_from(value: wire::TriageDispatch) -> Result<Self, WireError> {
        Ok(Self {
            state: value.state.try_into()?,
            generation: value.generation,
            attempts: value.attempts,
            requested_at_ms: value.requested_at_ms,
            updated_at_ms: value.updated_at_ms,
            next_attempt_at_ms: value.next_attempt_at_ms,
            last_error: value.last_error,
            blocked_reason: value.blocked_reason,
            session_id: value.session_id,
            turn_id: value.turn_id,
        })
    }
}

impl From<TriageDispatchState> for wire::TriageDispatchState {
    fn from(value: TriageDispatchState) -> Self {
        match value {
            TriageDispatchState::Queued => Self::Queued,
            TriageDispatchState::Started => Self::Started,
            TriageDispatchState::Blocked => Self::Blocked,
            TriageDispatchState::Skipped => Self::Skipped,
            TriageDispatchState::Completed => Self::Completed,
        }
    }
}

impl TryFrom<wire::TriageDispatchState> for TriageDispatchState {
    type Error = WireError;
    fn try_from(value: wire::TriageDispatchState) -> Result<Self, WireError> {
        Ok(match value {
            wire::TriageDispatchState::Queued => Self::Queued,
            wire::TriageDispatchState::Started => Self::Started,
            wire::TriageDispatchState::Blocked => Self::Blocked,
            wire::TriageDispatchState::Skipped => Self::Skipped,
            wire::TriageDispatchState::Completed => Self::Completed,
        })
    }
}

impl From<FeedbackAttachment> for wire::FeedbackAttachment {
    fn from(value: FeedbackAttachment) -> Self {
        Self {
            ordinal: value.ordinal,
            name: value.name,
            kind: value.kind.into(),
            media_type: value.media_type,
            bytes: value.bytes,
            description: value.description,
            sensitive: value.sensitive,
            path: value.path,
            created_at_ms: value.created_at_ms,
        }
    }
}

impl TryFrom<wire::FeedbackAttachment> for FeedbackAttachment {
    type Error = WireError;
    fn try_from(value: wire::FeedbackAttachment) -> Result<Self, WireError> {
        Ok(Self {
            ordinal: value.ordinal,
            name: value.name,
            kind: value.kind.try_into()?,
            media_type: value.media_type,
            bytes: value.bytes,
            description: value.description,
            sensitive: value.sensitive,
            path: value.path,
            created_at_ms: value.created_at_ms,
        })
    }
}

impl From<AttachmentKind> for wire::AttachmentKind {
    fn from(value: AttachmentKind) -> Self {
        match value {
            AttachmentKind::File => Self::File,
            AttachmentKind::Directory => Self::Directory,
        }
    }
}

impl TryFrom<wire::AttachmentKind> for AttachmentKind {
    type Error = WireError;
    fn try_from(value: wire::AttachmentKind) -> Result<Self, WireError> {
        Ok(match value {
            wire::AttachmentKind::File => Self::File,
            wire::AttachmentKind::Directory => Self::Directory,
        })
    }
}

impl From<FeedbackLink> for wire::FeedbackLink {
    fn from(value: FeedbackLink) -> Self {
        Self {
            kind: value.kind.into(),
            target: value.target.into(),
        }
    }
}

impl TryFrom<wire::FeedbackLink> for FeedbackLink {
    type Error = WireError;
    fn try_from(value: wire::FeedbackLink) -> Result<Self, WireError> {
        Ok(Self {
            kind: value.kind.try_into()?,
            target: value.target.try_into()?,
        })
    }
}

impl From<StatusChange> for wire::StatusChange {
    fn from(value: StatusChange) -> Self {
        Self {
            by: value.by.into(),
            at_ms: value.at_ms,
            note: value.note,
            session_id: value.session_id,
            commits: value.commits,
        }
    }
}

impl TryFrom<wire::StatusChange> for StatusChange {
    type Error = WireError;
    fn try_from(value: wire::StatusChange) -> Result<Self, WireError> {
        Ok(Self {
            by: value.by.try_into()?,
            at_ms: value.at_ms,
            note: value.note,
            session_id: value.session_id,
            commits: value.commits,
        })
    }
}

impl From<Triage> for wire::Triage {
    fn from(value: Triage) -> Self {
        Self {
            title: value.title,
            summary: value.summary,
            category: value.category,
            severity: value.severity.map(Into::into),
            tags: value.tags.into_iter().collect(),
            open_questions: value.open_questions,
        }
    }
}

impl TryFrom<wire::Triage> for Triage {
    type Error = WireError;
    fn try_from(value: wire::Triage) -> Result<Self, WireError> {
        Ok(Self {
            title: value.title,
            summary: value.summary,
            category: value.category,
            severity: value.severity.map(TryInto::try_into).transpose()?,
            tags: value.tags.into_iter().collect(),
            open_questions: value.open_questions,
        })
    }
}

impl From<TriageState> for wire::TriageState {
    fn from(value: TriageState) -> Self {
        match value {
            TriageState::Pending => Self::Pending,
            TriageState::Triaged => Self::Triaged,
        }
    }
}

impl TryFrom<wire::TriageState> for TriageState {
    type Error = WireError;
    fn try_from(value: wire::TriageState) -> Result<Self, WireError> {
        Ok(match value {
            wire::TriageState::Pending => Self::Pending,
            wire::TriageState::Triaged => Self::Triaged,
        })
    }
}

impl From<StoredReport> for wire::StoredReport {
    fn from(value: StoredReport) -> Self {
        Self {
            id: value.id.into(),
            at_ms: value.at_ms,
            report: value.report.into(),
            reporter: value.reporter.into(),
            fingerprint: value.fingerprint.map(Into::into),
            state: value.state.into(),
            item: value.item.map(Into::into),
            decided_by: value.decided_by.map(Into::into),
            score_permille: value.score_permille,
            signals: value.signals,
            held_reason: value.held_reason,
            last_error: value.last_error,
        }
    }
}

impl TryFrom<wire::StoredReport> for StoredReport {
    type Error = WireError;
    fn try_from(value: wire::StoredReport) -> Result<Self, WireError> {
        Ok(Self {
            id: value.id.try_into()?,
            at_ms: value.at_ms,
            report: value.report.try_into()?,
            reporter: value.reporter.try_into()?,
            fingerprint: value.fingerprint.map(TryInto::try_into).transpose()?,
            state: value.state.try_into()?,
            item: value.item.map(TryInto::try_into).transpose()?,
            decided_by: value.decided_by.map(TryInto::try_into).transpose()?,
            score_permille: value.score_permille,
            signals: value.signals,
            held_reason: value.held_reason,
            last_error: value.last_error,
        })
    }
}

impl From<DecidedBy> for wire::DecidedBy {
    fn from(value: DecidedBy) -> Self {
        match value {
            DecidedBy::Filter => Self::Filter,
            DecidedBy::Llm => Self::Llm,
            DecidedBy::Manual => Self::Manual,
        }
    }
}

impl TryFrom<wire::DecidedBy> for DecidedBy {
    type Error = WireError;
    fn try_from(value: wire::DecidedBy) -> Result<Self, WireError> {
        Ok(match value {
            wire::DecidedBy::Filter => Self::Filter,
            wire::DecidedBy::Llm => Self::Llm,
            wire::DecidedBy::Manual => Self::Manual,
        })
    }
}

impl From<ReportState> for wire::ReportState {
    fn from(value: ReportState) -> Self {
        match value {
            ReportState::Received => Self::Received,
            ReportState::Pending => Self::Pending,
            ReportState::Attached => Self::Attached,
            ReportState::Filed => Self::Filed,
            ReportState::Held => Self::Held,
        }
    }
}

impl TryFrom<wire::ReportState> for ReportState {
    type Error = WireError;
    fn try_from(value: wire::ReportState) -> Result<Self, WireError> {
        Ok(match value {
            wire::ReportState::Received => Self::Received,
            wire::ReportState::Pending => Self::Pending,
            wire::ReportState::Attached => Self::Attached,
            wire::ReportState::Filed => Self::Filed,
            wire::ReportState::Held => Self::Held,
        })
    }
}

impl From<AgentReport> for wire::AgentReport {
    fn from(value: AgentReport) -> Self {
        Self {
            app: value.app,
            title: value.title,
            what_happened: value.what_happened,
            expected: value.expected,
            impact: value.impact,
            evidence: value.evidence,
            area: value.area,
            fingerprint: value.fingerprint,
        }
    }
}

impl TryFrom<wire::AgentReport> for AgentReport {
    type Error = WireError;
    fn try_from(value: wire::AgentReport) -> Result<Self, WireError> {
        Ok(Self {
            app: value.app,
            title: value.title,
            what_happened: value.what_happened,
            expected: value.expected,
            impact: value.impact,
            evidence: value.evidence,
            area: value.area,
            fingerprint: value.fingerprint,
        })
    }
}

impl From<LeaseAdjudicationRequest> for wire::LeaseAdjudicationRequest {
    fn from(value: LeaseAdjudicationRequest) -> Self {
        Self {
            holder: value.holder,
            lease_ms: value.lease_ms,
            limit: u64::try_from(value.limit).unwrap_or(u64::MAX),
            ignore_retry_delay: value.ignore_retry_delay,
        }
    }
}

impl TryFrom<wire::LeaseAdjudicationRequest> for LeaseAdjudicationRequest {
    type Error = WireError;
    fn try_from(value: wire::LeaseAdjudicationRequest) -> Result<Self, WireError> {
        Ok(Self {
            holder: value.holder,
            lease_ms: value.lease_ms,
            limit: usize::try_from(value.limit).unwrap_or(usize::MAX),
            ignore_retry_delay: value.ignore_retry_delay,
        })
    }
}

impl From<ClearRegressionRequest> for wire::ClearRegressionRequest {
    fn from(value: ClearRegressionRequest) -> Self {
        Self {
            item: value.item.into(),
        }
    }
}

impl TryFrom<wire::ClearRegressionRequest> for ClearRegressionRequest {
    type Error = WireError;
    fn try_from(value: wire::ClearRegressionRequest) -> Result<Self, WireError> {
        Ok(Self {
            item: value.item.try_into()?,
        })
    }
}

impl From<DetachOccurrenceRequest> for wire::DetachOccurrenceRequest {
    fn from(value: DetachOccurrenceRequest) -> Self {
        Self {
            item: value.item.into(),
            occurrence: value.occurrence,
            reason: value.reason,
        }
    }
}

impl TryFrom<wire::DetachOccurrenceRequest> for DetachOccurrenceRequest {
    type Error = WireError;
    fn try_from(value: wire::DetachOccurrenceRequest) -> Result<Self, WireError> {
        Ok(Self {
            item: value.item.try_into()?,
            occurrence: value.occurrence,
            reason: value.reason,
        })
    }
}

impl From<UnmergeFeedbackRequest> for wire::UnmergeFeedbackRequest {
    fn from(value: UnmergeFeedbackRequest) -> Self {
        Self {
            item: value.item.into(),
            reason: value.reason,
        }
    }
}

impl TryFrom<wire::UnmergeFeedbackRequest> for UnmergeFeedbackRequest {
    type Error = WireError;
    fn try_from(value: wire::UnmergeFeedbackRequest) -> Result<Self, WireError> {
        Ok(Self {
            item: value.item.try_into()?,
            reason: value.reason,
        })
    }
}

impl From<MergeFeedbackRequest> for wire::MergeFeedbackRequest {
    fn from(value: MergeFeedbackRequest) -> Self {
        Self {
            survivor: value.survivor.into(),
            loser: value.loser.into(),
            reasoning: value.reasoning,
        }
    }
}

impl TryFrom<wire::MergeFeedbackRequest> for MergeFeedbackRequest {
    type Error = WireError;
    fn try_from(value: wire::MergeFeedbackRequest) -> Result<Self, WireError> {
        Ok(Self {
            survivor: value.survivor.try_into()?,
            loser: value.loser.try_into()?,
            reasoning: value.reasoning,
        })
    }
}

impl From<ReportQuery> for wire::ReportQuery {
    fn from(value: ReportQuery) -> Self {
        Self {
            id: value.id.map(Into::into),
            states: value.states.into_iter().map(Into::into).collect(),
            session_id: value.session_id,
            limit: u64::try_from(value.limit).unwrap_or(u64::MAX),
        }
    }
}

impl TryFrom<wire::ReportQuery> for ReportQuery {
    type Error = WireError;
    fn try_from(value: wire::ReportQuery) -> Result<Self, WireError> {
        Ok(Self {
            id: value.id.map(TryInto::try_into).transpose()?,
            states: value
                .states
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            session_id: value.session_id,
            limit: usize::try_from(value.limit).unwrap_or(usize::MAX),
        })
    }
}

impl From<ReportReceipt> for wire::ReportReceipt {
    fn from(value: ReportReceipt) -> Self {
        Self {
            report: value.report.into(),
            state: value.state.into(),
            item: value.item.map(Into::into),
            message: value.message,
            replayed: value.replayed,
        }
    }
}

impl TryFrom<wire::ReportReceipt> for ReportReceipt {
    type Error = WireError;
    fn try_from(value: wire::ReportReceipt) -> Result<Self, WireError> {
        Ok(Self {
            report: value.report.try_into()?,
            state: value.state.try_into()?,
            item: value.item.map(TryInto::try_into).transpose()?,
            message: value.message,
            replayed: value.replayed,
        })
    }
}

impl From<OccurrenceTranscript> for wire::OccurrenceTranscript {
    fn from(value: OccurrenceTranscript) -> Self {
        Self {
            text: value.text,
            bytes: value.bytes,
            truncated: value.truncated,
            events: value.events,
        }
    }
}

impl TryFrom<wire::OccurrenceTranscript> for OccurrenceTranscript {
    type Error = WireError;
    fn try_from(value: wire::OccurrenceTranscript) -> Result<Self, WireError> {
        Ok(Self {
            text: value.text,
            bytes: value.bytes,
            truncated: value.truncated,
            events: value.events,
        })
    }
}

impl From<ReportFeedbackRequest> for wire::ReportFeedbackRequest {
    fn from(value: ReportFeedbackRequest) -> Self {
        Self {
            report: value.report.into(),
            reporter: value.reporter.into(),
            delivery_id: value.delivery_id,
            transcript: value.transcript.map(Into::into),
            reported_at_ms: value.reported_at_ms,
            imported: value.imported,
            target_origin: value.target_origin,
            destination_unknown: value.destination_unknown,
            session_authority: value.session_authority,
        }
    }
}

impl TryFrom<wire::ReportFeedbackRequest> for ReportFeedbackRequest {
    type Error = WireError;
    fn try_from(value: wire::ReportFeedbackRequest) -> Result<Self, WireError> {
        Ok(Self {
            report: value.report.try_into()?,
            reporter: value.reporter.try_into()?,
            delivery_id: value.delivery_id,
            transcript: value.transcript.map(TryInto::try_into).transpose()?,
            reported_at_ms: value.reported_at_ms,
            imported: value.imported,
            target_origin: value.target_origin,
            destination_unknown: value.destination_unknown,
            session_authority: value.session_authority,
        })
    }
}

impl From<GetTranscriptRequest> for wire::GetTranscriptRequest {
    fn from(value: GetTranscriptRequest) -> Self {
        Self {
            item: value.item.into(),
            occurrence: value.occurrence,
        }
    }
}

impl TryFrom<wire::GetTranscriptRequest> for GetTranscriptRequest {
    type Error = WireError;
    fn try_from(value: wire::GetTranscriptRequest) -> Result<Self, WireError> {
        Ok(Self {
            item: value.item.try_into()?,
            occurrence: value.occurrence,
        })
    }
}

impl From<ExportReportsRequest> for wire::ExportReportsRequest {
    fn from(value: ExportReportsRequest) -> Self {
        Self {
            limit: u64::try_from(value.limit).unwrap_or(u64::MAX),
            after_report_id: value.after_report_id.map(Into::into),
            after_outbox_id: value.after_outbox_id,
        }
    }
}

impl TryFrom<wire::ExportReportsRequest> for ExportReportsRequest {
    type Error = WireError;
    fn try_from(value: wire::ExportReportsRequest) -> Result<Self, WireError> {
        Ok(Self {
            limit: usize::try_from(value.limit).unwrap_or(usize::MAX),
            after_report_id: value.after_report_id.map(TryInto::try_into).transpose()?,
            after_outbox_id: value.after_outbox_id,
        })
    }
}

impl From<ExportReportsPage> for wire::ExportReportsPage {
    fn from(value: ExportReportsPage) -> Self {
        Self {
            reports: value.reports.into_iter().map(Into::into).collect(),
            next_report_id: value.next_report_id.map(Into::into),
            next_outbox_id: value.next_outbox_id,
            has_more: value.has_more,
        }
    }
}

impl TryFrom<wire::ExportReportsPage> for ExportReportsPage {
    type Error = WireError;
    fn try_from(value: wire::ExportReportsPage) -> Result<Self, WireError> {
        Ok(Self {
            reports: value
                .reports
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            next_report_id: value.next_report_id.map(TryInto::try_into).transpose()?,
            next_outbox_id: value.next_outbox_id,
            has_more: value.has_more,
        })
    }
}

impl From<ExportedReport> for wire::ExportedReport {
    fn from(value: ExportedReport) -> Self {
        Self {
            id: value.id.map(Into::into),
            at_ms: value.at_ms,
            delivery_id: value.delivery_id,
            report: value.report.into(),
            reporter: value.reporter.into(),
            transcript: value.transcript.map(Into::into),
            target_origin: value.target_origin,
            destination_unknown: value.destination_unknown,
            session_authority: value.session_authority,
        }
    }
}

impl TryFrom<wire::ExportedReport> for ExportedReport {
    type Error = WireError;
    fn try_from(value: wire::ExportedReport) -> Result<Self, WireError> {
        Ok(Self {
            id: value.id.map(TryInto::try_into).transpose()?,
            at_ms: value.at_ms,
            delivery_id: value.delivery_id,
            report: value.report.try_into()?,
            reporter: value.reporter.try_into()?,
            transcript: value.transcript.map(TryInto::try_into).transpose()?,
            target_origin: value.target_origin,
            destination_unknown: value.destination_unknown,
            session_authority: value.session_authority,
        })
    }
}

impl From<OutboxFlushResult> for wire::OutboxFlushResult {
    fn from(value: OutboxFlushResult) -> Self {
        Self {
            sent: value.sent,
            pending: value.pending,
            failed: value.failed,
            quarantined: value.quarantined,
            last_error: value.last_error,
            skip_owner_work: !value.owner_access,
        }
    }
}

impl TryFrom<wire::OutboxFlushResult> for OutboxFlushResult {
    type Error = WireError;
    fn try_from(value: wire::OutboxFlushResult) -> Result<Self, WireError> {
        Ok(Self {
            sent: value.sent,
            pending: value.pending,
            failed: value.failed,
            quarantined: value.quarantined,
            last_error: value.last_error,
            owner_access: !value.skip_owner_work,
        })
    }
}

impl From<IntakePolicy> for wire::IntakePolicy {
    fn from(value: IntakePolicy) -> Self {
        Self {
            incompatible_intake: value.incompatible_intake.into(),
        }
    }
}

impl TryFrom<wire::IntakePolicy> for IntakePolicy {
    type Error = WireError;
    fn try_from(value: wire::IntakePolicy) -> Result<Self, WireError> {
        Ok(Self {
            incompatible_intake: value.incompatible_intake.try_into()?,
        })
    }
}

impl From<IncompatibleIntake> for wire::IncompatibleIntake {
    fn from(value: IncompatibleIntake) -> Self {
        match value {
            IncompatibleIntake::NewSession => Self::NewSession,
            IncompatibleIntake::Block => Self::Block,
        }
    }
}

impl TryFrom<wire::IncompatibleIntake> for IncompatibleIntake {
    type Error = WireError;
    fn try_from(value: wire::IncompatibleIntake) -> Result<Self, WireError> {
        Ok(match value {
            wire::IncompatibleIntake::NewSession => Self::NewSession,
            wire::IncompatibleIntake::Block => Self::Block,
        })
    }
}

impl From<AppRepository> for wire::AppRepository {
    fn from(value: AppRepository) -> Self {
        Self { path: value.path }
    }
}

impl TryFrom<wire::AppRepository> for AppRepository {
    type Error = WireError;
    fn try_from(value: wire::AppRepository) -> Result<Self, WireError> {
        Ok(Self { path: value.path })
    }
}

impl From<AppRepositoryRequest> for wire::AppRepositoryRequest {
    fn from(value: AppRepositoryRequest) -> Self {
        Self { app: value.app }
    }
}

impl TryFrom<wire::AppRepositoryRequest> for AppRepositoryRequest {
    type Error = WireError;
    fn try_from(value: wire::AppRepositoryRequest) -> Result<Self, WireError> {
        Ok(Self { app: value.app })
    }
}

impl From<ResolveFeedbackRequest> for wire::ResolveFeedbackRequest {
    fn from(value: ResolveFeedbackRequest) -> Self {
        Self {
            id: value.id.into(),
            note: value.note,
            session_id: value.session_id,
            commits: value.commits,
        }
    }
}

impl TryFrom<wire::ResolveFeedbackRequest> for ResolveFeedbackRequest {
    type Error = WireError;
    fn try_from(value: wire::ResolveFeedbackRequest) -> Result<Self, WireError> {
        Ok(Self {
            id: value.id.try_into()?,
            note: value.note,
            session_id: value.session_id,
            commits: value.commits,
        })
    }
}

impl From<TriageTurnEndedRequest> for wire::TriageTurnEndedRequest {
    fn from(value: TriageTurnEndedRequest) -> Self {
        Self {
            id: value.id.into(),
            generation: value.generation,
            turn_id: value.turn_id,
            ending: value.ending.into(),
            detail: value.detail,
            session_authority: value.session_authority,
        }
    }
}

impl TryFrom<wire::TriageTurnEndedRequest> for TriageTurnEndedRequest {
    type Error = WireError;
    fn try_from(value: wire::TriageTurnEndedRequest) -> Result<Self, WireError> {
        Ok(Self {
            id: value.id.try_into()?,
            generation: value.generation,
            turn_id: value.turn_id,
            ending: value.ending.try_into()?,
            detail: value.detail,
            session_authority: value.session_authority,
        })
    }
}

impl From<StartedTriage> for wire::StartedTriage {
    fn from(value: StartedTriage) -> Self {
        Self {
            id: value.id.into(),
            generation: value.generation,
            session_id: value.session_id,
            turn_id: value.turn_id,
            session_authority: value.session_authority,
        }
    }
}

impl TryFrom<wire::StartedTriage> for StartedTriage {
    type Error = WireError;
    fn try_from(value: wire::StartedTriage) -> Result<Self, WireError> {
        Ok(Self {
            id: value.id.try_into()?,
            generation: value.generation,
            session_id: value.session_id,
            turn_id: value.turn_id,
            session_authority: value.session_authority,
        })
    }
}

impl From<StartedTriageQuery> for wire::StartedTriageQuery {
    fn from(value: StartedTriageQuery) -> Self {
        Self {
            limit: u64::try_from(value.limit).unwrap_or(u64::MAX),
            session_authority: value.session_authority,
        }
    }
}

impl TryFrom<wire::StartedTriageQuery> for StartedTriageQuery {
    type Error = WireError;
    fn try_from(value: wire::StartedTriageQuery) -> Result<Self, WireError> {
        Ok(Self {
            limit: usize::try_from(value.limit).unwrap_or(usize::MAX),
            session_authority: value.session_authority,
        })
    }
}

impl From<TriageFailedRequest> for wire::TriageFailedRequest {
    fn from(value: TriageFailedRequest) -> Self {
        Self {
            id: value.id.into(),
            holder: value.holder,
            generation: value.generation,
            reason: value.reason,
            retry: value.retry,
        }
    }
}

impl TryFrom<wire::TriageFailedRequest> for TriageFailedRequest {
    type Error = WireError;
    fn try_from(value: wire::TriageFailedRequest) -> Result<Self, WireError> {
        Ok(Self {
            id: value.id.try_into()?,
            holder: value.holder,
            generation: value.generation,
            reason: value.reason,
            retry: value.retry,
        })
    }
}

impl From<TriageStartedRequest> for wire::TriageStartedRequest {
    fn from(value: TriageStartedRequest) -> Self {
        Self {
            id: value.id.into(),
            holder: value.holder,
            generation: value.generation,
            session_id: value.session_id,
            turn_id: value.turn_id,
            session_authority: value.session_authority,
        }
    }
}

impl TryFrom<wire::TriageStartedRequest> for TriageStartedRequest {
    type Error = WireError;
    fn try_from(value: wire::TriageStartedRequest) -> Result<Self, WireError> {
        Ok(Self {
            id: value.id.try_into()?,
            holder: value.holder,
            generation: value.generation,
            session_id: value.session_id,
            turn_id: value.turn_id,
            session_authority: value.session_authority,
        })
    }
}

impl From<TriageLease> for wire::TriageLease {
    fn from(value: TriageLease) -> Self {
        Self {
            item: value.item.into(),
            generation: value.generation,
            instructions: value.instructions,
            holder: value.holder,
        }
    }
}

impl TryFrom<wire::TriageLease> for TriageLease {
    type Error = WireError;
    fn try_from(value: wire::TriageLease) -> Result<Self, WireError> {
        Ok(Self {
            item: value.item.try_into()?,
            generation: value.generation,
            instructions: value.instructions,
            holder: value.holder,
        })
    }
}

impl From<LeaseDueTriageRequest> for wire::LeaseDueTriageRequest {
    fn from(value: LeaseDueTriageRequest) -> Self {
        Self {
            holder: value.holder,
            lease_ms: value.lease_ms,
            limit: u64::try_from(value.limit).unwrap_or(u64::MAX),
            ignore_retry_delay: value.ignore_retry_delay,
        }
    }
}

impl TryFrom<wire::LeaseDueTriageRequest> for LeaseDueTriageRequest {
    type Error = WireError;
    fn try_from(value: wire::LeaseDueTriageRequest) -> Result<Self, WireError> {
        Ok(Self {
            holder: value.holder,
            lease_ms: value.lease_ms,
            limit: usize::try_from(value.limit).unwrap_or(usize::MAX),
            ignore_retry_delay: value.ignore_retry_delay,
        })
    }
}

impl From<LeaseTriageRequest> for wire::LeaseTriageRequest {
    fn from(value: LeaseTriageRequest) -> Self {
        Self {
            id: value.id.into(),
            holder: value.holder,
            lease_ms: value.lease_ms,
        }
    }
}

impl TryFrom<wire::LeaseTriageRequest> for LeaseTriageRequest {
    type Error = WireError;
    fn try_from(value: wire::LeaseTriageRequest) -> Result<Self, WireError> {
        Ok(Self {
            id: value.id.try_into()?,
            holder: value.holder,
            lease_ms: value.lease_ms,
        })
    }
}

impl From<RequestTriageRequest> for wire::RequestTriageRequest {
    fn from(value: RequestTriageRequest) -> Self {
        Self {
            id: value.id.into(),
        }
    }
}

impl TryFrom<wire::RequestTriageRequest> for RequestTriageRequest {
    type Error = WireError;
    fn try_from(value: wire::RequestTriageRequest) -> Result<Self, WireError> {
        Ok(Self {
            id: value.id.try_into()?,
        })
    }
}

impl From<RecordForTriageRequest> for wire::RecordForTriageRequest {
    fn from(value: RecordForTriageRequest) -> Self {
        Self {
            item: value.item.into(),
            triage: value.triage.into(),
        }
    }
}

impl TryFrom<wire::RecordForTriageRequest> for RecordForTriageRequest {
    type Error = WireError;
    fn try_from(value: wire::RecordForTriageRequest) -> Result<Self, WireError> {
        Ok(Self {
            item: value.item.try_into()?,
            triage: value.triage.try_into()?,
        })
    }
}

impl From<TriageIntent> for wire::TriageIntent {
    fn from(value: TriageIntent) -> Self {
        match value {
            TriageIntent::Requested { instructions } => Self::Requested { instructions },
            TriageIntent::Skipped => Self::Skipped,
        }
    }
}

impl TryFrom<wire::TriageIntent> for TriageIntent {
    type Error = WireError;
    fn try_from(value: wire::TriageIntent) -> Result<Self, WireError> {
        Ok(match value {
            wire::TriageIntent::Requested { instructions } => Self::Requested { instructions },
            wire::TriageIntent::Skipped => Self::Skipped,
        })
    }
}

impl From<RecordFeedbackRequest> for wire::RecordFeedbackRequest {
    fn from(value: RecordFeedbackRequest) -> Self {
        Self {
            app: value.app,
            text: value.text,
            facets: value.facets.into_iter().map(Into::into).collect(),
        }
    }
}

impl TryFrom<wire::RecordFeedbackRequest> for RecordFeedbackRequest {
    type Error = WireError;
    fn try_from(value: wire::RecordFeedbackRequest) -> Result<Self, WireError> {
        Ok(Self {
            app: value.app,
            text: value.text,
            facets: value
                .facets
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
        })
    }
}

impl From<ClaimIntakeSessionRequest> for wire::ClaimIntakeSessionRequest {
    fn from(value: ClaimIntakeSessionRequest) -> Self {
        Self {
            expected: value.expected,
            session_id: value.session_id,
        }
    }
}

impl TryFrom<wire::ClaimIntakeSessionRequest> for ClaimIntakeSessionRequest {
    type Error = WireError;
    fn try_from(value: wire::ClaimIntakeSessionRequest) -> Result<Self, WireError> {
        Ok(Self {
            expected: value.expected,
            session_id: value.session_id,
        })
    }
}

impl From<IntakeSession> for wire::IntakeSession {
    fn from(value: IntakeSession) -> Self {
        Self {
            session_id: value.session_id,
        }
    }
}

impl TryFrom<wire::IntakeSession> for IntakeSession {
    type Error = WireError;
    fn try_from(value: wire::IntakeSession) -> Result<Self, WireError> {
        Ok(Self {
            session_id: value.session_id,
        })
    }
}

impl From<DetachFeedbackRequest> for wire::DetachFeedbackRequest {
    fn from(value: DetachFeedbackRequest) -> Self {
        Self {
            id: value.id.into(),
            ordinal: value.ordinal,
            actor: value.actor.into(),
        }
    }
}

impl TryFrom<wire::DetachFeedbackRequest> for DetachFeedbackRequest {
    type Error = WireError;
    fn try_from(value: wire::DetachFeedbackRequest) -> Result<Self, WireError> {
        Ok(Self {
            id: value.id.try_into()?,
            ordinal: value.ordinal,
            actor: value.actor.try_into()?,
        })
    }
}

impl From<UpdateFeedbackRequest> for wire::UpdateFeedbackRequest {
    fn from(value: UpdateFeedbackRequest) -> Self {
        Self {
            id: value.id.into(),
            set: value.set.into(),
            add_tags: value.add_tags.into_iter().collect(),
            remove_tags: value.remove_tags.into_iter().collect(),
            clear: value.clear.into_iter().map(Into::into).collect(),
            set_facets: value.set_facets.into_iter().map(Into::into).collect(),
            remove_facets: value.remove_facets.into_iter().collect(),
            retriage: value.retriage,
        }
    }
}

impl TryFrom<wire::UpdateFeedbackRequest> for UpdateFeedbackRequest {
    type Error = WireError;
    fn try_from(value: wire::UpdateFeedbackRequest) -> Result<Self, WireError> {
        Ok(Self {
            id: value.id.try_into()?,
            set: value.set.try_into()?,
            add_tags: value.add_tags.into_iter().collect(),
            remove_tags: value.remove_tags.into_iter().collect(),
            clear: value
                .clear
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            set_facets: value
                .set_facets
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            remove_facets: value.remove_facets.into_iter().collect(),
            retriage: value.retriage,
        })
    }
}

impl From<AnswerFeedbackRequest> for wire::AnswerFeedbackRequest {
    fn from(value: AnswerFeedbackRequest) -> Self {
        Self {
            id: value.id.into(),
            question: value.question,
            answer: value.answer,
            retriage: value.retriage,
        }
    }
}

impl TryFrom<wire::AnswerFeedbackRequest> for AnswerFeedbackRequest {
    type Error = WireError;
    fn try_from(value: wire::AnswerFeedbackRequest) -> Result<Self, WireError> {
        Ok(Self {
            id: value.id.try_into()?,
            question: value.question,
            answer: value.answer,
            retriage: value.retriage,
        })
    }
}

impl From<NoteFeedbackRequest> for wire::NoteFeedbackRequest {
    fn from(value: NoteFeedbackRequest) -> Self {
        Self {
            id: value.id.into(),
            actor: value.actor.into(),
            text: value.text,
            retriage: value.retriage,
        }
    }
}

impl TryFrom<wire::NoteFeedbackRequest> for NoteFeedbackRequest {
    type Error = WireError;
    fn try_from(value: wire::NoteFeedbackRequest) -> Result<Self, WireError> {
        Ok(Self {
            id: value.id.try_into()?,
            actor: value.actor.try_into()?,
            text: value.text,
            retriage: value.retriage,
        })
    }
}

impl From<EditFeedbackRequest> for wire::EditFeedbackRequest {
    fn from(value: EditFeedbackRequest) -> Self {
        Self {
            id: value.id.into(),
            text: value.text,
            retriage: value.retriage,
        }
    }
}

impl TryFrom<wire::EditFeedbackRequest> for EditFeedbackRequest {
    type Error = WireError;
    fn try_from(value: wire::EditFeedbackRequest) -> Result<Self, WireError> {
        Ok(Self {
            id: value.id.try_into()?,
            text: value.text,
            retriage: value.retriage,
        })
    }
}

impl From<AttachFeedbackRequest> for wire::AttachFeedbackRequest {
    fn from(value: AttachFeedbackRequest) -> Self {
        Self {
            id: value.id.into(),
            source: value.source,
            name: value.name,
            media_type: value.media_type,
            description: value.description,
            sensitive: value.sensitive,
        }
    }
}

impl TryFrom<wire::AttachFeedbackRequest> for AttachFeedbackRequest {
    type Error = WireError;
    fn try_from(value: wire::AttachFeedbackRequest) -> Result<Self, WireError> {
        Ok(Self {
            id: value.id.try_into()?,
            source: value.source,
            name: value.name,
            media_type: value.media_type,
            description: value.description,
            sensitive: value.sensitive,
        })
    }
}

impl From<LinkFeedbackRequest> for wire::LinkFeedbackRequest {
    fn from(value: LinkFeedbackRequest) -> Self {
        Self {
            from: value.from.into(),
            to: value.to.into(),
            kind: value.kind.into(),
        }
    }
}

impl TryFrom<wire::LinkFeedbackRequest> for LinkFeedbackRequest {
    type Error = WireError;
    fn try_from(value: wire::LinkFeedbackRequest) -> Result<Self, WireError> {
        Ok(Self {
            from: value.from.try_into()?,
            to: value.to.try_into()?,
            kind: value.kind.try_into()?,
        })
    }
}

impl From<SetFeedbackStatusRequest> for wire::SetFeedbackStatusRequest {
    fn from(value: SetFeedbackStatusRequest) -> Self {
        Self {
            id: value.id.into(),
            status: value.status.into(),
            actor: value.actor.into(),
            note: value.note,
            session_id: value.session_id,
            commits: value.commits,
        }
    }
}

impl TryFrom<wire::SetFeedbackStatusRequest> for SetFeedbackStatusRequest {
    type Error = WireError;
    fn try_from(value: wire::SetFeedbackStatusRequest) -> Result<Self, WireError> {
        Ok(Self {
            id: value.id.try_into()?,
            status: value.status.try_into()?,
            actor: value.actor.try_into()?,
            note: value.note,
            session_id: value.session_id,
            commits: value.commits,
        })
    }
}

impl From<TriageFeedbackRequest> for wire::TriageFeedbackRequest {
    fn from(value: TriageFeedbackRequest) -> Self {
        Self {
            id: value.id.into(),
            triage: value.triage.into(),
        }
    }
}

impl TryFrom<wire::TriageFeedbackRequest> for TriageFeedbackRequest {
    type Error = WireError;
    fn try_from(value: wire::TriageFeedbackRequest) -> Result<Self, WireError> {
        Ok(Self {
            id: value.id.try_into()?,
            triage: value.triage.try_into()?,
        })
    }
}

impl From<FeedbackPage> for wire::FeedbackPage {
    fn from(value: FeedbackPage) -> Self {
        Self {
            items: value.items.into_iter().map(Into::into).collect(),
            next_before: value.next_before.map(Into::into),
            next_offset: value
                .next_offset
                .map(|value| u64::try_from(value).unwrap_or(u64::MAX)),
        }
    }
}

impl TryFrom<wire::FeedbackPage> for FeedbackPage {
    type Error = WireError;
    fn try_from(value: wire::FeedbackPage) -> Result<Self, WireError> {
        Ok(Self {
            items: value
                .items
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            next_before: value.next_before.map(TryInto::try_into).transpose()?,
            next_offset: value
                .next_offset
                .map(|value| usize::try_from(value).unwrap_or(usize::MAX)),
        })
    }
}

impl From<FeedbackQuery> for wire::FeedbackQuery {
    fn from(value: FeedbackQuery) -> Self {
        Self {
            app: value.app,
            statuses: value.statuses.into_iter().map(Into::into).collect(),
            triage_state: value.triage_state.map(Into::into),
            category: value.category,
            tags: value.tags.into_iter().collect(),
            facets: value.facets,
            text: value.text,
            before: value.before.map(Into::into),
            limit: u64::try_from(value.limit).unwrap_or(u64::MAX),
            reporter: value.reporter.map(Into::into),
            order: value.order.into(),
            offset: value
                .offset
                .map(|value| u64::try_from(value).unwrap_or(u64::MAX)),
        }
    }
}

impl TryFrom<wire::FeedbackQuery> for FeedbackQuery {
    type Error = WireError;
    fn try_from(value: wire::FeedbackQuery) -> Result<Self, WireError> {
        Ok(Self {
            app: value.app,
            statuses: value
                .statuses
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            triage_state: value.triage_state.map(TryInto::try_into).transpose()?,
            category: value.category,
            tags: value.tags.into_iter().collect(),
            facets: value.facets,
            text: value.text,
            before: value.before.map(TryInto::try_into).transpose()?,
            limit: usize::try_from(value.limit).unwrap_or(usize::MAX),
            reporter: value.reporter.map(TryInto::try_into).transpose()?,
            order: value.order.try_into()?,
            offset: value
                .offset
                .map(|value| usize::try_from(value).unwrap_or(usize::MAX)),
        })
    }
}

impl From<ListOrder> for wire::ListOrder {
    fn from(value: ListOrder) -> Self {
        match value {
            ListOrder::Newest => Self::Newest,
            ListOrder::Occurrences => Self::Occurrences,
            ListOrder::LastSeen => Self::LastSeen,
        }
    }
}

impl TryFrom<wire::ListOrder> for ListOrder {
    type Error = WireError;
    fn try_from(value: wire::ListOrder) -> Result<Self, WireError> {
        Ok(match value {
            wire::ListOrder::Newest => Self::Newest,
            wire::ListOrder::Occurrences => Self::Occurrences,
            wire::ListOrder::LastSeen => Self::LastSeen,
        })
    }
}

impl From<GetFeedbackRequest> for wire::GetFeedbackRequest {
    fn from(value: GetFeedbackRequest) -> Self {
        Self {
            id: value.id.into(),
        }
    }
}

impl TryFrom<wire::GetFeedbackRequest> for GetFeedbackRequest {
    type Error = WireError;
    fn try_from(value: wire::GetFeedbackRequest) -> Result<Self, WireError> {
        Ok(Self {
            id: value.id.try_into()?,
        })
    }
}

/// A domain value and the generated type it crosses the contract as.
pub trait Wire: Sized {
    /// The generated type.
    type Wire;

    /// The value as it crosses the contract.
    fn to_wire(self) -> Self::Wire;

    /// Read a value that crossed the contract.
    ///
    /// # Errors
    /// [`WireError`] when the domain cannot represent the value.
    fn from_wire(value: Self::Wire) -> Result<Self, WireError>;
}

impl Wire for () {
    type Wire = ();

    fn to_wire(self) {}

    fn from_wire((): ()) -> Result<Self, WireError> {
        Ok(())
    }
}

impl<T: Wire> Wire for Option<T> {
    type Wire = Option<T::Wire>;

    fn to_wire(self) -> Self::Wire {
        self.map(T::to_wire)
    }

    fn from_wire(value: Self::Wire) -> Result<Self, WireError> {
        value.map(T::from_wire).transpose()
    }
}

impl<T: Wire> Wire for Vec<T> {
    type Wire = Vec<T::Wire>;

    fn to_wire(self) -> Self::Wire {
        self.into_iter().map(T::to_wire).collect()
    }

    fn from_wire(value: Self::Wire) -> Result<Self, WireError> {
        value.into_iter().map(T::from_wire).collect()
    }
}

macro_rules! wire_types {
    ($($domain:ident),+ $(,)?) => {
        $(
            impl Wire for $domain {
                type Wire = wire::$domain;

                fn to_wire(self) -> Self::Wire {
                    self.into()
                }

                fn from_wire(value: Self::Wire) -> Result<Self, WireError> {
                    value.try_into()
                }
            }
        )+
    };
}

wire_types!(
    RecordFeedbackRequest,
    GetFeedbackRequest,
    FeedbackQuery,
    FeedbackPage,
    FeedbackItem,
    TriageFeedbackRequest,
    SetFeedbackStatusRequest,
    LinkFeedbackRequest,
    AttachFeedbackRequest,
    EditFeedbackRequest,
    NoteFeedbackRequest,
    AnswerFeedbackRequest,
    UpdateFeedbackRequest,
    DetachFeedbackRequest,
    IntakeSession,
    ClaimIntakeSessionRequest,
    RecordForTriageRequest,
    RequestTriageRequest,
    LeaseTriageRequest,
    LeaseDueTriageRequest,
    TriageLease,
    TriageStartedRequest,
    TriageFailedRequest,
    StartedTriageQuery,
    StartedTriage,
    TriageTurnEndedRequest,
    ResolveFeedbackRequest,
    AppRepositoryRequest,
    AppRepository,
    IntakePolicy,
    ReportFeedbackRequest,
    ReportReceipt,
    ReportQuery,
    StoredReport,
    MergeFeedbackRequest,
    UnmergeFeedbackRequest,
    DetachOccurrenceRequest,
    ClearRegressionRequest,
    LeaseAdjudicationRequest,
    AdjudicationBatch,
    AdjudicationStartedRequest,
    AdjudicationFailedRequest,
    StartedAdjudication,
    AdjudicationDeliveryRequest,
    AdjudicationDelivery,
    AdjudicationTurnEndedRequest,
    NoticeQuery,
    ReportNotice,
    NoticesShownRequest,
    FeedbackStats,
    OccurrenceTranscript,
    GetTranscriptRequest,
    ExportReportsRequest,
    ExportReportsPage,
    ExportedReport,
    OutboxFlushResult,
);

/// One `feedback/v1` operation: its generated endpoint and the domain request and response
/// it carries.
pub trait Operation: bmux_plugin_sdk::TypedServiceEndpoint {
    /// The domain request.
    type Asked;
    /// The domain response.
    type Answer: Wire<Wire = Self::Response>;

    /// The endpoint's request carrying `asked`.
    fn request(asked: Self::Asked) -> Self::Request;

    /// The domain request an endpoint request carries.
    ///
    /// # Errors
    /// [`WireError`] when the domain cannot represent it.
    fn asked(request: Self::Request) -> Result<Self::Asked, WireError>;
}

macro_rules! operations {
    ($($endpoint:ident($request:ident: $asked:ty) -> $answer:ty;)+) => {
        $(
            impl Operation for client::$endpoint {
                type Asked = $asked;
                type Answer = $answer;

                fn request(asked: $asked) -> client::$request {
                    client::$request {
                        request: asked.to_wire(),
                    }
                }

                fn asked(request: client::$request) -> Result<$asked, WireError> {
                    <$asked>::from_wire(request.request)
                }
            }
        )+
    };
}

macro_rules! bare_operations {
    ($($endpoint:ident -> $answer:ty;)+) => {
        $(
            impl Operation for client::$endpoint {
                type Asked = ();
                type Answer = $answer;

                fn request((): ()) {}

                fn asked((): ()) -> Result<(), WireError> {
                    Ok(())
                }
            }
        )+
    };
}

use crate::contract::client;

operations! {
    RecordFeedbackEndpoint(RecordFeedbackRequest: RecordFeedbackRequest) -> FeedbackItem;
    GetEndpoint(GetRequest: GetFeedbackRequest) -> FeedbackItem;
    ListFeedbackEndpoint(ListFeedbackRequest: FeedbackQuery) -> FeedbackPage;
    TriageEndpoint(TriageRequest: TriageFeedbackRequest) -> FeedbackItem;
    SetStatusEndpoint(SetStatusRequest: SetFeedbackStatusRequest) -> FeedbackItem;
    LinkEndpoint(LinkRequest: LinkFeedbackRequest) -> FeedbackItem;
    AttachEndpoint(AttachRequest: AttachFeedbackRequest) -> FeedbackItem;
    EditEndpoint(EditRequest: EditFeedbackRequest) -> FeedbackItem;
    NoteEndpoint(NoteRequest: NoteFeedbackRequest) -> FeedbackItem;
    AgentNoteEndpoint(AgentNoteRequest: NoteFeedbackRequest) -> FeedbackItem;
    AnswerEndpoint(AnswerRequest: AnswerFeedbackRequest) -> FeedbackItem;
    UpdateEndpoint(UpdateRequest: UpdateFeedbackRequest) -> FeedbackItem;
    DetachEndpoint(DetachRequest: DetachFeedbackRequest) -> FeedbackItem;
    ClaimIntakeSessionEndpoint(ClaimIntakeSessionRequest: ClaimIntakeSessionRequest) -> IntakeSession;
    RecordForTriageEndpoint(RecordForTriageRequest: RecordForTriageRequest) -> FeedbackItem;
    RequestTriageEndpoint(RequestTriageRequest: RequestTriageRequest) -> FeedbackItem;
    LeaseTriageEndpoint(LeaseTriageRequest: LeaseTriageRequest) -> Option<TriageLease>;
    LeaseDueTriageEndpoint(LeaseDueTriageRequest: LeaseDueTriageRequest) -> Vec<TriageLease>;
    TriageStartedEndpoint(TriageStartedRequest: TriageStartedRequest) -> FeedbackItem;
    TriageFailedEndpoint(TriageFailedRequest: TriageFailedRequest) -> FeedbackItem;
    StartedTriagesEndpoint(StartedTriagesRequest: StartedTriageQuery) -> Vec<StartedTriage>;
    TriageTurnEndedEndpoint(TriageTurnEndedRequest: TriageTurnEndedRequest) -> FeedbackItem;
    ResolveEndpoint(ResolveRequest: ResolveFeedbackRequest) -> FeedbackItem;
    AppRepositoryEndpoint(AppRepositoryRequest: AppRepositoryRequest) -> AppRepository;
    ReportEndpoint(ReportRequest: ReportFeedbackRequest) -> ReportReceipt;
    ReportsEndpoint(ReportsRequest: ReportQuery) -> Vec<StoredReport>;
    MergeEndpoint(MergeRequest: MergeFeedbackRequest) -> FeedbackItem;
    UnmergeEndpoint(UnmergeRequest: UnmergeFeedbackRequest) -> FeedbackItem;
    DetachOccurrenceEndpoint(DetachOccurrenceRequest: DetachOccurrenceRequest) -> FeedbackItem;
    ClearRegressionEndpoint(ClearRegressionRequest: ClearRegressionRequest) -> FeedbackItem;
    LeaseAdjudicationEndpoint(LeaseAdjudicationRequest: LeaseAdjudicationRequest) -> Option<AdjudicationBatch>;
    AdjudicationStartedEndpoint(AdjudicationStartedRequest: AdjudicationStartedRequest) -> ();
    AdjudicationFailedEndpoint(AdjudicationFailedRequest: AdjudicationFailedRequest) -> ();
    StartedAdjudicationsEndpoint(StartedAdjudicationsRequest: StartedTriageQuery) -> Vec<StartedAdjudication>;
    AdjudicationDeliveryEndpoint(AdjudicationDeliveryRequest: AdjudicationDeliveryRequest) -> Option<AdjudicationDelivery>;
    AdjudicationTurnEndedEndpoint(AdjudicationTurnEndedRequest: AdjudicationTurnEndedRequest) -> ();
    PendingNoticesEndpoint(PendingNoticesRequest: NoticeQuery) -> Vec<ReportNotice>;
    NoticesShownEndpoint(NoticesShownRequest: NoticesShownRequest) -> ();
    GetTranscriptEndpoint(GetTranscriptRequest: GetTranscriptRequest) -> OccurrenceTranscript;
    ExportReportsEndpoint(ExportReportsRequest: ExportReportsRequest) -> ExportReportsPage;
}

bare_operations! {
    IntakeSessionEndpoint -> IntakeSession;
    IntakePolicyEndpoint -> IntakePolicy;
    StatsEndpoint -> FeedbackStats;
    SettleReportsEndpoint -> Vec<ReportReceipt>;
    FlushOutboxEndpoint -> OutboxFlushResult;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Values as the store writes them today: they keep reading into the domain types, and cross
    /// the contract and back unchanged.
    #[test]
    fn stored_records_read_and_cross_the_contract_unchanged() {
        let triage: Triage = serde_json::from_str(
            r#"{"title":"Copy fails","category":"bug","severity":"high","tags":["copy","ui"],"open_questions":["Which file?"]}"#,
        )
        .unwrap();
        assert_eq!(triage.tags.len(), 2);
        assert_eq!(
            Triage::try_from(wire::Triage::from(triage.clone())),
            Ok(triage)
        );

        let change: StatusChange = serde_json::from_str(
            r#"{"by":"agent","at_ms":7,"note":"fixed","session_id":"s-1","commits":["abc123"]}"#,
        )
        .unwrap();
        assert_eq!(
            StatusChange::try_from(wire::StatusChange::from(change.clone())),
            Ok(change)
        );

        let event: FeedbackEvent = serde_json::from_str(
            r#"{"at_ms":9,"by":"user","change":"status_changed","from":"open","to":"verified","note":"works"}"#,
        )
        .unwrap();
        assert_eq!(
            FeedbackEvent::try_from(wire::FeedbackEvent::from(event.clone())),
            Ok(event)
        );

        let overrides: TriageOverrides =
            serde_json::from_str(r#"{"title":"Mine","tags":["a"]}"#).unwrap();
        assert_eq!(
            TriageOverrides::try_from(wire::TriageOverrides::from(overrides.clone())),
            Ok(overrides)
        );

        // A status or change a newer build wrote reads as unrecognized, and crosses as such.
        let future: FeedbackEvent =
            serde_json::from_str(r#"{"at_ms":1,"by":"agent","change":"teleported"}"#).unwrap();
        assert_eq!(future.change, FeedbackChange::Unrecognized);
        assert_eq!(
            FeedbackStatus::parse("archived_later"),
            FeedbackStatus::Unrecognized
        );
        assert_eq!(
            FeedbackEvent::try_from(wire::FeedbackEvent::from(future.clone())),
            Ok(future)
        );
    }

    #[test]
    fn a_fingerprint_that_does_not_parse_is_refused() {
        assert!(matches!(
            Fingerprint::try_from(wire::Fingerprint("not a fingerprint".to_owned())),
            Err(WireError::Fingerprint(_))
        ));
    }
}
