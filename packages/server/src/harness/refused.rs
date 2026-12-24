//! Native observations canonical storage permanently refuses.
//!
//! Storage validates a page against what it already recorded, so a contradictory observation is
//! refused on every retry. Holding the page would hold back everything the native agent does
//! next, including the approvals it waits for. The refused observation is replaced by a notice
//! at the same position instead. The notice is a gap: it grants no authority and settles
//! nothing, so work the refused observation would have ended stays unsettled.

use bcode_harness_models::{
    HarnessCompleteness, HarnessObservation, HarnessObservationKind as Kind,
    HarnessObservationPage, harness_observations_digest,
};
use bcode_session_models::external_harness::HostApprovalDecision;
use std::collections::BTreeSet;

/// What the user is told was skipped.
const fn subject(kind: &Kind) -> &'static str {
    match kind {
        Kind::Execution { .. } | Kind::Subagent { .. } => "background work",
        Kind::Tool { .. } | Kind::ToolResult { .. } => "a tool call",
        Kind::Interaction { .. } | Kind::InteractionWithdrawn { .. } => {
            "a question or approval, which the agent may still be waiting on"
        }
        Kind::Text { .. } | Kind::Reasoning { .. } => "its reply",
        _ => "its progress",
    }
}

/// Whether other state depends on the observation, so it is skipped only if nothing else is
/// refused.
const fn consequential(kind: &Kind) -> bool {
    !matches!(
        kind,
        Kind::Execution { .. }
            | Kind::Subagent { .. }
            | Kind::Status { .. }
            | Kind::Vendor { .. }
            | Kind::Diagnostic { .. }
    )
}

/// Positions to skip, in the order to try them: each observation alone, then all of them. The
/// native session identity is never skipped; nothing later could be recorded without it.
pub(super) fn candidates(page: &HarnessObservationPage) -> Vec<BTreeSet<usize>> {
    let mut positions: Vec<_> = page
        .observations
        .iter()
        .enumerate()
        .filter(|(_, item)| !matches!(item.kind, Kind::BindingConfirmed { .. }))
        .map(|(index, item)| (consequential(&item.kind), index))
        .collect();
    positions.sort_unstable();
    let mut candidates: Vec<_> = positions
        .iter()
        .map(|(_, index)| BTreeSet::from([*index]))
        .collect();
    if positions.len() > 1 {
        candidates.push(positions.into_iter().map(|(_, index)| index).collect());
    }
    candidates
}

/// `page` with a notice in place of each `skipped` observation.
pub(super) fn without(
    page: &HarnessObservationPage,
    skipped: &BTreeSet<usize>,
) -> Option<HarnessObservationPage> {
    let mut page = page.clone();
    for (index, observation) in page.observations.iter_mut().enumerate() {
        if skipped.contains(&index) {
            *observation = notice(observation);
        }
    }
    if let Some(retention) = &mut page.retention {
        retention.observations_digest = harness_observations_digest(&page.observations).ok()?;
    }
    Some(page)
}

fn notice(observation: &HarnessObservation) -> HarnessObservation {
    HarnessObservation {
        observation_id: observation.observation_id.clone(),
        session_id: observation.session_id.clone(),
        generation: observation.generation,
        native_correlations: Vec::new(),
        completeness: HarnessCompleteness::Gap,
        kind: Kind::Diagnostic {
            code: "native_update_skipped".into(),
            message: format!(
                "an update about {} contradicted what was already recorded and was skipped",
                subject(&observation.kind)
            ),
        },
    }
}

/// The host decisions whose approval is still in `page`.
pub(super) fn decisions(
    page: &HarnessObservationPage,
    decisions: &[HostApprovalDecision],
) -> Vec<HostApprovalDecision> {
    decisions
        .iter()
        .filter(|decision| {
            page.observations.iter().any(|item| {
                matches!(&item.kind, Kind::Interaction { interaction }
                    if interaction.request_id == decision.request_id)
            })
        })
        .cloned()
        .collect()
}
