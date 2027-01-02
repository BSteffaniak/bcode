//! Bounded card-band glances served from derived state and in-memory observations.
//!
//! Each glance reads the session's cached non-owning summary, the in-memory activity
//! observation, the session owner's maintained projections (model, usage, latest message) and
//! one bounded page of the parent's direct-child index. Nothing is replayed or repaired; a
//! damaged session yields a per-entry failure or degraded coverage and never fails the batch.

use crate::ServerState;
use bcode_session_models::{
    MAX_SESSION_GLANCE_CHILD_PROBE, SessionActivityCoverage, SessionActivityState,
    SessionChildQuery, SessionGlance, SessionGlanceChildren, SessionGlanceEntry,
    SessionGlanceModel, SessionGlanceOutcome, SessionId, SessionProgressObservation,
    application::SessionApplicationFailure as Failure,
};

fn failure(code: &str, message: &str) -> Failure {
    Failure {
        code: code.into(),
        message: message.into(),
    }
}

/// When this daemon last saw the session make progress. Text that still streams is not recorded yet.
fn last_progress_ms(state: &ServerState, session_id: SessionId) -> Option<u64> {
    let snapshot = state
        .progress_observations
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .snapshot(session_id);
    match snapshot.observation {
        SessionProgressObservation::Available {
            last_progress_at_ms,
            ..
        } => last_progress_at_ms,
        SessionProgressObservation::Unavailable { .. } => None,
    }
}

/// Whether a turn is under way or about to be.
fn is_active(states: &[SessionActivityState]) -> bool {
    (states.iter()).any(|state| {
        matches!(
            state,
            SessionActivityState::Running | SessionActivityState::Queued
        )
    })
}

/// What the agent of a session signs in with, where there are several.
fn sign_in(
    state: &ServerState,
    session_id: SessionId,
) -> Option<bcode_session_models::SessionGlanceSignIn> {
    let used = state.usage_limits.sign_ins.in_use(session_id)?;
    Some(bcode_session_models::SessionGlanceSignIn {
        name: used.name,
        title: used.title,
        costs: used.costs,
        reason: used.reason,
    })
}

/// Glance one session. Absent or unreadable sessions return a normalized failure.
pub async fn glance(state: &ServerState, session_id: SessionId) -> Result<SessionGlance, Failure> {
    let summary = state
        .sessions
        .session_summary_non_owning(session_id)
        .await
        .map_err(|error| match error {
            bcode_session::SessionError::NotFound(_) => {
                failure("session_not_found", "Session was not found.")
            }
            _ => failure(
                "session_glance_unavailable",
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
    let projection = state
        .sessions
        .session_glance_projection(session_id)
        .await
        .ok();
    match &projection {
        Some(projection) => issues.extend(projection.issues.iter().cloned()),
        None => issues.push("session projections are unavailable".into()),
    }
    let children = if let Ok(page) = state
        .sessions
        .direct_child_ids(SessionChildQuery {
            parent_id: session_id,
            after: None,
            limit: MAX_SESSION_GLANCE_CHILD_PROBE,
        })
        .await
    {
        issues.extend(page.issues);
        SessionGlanceChildren {
            observed: u32::try_from(page.child_ids.len()).unwrap_or(u32::MAX),
            more: page.next_after.is_some(),
            complete: page.complete,
        }
    } else {
        issues.push("child index is unavailable".into());
        SessionGlanceChildren::default()
    };
    let pending_interactions = activity.evidence.as_ref().map_or(0, |evidence| {
        evidence
            .permission_waits
            .saturating_add(evidence.input_waits)
    });
    let mut work = (projection.as_ref()).map_or_default(|projection| projection.work.clone());
    let progress = last_progress_ms(state, session_id);
    work.last_activity_ms = work.last_activity_ms.max(progress);
    let limit = (state.refused_requests).outcome(session_id, is_active(&activity.states));
    if let Some(limit) = limit {
        work.outcome = Some(limit);
    }
    // An external agent that waits for its reset. Its history only tells that the limit ended a turn.
    if let Some(wait) = state.usage_limits.waiting(session_id) {
        let now = crate::current_unix_millis();
        work.outcome = Some(limited(work.outcome.take(), &wait, now));
    }
    work.sign_in = sign_in(state, session_id);
    let (model, usage, preview) = projection.map_or((None, None, None), |projection| {
        let model = projection.model_id.map(|model_id| SessionGlanceModel {
            display_name: state.startup_config.model_selection_display_name(
                projection.provider_plugin_id.as_deref(),
                Some(&model_id),
                None,
            ),
            provider_plugin_id: projection.provider_plugin_id,
            model_id,
        });
        (model, projection.usage, projection.preview)
    });
    Ok(SessionGlance {
        session_id,
        parent_id: summary.parent_id,
        title: summary.title().map(ToOwned::to_owned),
        updated_at_ms: summary.updated_at_ms,
        activity,
        model,
        usage,
        preview,
        children,
        pending_interactions,
        work,
        coverage: if issues.is_empty() {
            SessionActivityCoverage::Complete
        } else {
            SessionActivityCoverage::Degraded
        },
        issues,
    })
}

/// Glance each session in order. Per-session failures stay in their entries.
pub async fn glance_entries(state: &ServerState, ids: &[SessionId]) -> Vec<SessionGlanceEntry> {
    let mut entries = Vec::with_capacity(ids.len());
    for &session_id in ids {
        entries.push(SessionGlanceEntry {
            session_id,
            glance: glance(state, session_id).await,
        });
    }
    entries
}

/// One bounded batch in request order.
#[cfg(test)]
pub async fn glance_batch(
    state: &ServerState,
    ids: &[SessionId],
) -> bcode_session_models::SessionGlanceBatch {
    bcode_session_models::SessionGlanceBatch {
        entries: glance_entries(state, ids).await,
        observed_at_ms: crate::current_time_ms(),
    }
}

/// What is told of a session that waits as `wait` says, instead of the `outcome` of its last turn.
pub fn limited(
    outcome: Option<SessionGlanceOutcome>,
    wait: &crate::usage_limits::LimitWait,
    now: u64,
) -> SessionGlanceOutcome {
    let reason = match outcome {
        Some(
            SessionGlanceOutcome::UsageLimit { reason, .. }
            | SessionGlanceOutcome::Failed { reason },
        ) => reason,
        _ => None,
    };
    SessionGlanceOutcome::UsageLimit {
        reason,
        // After a reset that did not help, only the next try is still to come.
        until_ms: (wait.resets_at_ms)
            .filter(|reset| *reset > now)
            .or(wait.continues_at_ms),
        goes_on: wait.continues_at_ms.is_some(),
    }
}
