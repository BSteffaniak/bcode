//! Conversions between the composer domain types and the `composer/v1` records.
//!
//! The contract crosses offsets and bounds as `u64`; the domain keeps `usize`. An offset
//! beyond `usize` saturates to `usize::MAX`, which no document holds, so validation then
//! refuses it.

use super::{
    ComposerAction, ComposerActivation, ComposerCandidate, ComposerContinuation, ComposerDocument,
    ComposerEdit, ComposerPresentation, ComposerSearchRequest, ComposerSnapshot,
    ComposerSnapshotState, ComposerTextRange, contract,
};

fn offset(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

fn wire_offset(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

impl From<contract::TextRange> for ComposerTextRange {
    fn from(range: contract::TextRange) -> Self {
        Self {
            start: offset(range.start),
            end: offset(range.end),
        }
    }
}

impl From<ComposerTextRange> for contract::TextRange {
    fn from(range: ComposerTextRange) -> Self {
        Self {
            start: wire_offset(range.start),
            end: wire_offset(range.end),
        }
    }
}

impl From<contract::ComposerDocument> for ComposerDocument {
    fn from(document: contract::ComposerDocument) -> Self {
        Self {
            document_id: document.document_id,
            revision: document.revision,
            text: document.text,
            cursor: offset(document.cursor),
            selection: document.selection.map(Into::into),
        }
    }
}

impl From<ComposerDocument> for contract::ComposerDocument {
    fn from(document: ComposerDocument) -> Self {
        Self {
            document_id: document.document_id,
            revision: document.revision,
            text: document.text,
            cursor: wire_offset(document.cursor),
            selection: document.selection.map(Into::into),
        }
    }
}

impl From<contract::ComposerActivation> for ComposerActivation {
    fn from(activation: contract::ComposerActivation) -> Self {
        Self {
            range: activation.range.into(),
            query: activation.query,
        }
    }
}

impl From<ComposerActivation> for contract::ComposerActivation {
    fn from(activation: ComposerActivation) -> Self {
        Self {
            range: activation.range.into(),
            query: activation.query,
        }
    }
}

impl From<contract::ComposerSearchRequest> for ComposerSearchRequest {
    fn from(request: contract::ComposerSearchRequest) -> Self {
        Self {
            contribution_id: request.contribution_id,
            request_id: request.request_id,
            document: request.document.into(),
            activation: request.activation.into(),
            max_results: offset(request.max_results),
            interaction_state: request.interaction_state,
            action_id: request.action_id,
        }
    }
}

impl From<ComposerSearchRequest> for contract::ComposerSearchRequest {
    fn from(request: ComposerSearchRequest) -> Self {
        Self {
            contribution_id: request.contribution_id,
            request_id: request.request_id,
            document: request.document.into(),
            activation: request.activation.into(),
            max_results: wire_offset(request.max_results),
            interaction_state: request.interaction_state,
            action_id: request.action_id,
        }
    }
}

impl From<contract::SnapshotState> for ComposerSnapshotState {
    fn from(state: contract::SnapshotState) -> Self {
        match state {
            contract::SnapshotState::Loading => Self::Loading,
            contract::SnapshotState::Ready => Self::Ready,
            contract::SnapshotState::Truncated => Self::Truncated,
            contract::SnapshotState::Error { code } => Self::Error { code },
        }
    }
}

impl From<ComposerSnapshotState> for contract::SnapshotState {
    fn from(state: ComposerSnapshotState) -> Self {
        match state {
            ComposerSnapshotState::Loading => Self::Loading,
            ComposerSnapshotState::Ready => Self::Ready,
            ComposerSnapshotState::Truncated => Self::Truncated,
            ComposerSnapshotState::Error { code } => Self::Error { code },
        }
    }
}

impl From<contract::Continuation> for ComposerContinuation {
    fn from(continuation: contract::Continuation) -> Self {
        match continuation {
            contract::Continuation::Finish => Self::Finish,
            contract::Continuation::Reactivate => Self::Reactivate,
        }
    }
}

impl From<ComposerContinuation> for contract::Continuation {
    fn from(continuation: ComposerContinuation) -> Self {
        match continuation {
            ComposerContinuation::Finish => Self::Finish,
            ComposerContinuation::Reactivate => Self::Reactivate,
        }
    }
}

impl From<contract::ComposerAction> for ComposerAction {
    fn from(action: contract::ComposerAction) -> Self {
        Self {
            id: action.id,
            label: action.label,
            binding: action.binding,
        }
    }
}

impl From<ComposerAction> for contract::ComposerAction {
    fn from(action: ComposerAction) -> Self {
        Self {
            id: action.id,
            label: action.label,
            binding: action.binding,
        }
    }
}

impl From<contract::ComposerPresentation> for ComposerPresentation {
    fn from(presentation: contract::ComposerPresentation) -> Self {
        Self {
            version: presentation.version,
            title: presentation.title,
            hint: presentation.hint,
            actions: presentation.actions.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<ComposerPresentation> for contract::ComposerPresentation {
    fn from(presentation: ComposerPresentation) -> Self {
        Self {
            version: presentation.version,
            title: presentation.title,
            hint: presentation.hint,
            actions: presentation.actions.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<contract::ComposerEdit> for ComposerEdit {
    fn from(edit: contract::ComposerEdit) -> Self {
        Self {
            document_id: edit.document_id,
            revision: edit.revision,
            range: edit.range.into(),
            expected_text: edit.expected_text,
            replacement: edit.replacement,
            cursor: offset(edit.cursor),
        }
    }
}

impl From<ComposerEdit> for contract::ComposerEdit {
    fn from(edit: ComposerEdit) -> Self {
        Self {
            document_id: edit.document_id,
            revision: edit.revision,
            range: edit.range.into(),
            expected_text: edit.expected_text,
            replacement: edit.replacement,
            cursor: wire_offset(edit.cursor),
        }
    }
}

impl From<contract::ComposerCandidate> for ComposerCandidate {
    fn from(candidate: contract::ComposerCandidate) -> Self {
        Self {
            id: candidate.id,
            label: candidate.label,
            matched_ranges: candidate
                .matched_ranges
                .into_iter()
                .map(Into::into)
                .collect(),
            next_interaction_state: candidate.next_interaction_state,
            detail: candidate.detail,
            edit: candidate.edit.into(),
            continuation: candidate.continuation.into(),
        }
    }
}

impl From<ComposerCandidate> for contract::ComposerCandidate {
    fn from(candidate: ComposerCandidate) -> Self {
        Self {
            id: candidate.id,
            label: candidate.label,
            matched_ranges: candidate
                .matched_ranges
                .into_iter()
                .map(Into::into)
                .collect(),
            next_interaction_state: candidate.next_interaction_state,
            detail: candidate.detail,
            edit: candidate.edit.into(),
            continuation: candidate.continuation.into(),
        }
    }
}

impl From<contract::ComposerSnapshot> for ComposerSnapshot {
    fn from(snapshot: contract::ComposerSnapshot) -> Self {
        Self {
            request_id: snapshot.request_id,
            document_id: snapshot.document_id,
            revision: snapshot.revision,
            state: snapshot.state.into(),
            candidates: snapshot.candidates.into_iter().map(Into::into).collect(),
            interaction_state: snapshot.interaction_state,
            presentation: snapshot.presentation.map(Into::into),
            incomplete: snapshot.incomplete,
        }
    }
}

impl From<ComposerSnapshot> for contract::ComposerSnapshot {
    fn from(snapshot: ComposerSnapshot) -> Self {
        Self {
            request_id: snapshot.request_id,
            document_id: snapshot.document_id,
            revision: snapshot.revision,
            state: snapshot.state.into(),
            candidates: snapshot.candidates.into_iter().map(Into::into).collect(),
            interaction_state: snapshot.interaction_state,
            presentation: snapshot.presentation.map(Into::into),
            incomplete: snapshot.incomplete,
        }
    }
}
