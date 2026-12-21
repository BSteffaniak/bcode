//! Plugin-owned advisory selection: relevance ordering of already eligible candidates.
//!
//! The contracts (`skills-selection/v1`, [`skills_contract`], and `context-selection/v1`,
//! [`context_contract`]) are declared in `bpdl/advisory-selection.bpdl` and cross as checked
//! frames. The daemon owns eligibility and the central optional judgement between each
//! contract's `prepare` and `apply`.
//!
//! The daemon's request-only evidence candidates and selections
//! ([`bcode_session_models::ContextSelectionRequest`] and its response) are also daemon IPC,
//! so they keep their domain types and convert here.

use bcode_session_models::{
    ContextSelectionRequest, ContextSelectionResponse, JudgementContextCandidate,
    JudgementContextSource,
};

/// The advisory selection contracts generated from `bpdl/advisory-selection.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/advisory_selection.rs"));
}

/// Interface identity, operations and endpoints of `context-selection/v1`: `prepare` and
/// `apply`.
pub use bpdl::context_selection as context_contract;
/// Interface identity, operations and endpoints of `skills-selection/v1`: `prepare` and
/// `apply`.
pub use bpdl::skills_selection as skills_contract;

/// The registration that declares the `skills-selection/v1` contract a selection provider
/// serves.
#[must_use]
pub const fn skills_service_contract() -> crate::definition::ProductServiceContract {
    crate::definition::ProductServiceContract::new(
        skills_contract::INTERFACE_ID,
        skills_contract::SERVICE_CONTRACT,
        bpdl::SERVICE_PACKAGES,
    )
}

/// The registration that declares the `context-selection/v1` contract a selection provider
/// serves.
#[must_use]
pub const fn context_service_contract() -> crate::definition::ProductServiceContract {
    crate::definition::ProductServiceContract::new(
        context_contract::INTERFACE_ID,
        context_contract::SERVICE_CONTRACT,
        bpdl::SERVICE_PACKAGES,
    )
}

impl From<JudgementContextSource> for context_contract::Source {
    fn from(source: JudgementContextSource) -> Self {
        match source {
            JudgementContextSource::File => Self::File,
            JudgementContextSource::Search => Self::Search,
            JudgementContextSource::History => Self::History,
            JudgementContextSource::Memory => Self::Memory,
            JudgementContextSource::ToolResult => Self::ToolResult,
        }
    }
}

impl From<JudgementContextCandidate> for context_contract::Candidate {
    fn from(candidate: JudgementContextCandidate) -> Self {
        Self {
            id: candidate.id,
            source: candidate.source.into(),
            provenance: candidate.provenance,
            snippet: candidate.snippet,
            protected: candidate.protected,
        }
    }
}

impl From<ContextSelectionRequest> for context_contract::SelectionRequest {
    fn from(request: ContextSelectionRequest) -> Self {
        Self {
            task: request.task,
            candidates: request.candidates.into_iter().map(Into::into).collect(),
            budget_bytes: request
                .budget_bytes
                .map(|budget| u64::try_from(budget).unwrap_or(u64::MAX)),
        }
    }
}

impl From<context_contract::SelectionResult> for ContextSelectionResponse {
    fn from(result: context_contract::SelectionResult) -> Self {
        Self {
            ordered_ids: result.ordered_ids,
            included_ids: result.included_ids,
            applied: result.applied,
        }
    }
}
