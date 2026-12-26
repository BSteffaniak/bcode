//! Keeps the estimated cost of a session within its limit.
//!
//! The router keeps the limits of a single request.

use brouter_telemetry::TelemetryError;

use crate::AppState;

/// Cost held for one provider attempt until it is recorded.
///
/// Without a call of [`release_budget_reservation`] it stays held, which is right for a cost
/// that is not recorded.
#[derive(Debug, Default)]
pub struct BudgetReservation {
    session_id: Option<String>,
    estimated_cost: f64,
}

/// Reserves an estimated cost in the budget of a session, or returns `None` if the
/// session could then not pay `keep_free` any more.
pub async fn reserve_budget(
    state: &AppState,
    session_id: Option<&str>,
    estimated_cost: f64,
    keep_free: f64,
) -> Result<Option<BudgetReservation>, TelemetryError> {
    let (Some(limit), Some(session_id)) = (state.max_session_estimated_cost, session_id) else {
        return Ok(Some(BudgetReservation::default()));
    };
    let recorded_cost = state
        .telemetry
        .events()
        .await?
        .iter()
        .filter(|event| event.session_id.as_deref() == Some(session_id))
        .map(|event| event.estimated_cost)
        .sum::<f64>();
    let Ok(mut reservations) = state.session_reservations.lock() else {
        return Ok(Some(BudgetReservation::default()));
    };
    let reserved_cost = reservations.entry(session_id.to_string()).or_default();
    if recorded_cost + *reserved_cost + estimated_cost + keep_free > limit {
        return Ok(None);
    }
    *reserved_cost += estimated_cost;
    drop(reservations);
    Ok(Some(BudgetReservation {
        session_id: Some(session_id.to_string()),
        estimated_cost,
    }))
}

/// Frees a reservation after its cost was recorded.
pub fn release_budget_reservation(state: &AppState, reservation: BudgetReservation) {
    let Some(session_id) = reservation.session_id else {
        return;
    };
    if let Ok(mut reservations) = state.session_reservations.lock()
        && let Some(reserved_cost) = reservations.get_mut(&session_id)
    {
        *reserved_cost = (*reserved_cost - reservation.estimated_cost).max(0.0);
    }
}
