//! Plugin-owned advisory session categorization.
//!
//! The contract (`session-categorization/v1`, [`contract`]) is declared in
//! `bpdl/session-categorization.bpdl` and crosses as checked frames: the daemon asks the
//! provider to `categorize` a newly activated request, and clients ask it to `rank` a page of
//! session cards. Labels are disposable advisory metadata; the daemon keeps the latest ones in
//! memory as [`bcode_session_models::SessionCategorization`], which converts here.

use bcode_session_models::SessionCategorization;

/// The session categorization contract generated from `bpdl/session-categorization.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/session_categorization.rs"));
}

/// Interface identity, operations and endpoints of `session-categorization/v1`:
/// `categorize` and `rank`.
pub use bpdl::session_categorization as contract;

/// The registration that declares the `session-categorization/v1` contract a categorization
/// provider serves.
#[must_use]
pub const fn service_contract() -> crate::definition::ProductServiceContract {
    crate::definition::ProductServiceContract::new(
        contract::INTERFACE_ID,
        contract::SERVICE_CONTRACT,
        bpdl::SERVICE_PACKAGES,
    )
}

impl From<contract::Categorization> for SessionCategorization {
    fn from(labels: contract::Categorization) -> Self {
        Self {
            source_sequence: labels.source_sequence,
            task: labels.task,
            domain: labels.domain,
        }
    }
}

impl From<SessionCategorization> for contract::Categorization {
    fn from(labels: SessionCategorization) -> Self {
        Self {
            source_sequence: labels.source_sequence,
            task: labels.task,
            domain: labels.domain,
        }
    }
}

/// Validate a ranking's identity correlation and compatibility without interpreting labels.
///
/// This does not certify label truth, stable ranking semantics or eligibility; those remain
/// owned by the provider and the caller's public catalog boundary.
///
/// # Errors
///
/// Rejects unsupported versions, oversized or duplicate input identities, non-permutations,
/// duplicate or foreign match identities, and inconsistent applied flags.
pub fn validate_ranking(
    response: &contract::RankResponse,
    request: &contract::RankRequest,
) -> Result<(), &'static str> {
    use std::collections::BTreeSet;
    if response.version != 1 || request.version != 1 || request.candidates.len() > 100 {
        return Err("unsupported ranking version or bound");
    }
    let baseline: Vec<_> = request
        .candidates
        .iter()
        .map(|card| card.session_id)
        .collect();
    let originals: BTreeSet<_> = baseline.iter().copied().collect();
    let ordered: BTreeSet<_> = response.ordered_session_ids.iter().copied().collect();
    if originals.len() != baseline.len()
        || response.ordered_session_ids.len() != baseline.len()
        || ordered.len() != response.ordered_session_ids.len()
        || ordered != originals
    {
        return Err("ranking response is not an exact identity permutation");
    }
    let matched: BTreeSet<_> = response.matched_session_ids.iter().copied().collect();
    if matched.len() != response.matched_session_ids.len() || !matched.is_subset(&originals) {
        return Err("ranking response has duplicate or foreign matches");
    }
    if response.applied != (response.ordered_session_ids != baseline) {
        return Err("ranking response applied flag is inconsistent");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use contract::{RankCandidate, RankRequest, RankResponse};

    fn id() -> switchy_uuid::Uuid {
        bcode_session_models::SessionId::new().into()
    }

    #[test]
    fn response_correlates_exact_identities_without_guessing_labels() {
        let first = id();
        let second = id();
        let request = RankRequest {
            version: 1,
            task: None,
            domain: None,
            candidates: [first, second]
                .into_iter()
                .map(|session_id| RankCandidate {
                    session_id,
                    source_sequence: 1,
                    categorization: None,
                })
                .collect(),
        };
        let baseline = RankResponse {
            version: 1,
            ordered_session_ids: vec![first, second],
            matched_session_ids: vec![],
            applied: false,
        };
        assert!(validate_ranking(&baseline, &request).is_ok());
        let reordered = RankResponse {
            ordered_session_ids: vec![second, first],
            matched_session_ids: vec![second],
            applied: true,
            version: 1,
        };
        // Validation does not infer whether absent labels justify a match.
        assert!(validate_ranking(&reordered, &request).is_ok());
        for invalid in [
            RankResponse {
                version: 2,
                ..baseline.clone()
            },
            RankResponse {
                ordered_session_ids: vec![first, first],
                ..baseline.clone()
            },
            RankResponse {
                ordered_session_ids: vec![first, id()],
                ..baseline.clone()
            },
            RankResponse {
                ordered_session_ids: vec![first],
                ..baseline.clone()
            },
            RankResponse {
                matched_session_ids: vec![first, first],
                ..baseline.clone()
            },
            RankResponse {
                matched_session_ids: vec![id()],
                ..baseline.clone()
            },
            RankResponse {
                applied: true,
                ..baseline.clone()
            },
            RankResponse {
                applied: false,
                ..reordered
            },
        ] {
            assert!(validate_ranking(&invalid, &request).is_err());
        }
        let mut duplicate_input = request.clone();
        duplicate_input.candidates[1].session_id = first;
        assert!(validate_ranking(&baseline, &duplicate_input).is_err());
        let mut future = request;
        future.version = 2;
        assert!(validate_ranking(&baseline, &future).is_err());
    }
}
