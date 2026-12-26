//! Conversions between the persisted derivation domain types and `session-derivation/v1`.
//!
//! Derivation receipts store `SessionDerivationRequest` and
//! `SessionDerivationOperationSnapshot` in their serde form, so the domain types stay the
//! persisted source of truth and convert here at the contract boundary. A terminal success
//! crosses as the derived session's identity and display title, not the whole summary.

use super::contract;
use bcode_session_models::{
    SessionDerivationLineage, SessionDerivationOperationId, SessionDerivationOperationSnapshot,
    SessionDerivationPhase, SessionDerivationProgress, SessionDerivationPromptCandidate,
    SessionDerivationPromptPage, SessionDerivationPromptPosition, SessionDerivationPromptQuery,
    SessionDerivationRequest, SessionDerivationSourcePolicy, SessionDerivationSourceSnapshot,
    SessionDerivationTerminalOutcome, SessionId,
};
use std::path::PathBuf;

/// A domain value the contract cannot carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireError {
    /// A working directory is not valid UTF-8.
    NonUtf8Path,
}

impl std::fmt::Display for WireError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NonUtf8Path => formatter.write_str("session derivation path is not UTF-8"),
        }
    }
}

impl std::error::Error for WireError {}

fn path_text(path: PathBuf) -> Result<String, WireError> {
    path.into_os_string()
        .into_string()
        .map_err(|_| WireError::NonUtf8Path)
}

impl TryFrom<SessionDerivationSourceSnapshot> for contract::SourceSnapshot {
    type Error = WireError;

    fn try_from(snapshot: SessionDerivationSourceSnapshot) -> Result<Self, Self::Error> {
        Ok(Self {
            version: snapshot.version,
            session_id: snapshot.session_id.into(),
            generation: snapshot.generation,
            latest_sequence: snapshot.latest_sequence,
            title: snapshot.title,
            working_directory: path_text(snapshot.working_directory)?,
        })
    }
}

impl From<contract::SourceSnapshot> for SessionDerivationSourceSnapshot {
    fn from(snapshot: contract::SourceSnapshot) -> Self {
        Self {
            version: snapshot.version,
            session_id: SessionId::from(snapshot.session_id),
            generation: snapshot.generation,
            latest_sequence: snapshot.latest_sequence,
            title: snapshot.title,
            working_directory: PathBuf::from(snapshot.working_directory),
        }
    }
}

impl From<SessionDerivationSourcePolicy> for contract::SourcePolicy {
    fn from(policy: SessionDerivationSourcePolicy) -> Self {
        match policy {
            SessionDerivationSourcePolicy::ExactGeneration => Self::ExactGeneration,
            SessionDerivationSourcePolicy::StablePrefix => Self::StablePrefix,
        }
    }
}

impl From<contract::SourcePolicy> for SessionDerivationSourcePolicy {
    fn from(policy: contract::SourcePolicy) -> Self {
        match policy {
            contract::SourcePolicy::ExactGeneration => Self::ExactGeneration,
            contract::SourcePolicy::StablePrefix => Self::StablePrefix,
        }
    }
}

impl From<SessionDerivationLineage> for contract::Lineage {
    fn from(lineage: SessionDerivationLineage) -> Self {
        Self {
            producer: lineage.producer,
            operation_kind: lineage.operation_kind,
            selected_source_sequence: lineage.selected_source_sequence,
        }
    }
}

impl From<contract::Lineage> for SessionDerivationLineage {
    fn from(lineage: contract::Lineage) -> Self {
        Self {
            producer: lineage.producer,
            operation_kind: lineage.operation_kind,
            selected_source_sequence: lineage.selected_source_sequence,
        }
    }
}

impl TryFrom<SessionDerivationRequest> for contract::DeriveRequest {
    type Error = WireError;

    fn try_from(request: SessionDerivationRequest) -> Result<Self, Self::Error> {
        Ok(Self {
            version: request.version,
            operation_id: request.operation_id.0.into(),
            idempotency_key: request.idempotency_key,
            source: request.source.try_into()?,
            source_policy: request.source_policy.into(),
            cutoff_sequence: request.cutoff_sequence,
            destination_working_directory: request
                .destination_working_directory
                .map(path_text)
                .transpose()?,
            destination_name: request.destination_name,
            initial_draft: request.initial_draft,
            lineage: request.lineage.into(),
        })
    }
}

impl From<contract::DeriveRequest> for SessionDerivationRequest {
    fn from(request: contract::DeriveRequest) -> Self {
        Self {
            version: request.version,
            operation_id: SessionDerivationOperationId(request.operation_id.into()),
            idempotency_key: request.idempotency_key,
            source: request.source.into(),
            source_policy: request.source_policy.into(),
            cutoff_sequence: request.cutoff_sequence,
            destination_working_directory: request.destination_working_directory.map(PathBuf::from),
            destination_name: request.destination_name,
            initial_draft: request.initial_draft,
            lineage: request.lineage.into(),
        }
    }
}

/// The session and bounded query a `prompts` request asks for.
#[must_use]
pub fn prompt_query(
    request: &contract::PromptsRequest,
) -> (SessionId, SessionDerivationPromptQuery) {
    (
        SessionId::from(request.session_id),
        SessionDerivationPromptQuery {
            generation: request.generation,
            before_sequence: request.before_sequence,
            limit: usize::try_from(request.limit).unwrap_or(usize::MAX),
        },
    )
}

impl From<SessionDerivationPromptCandidate> for contract::PromptCandidate {
    fn from(candidate: SessionDerivationPromptCandidate) -> Self {
        Self {
            sequence: candidate.sequence,
            timestamp_ms: candidate.timestamp_ms,
            preview: candidate.preview,
            truncated: candidate.truncated,
        }
    }
}

impl From<SessionDerivationPromptPosition> for contract::PromptPosition {
    fn from(position: SessionDerivationPromptPosition) -> Self {
        Self {
            text: position.text,
            cutoff_sequence: position.cutoff_sequence,
        }
    }
}

impl From<SessionDerivationPromptPage> for contract::PromptPage {
    fn from(page: SessionDerivationPromptPage) -> Self {
        Self {
            session_id: page.session_id.into(),
            generation: page.generation,
            candidates: page.candidates.into_iter().map(Into::into).collect(),
            next_before_sequence: page.next_before_sequence,
            has_more: page.has_more,
        }
    }
}

impl From<SessionDerivationTerminalOutcome> for contract::TerminalOutcome {
    fn from(outcome: SessionDerivationTerminalOutcome) -> Self {
        match outcome {
            SessionDerivationTerminalOutcome::Succeeded { session } => Self::Succeeded {
                session: contract::DerivedSession {
                    session_id: session.id.into(),
                    title: session.display_title().to_owned(),
                },
            },
            SessionDerivationTerminalOutcome::Cancelled => Self::Cancelled,
            SessionDerivationTerminalOutcome::Failed { code, message } => {
                Self::Failed { code, message }
            }
        }
    }
}

impl From<SessionDerivationPhase> for contract::Phase {
    fn from(phase: SessionDerivationPhase) -> Self {
        match phase {
            SessionDerivationPhase::Validating => Self::Validating,
            SessionDerivationPhase::Copying => Self::Copying,
            SessionDerivationPhase::Finalizing => Self::Finalizing,
            SessionDerivationPhase::Publishing => Self::Publishing,
        }
    }
}

impl From<SessionDerivationProgress> for contract::Progress {
    fn from(progress: SessionDerivationProgress) -> Self {
        Self {
            phase: progress.phase.into(),
            copied_events: progress.copied_events,
            copied_bytes: progress.copied_bytes,
            source_cutoff_sequence: progress.source_cutoff_sequence,
        }
    }
}

impl From<SessionDerivationOperationSnapshot> for contract::OperationSnapshot {
    fn from(snapshot: SessionDerivationOperationSnapshot) -> Self {
        Self {
            version: snapshot.version,
            operation_id: snapshot.operation_id.0.into(),
            revision: snapshot.revision,
            progress: snapshot.progress.into(),
            outcome: snapshot.outcome.map(Into::into),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A derivation receipt's request and snapshot in the stored format.
    const STORED_REQUEST: &str = r#"{
        "version": 1,
        "operation_id": "0b8e6c62-5f2c-4a39-9d55-4c3fb3f1b8a1",
        "idempotency_key": "fork-1",
        "source": {
            "version": 1,
            "session_id": "6f0c2a8e-1d4b-4a7e-9b3c-2e5d8f1a7c90",
            "generation": 42,
            "latest_sequence": 17,
            "title": "Parser repair",
            "working_directory": "/work/parser"
        },
        "source_policy": "stable_prefix",
        "cutoff_sequence": 11,
        "destination_name": "[fork] Parser repair",
        "initial_draft": "retry the parser",
        "lineage": {
            "producer": "bcode.session-derivation",
            "operation_kind": "bcode.session-derivation/fork",
            "selected_source_sequence": 12
        }
    }"#;

    const STORED_SNAPSHOT: &str = r#"{
        "version": 1,
        "operation_id": "0b8e6c62-5f2c-4a39-9d55-4c3fb3f1b8a1",
        "revision": 3,
        "progress": {
            "phase": "publishing",
            "copied_events": 11,
            "copied_bytes": 2048,
            "source_cutoff_sequence": 11
        },
        "outcome": { "status": "failed", "code": "source_changed", "message": "changed" }
    }"#;

    #[test]
    fn stored_requests_cross_the_contract_unchanged() {
        let stored: SessionDerivationRequest = serde_json::from_str(STORED_REQUEST).unwrap();
        let wire = contract::DeriveRequest::try_from(stored.clone()).unwrap();
        assert_eq!(wire.source_policy, contract::SourcePolicy::StablePrefix);
        assert_eq!(wire.source.working_directory, "/work/parser");
        assert_eq!(wire.lineage.selected_source_sequence, Some(12));
        assert_eq!(SessionDerivationRequest::from(wire), stored);

        // A stored request written before the source policy existed reads as exact.
        let mut legacy: serde_json::Value = serde_json::from_str(STORED_REQUEST).unwrap();
        legacy.as_object_mut().unwrap().remove("source_policy");
        let legacy: SessionDerivationRequest = serde_json::from_value(legacy).unwrap();
        assert_eq!(
            contract::DeriveRequest::try_from(legacy)
                .unwrap()
                .source_policy,
            contract::SourcePolicy::ExactGeneration
        );
    }

    #[test]
    fn stored_snapshots_cross_the_contract() {
        let stored: SessionDerivationOperationSnapshot =
            serde_json::from_str(STORED_SNAPSHOT).unwrap();
        let wire = contract::OperationSnapshot::from(stored);
        assert_eq!(wire.revision, 3);
        assert_eq!(wire.progress.phase, contract::Phase::Publishing);
        assert_eq!(
            wire.outcome,
            Some(contract::TerminalOutcome::Failed {
                code: "source_changed".into(),
                message: "changed".into(),
            })
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_working_directories_do_not_cross() {
        use std::os::unix::ffi::OsStringExt;
        let mut request: SessionDerivationRequest = serde_json::from_str(STORED_REQUEST).unwrap();
        request.source.working_directory =
            PathBuf::from(std::ffi::OsString::from_vec(vec![0x2f, 0xff]));
        assert_eq!(
            contract::DeriveRequest::try_from(request),
            Err(WireError::NonUtf8Path)
        );
    }
}
