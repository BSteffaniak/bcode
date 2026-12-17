//! Bounded one-level subtree probes.
//!
//! Each probed session reports its own activity and a roll-up over its direct children read
//! from its relationship index. Child activity comes from in-memory observations by id: their
//! storage is never opened, and nothing below the direct children is read.

use crate::ServerState;
use bcode_session_models::{
    SessionChildQuery, SessionChildRollup, SessionId, SessionSubtreeProbe,
    SessionSubtreeProbeEntry, application::SessionApplicationFailure as Failure,
};

fn failure(code: &str, message: &str) -> Failure {
    Failure {
        code: code.into(),
        message: message.into(),
    }
}

async fn probe_one(
    state: &ServerState,
    session_id: SessionId,
    rollup_limit: usize,
) -> Result<SessionSubtreeProbe, Failure> {
    let summary = state
        .sessions
        .session_summary_non_owning(session_id)
        .await
        .map_err(|error| match error {
            bcode_session::SessionError::NotFound(_) => {
                failure("session_not_found", "Session was not found.")
            }
            _ => failure(
                "session_probe_unavailable",
                "Session metadata is damaged or unavailable; explicit maintenance may be required.",
            ),
        })?;
    let mut issues = Vec::new();
    let activity = crate::session_operations::activities_by_id(
        state,
        &[(session_id, summary.parent_id)],
        true,
        &mut issues,
    )
    .await
    .remove(0);
    let mut rollup = SessionChildRollup::default();
    let has_descendants = if let Ok(index) = state
        .sessions
        .direct_child_ids(SessionChildQuery {
            parent_id: session_id,
            after: None,
            limit: rollup_limit,
        })
        .await
    {
        rollup.more = index.next_after.is_some();
        rollup.complete = index.complete;
        issues.extend(index.issues);
        let children = index
            .child_ids
            .iter()
            .map(|child| (*child, Some(session_id)))
            .collect::<Vec<_>>();
        // Local observations only: a nonresident child counts as unknown, never guessed.
        for child in
            crate::session_operations::activities_by_id(state, &children, false, &mut Vec::new())
                .await
        {
            rollup.add(&child.states);
        }
        if !index.child_ids.is_empty() {
            Some(true)
        } else if index.complete {
            Some(false)
        } else {
            None
        }
    } else {
        issues.push("child relationship index is unavailable".into());
        None
    };
    Ok(SessionSubtreeProbe {
        session_id,
        parent_id: summary.parent_id,
        activity,
        has_descendants,
        rollup,
        issues,
    })
}

/// Probe each session in order. Per-session failures stay in their entries.
pub async fn probe(
    state: &ServerState,
    session_id: SessionId,
    rollup_limit: usize,
) -> SessionSubtreeProbeEntry {
    SessionSubtreeProbeEntry {
        session_id,
        probe: probe_one(state, session_id, rollup_limit).await,
    }
}
