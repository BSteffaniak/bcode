//! Incremental accounting over canonical request observations.

use bcode_session_models::{SessionCostEstimate, SessionTokenUsage, SessionUsageSummary};

/// Decide whether a request observation replaces its current contribution.
/// Identical and stale deliveries are harmless; conflicting duplicates are not.
pub fn accepts(
    current: Option<&SessionTokenUsage>,
    next: &SessionTokenUsage,
) -> Result<bool, String> {
    let Some(current) = current else {
        return Ok(true);
    };
    let mut current_facts = current.clone();
    let mut next_facts = next.clone();
    current_facts.cost = None;
    next_facts.cost = None;
    if next_facts == current_facts || next.observation_ordinal < current.observation_ordinal {
        return Ok(false);
    }
    if let (Some(current_request), Some(next_request)) = (&current.request, &next.request)
        && current_request != next_request
    {
        return Err("request attribution changed within one billing attempt".to_owned());
    }
    if current.terminal || next.observation_ordinal == current.observation_ordinal {
        return Err("conflicting usage observation for an existing request".to_owned());
    }
    Ok(true)
}

/// Replace exactly one accepted request contribution, without replaying other requests.
pub fn replace(
    summary: &mut SessionUsageSummary,
    previous: Option<&SessionTokenUsage>,
    next: &SessionTokenUsage,
) -> Result<(), String> {
    let mut updated = summary.clone();
    if let Some(previous) = previous {
        contribution(&mut updated, previous, false)?;
    }
    contribution(&mut updated, next, true)?;
    let mut next = next.clone();
    // The latest-usage snapshot carries facts, not a second cost projection.
    next.cost = None;
    updated.latest_usage = Some(next);
    *summary = updated;
    Ok(())
}

fn adjust(value: &mut u64, amount: u64, add: bool) -> Result<(), String> {
    *value = if add {
        value.checked_add(amount)
    } else {
        value.checked_sub(amount)
    }
    .ok_or_else(|| "session usage arithmetic is inconsistent or exceeds capacity".to_owned())?;
    Ok(())
}

fn contribution(
    summary: &mut SessionUsageSummary,
    usage: &SessionTokenUsage,
    add: bool,
) -> Result<(), String> {
    adjust(&mut summary.observed_usage_count, 1, add)?;
    // A breakdown that cannot take this contribution no longer covers the summary: it is
    // dropped rather than guessed, and the metered total stays authoritative.
    summary.token_breakdown = summary.token_breakdown.and_then(|breakdown| {
        breakdown.checked_adjust(bcode_session_models::SessionTokenBreakdown::of(usage), add)
    });
    adjust(
        &mut summary.cumulative_metered_tokens,
        u64::from(usage.metered_total_tokens().unwrap_or_default()),
        add,
    )?;
    match &usage.cost {
        Some(SessionCostEstimate::Estimated {
            currency,
            total_micros,
            ..
        }) => {
            adjust(
                summary.totals_micros.entry(currency.clone()).or_default(),
                *total_micros,
                add,
            )?;
            adjust(&mut summary.estimated_usage_count, 1, add)?;
        }
        Some(SessionCostEstimate::Unavailable { .. }) => {
            adjust(&mut summary.unavailable_usage_count, 1, add)?;
        }
        None => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn costs_do_not_constrain_usage_fact_lifecycle() {
        let mut current = SessionTokenUsage {
            request_id: Some("request".into()),
            observation_id: Some("request:0".into()),
            cost: Some(SessionCostEstimate::Estimated {
                currency: "USD".into(),
                total_micros: 10,
                components: Vec::new(),
                source: "fixture".into(),
                revision: None,
            }),
            ..Default::default()
        };
        let mut next = current.clone();
        next.observation_ordinal = 1;
        next.cost = None;
        assert!(accepts(Some(&current), &next).is_ok());
        current.terminal = true;
        next.cost = current.cost.clone();
        assert!(accepts(Some(&current), &next).is_err());
    }

    #[test]
    fn the_token_breakdown_follows_replaced_observations_and_is_never_guessed() {
        let round = |ordinal, input, cached, output| SessionTokenUsage {
            request_id: Some("request".into()),
            observation_id: Some(format!("request:{ordinal}")),
            observation_ordinal: ordinal,
            input_tokens: Some(input),
            cached_input_tokens: Some(cached),
            output_tokens: Some(output),
            ..SessionTokenUsage::default()
        };
        let mut summary = SessionUsageSummary::default();
        let first = round(0, 100, 0, 5);
        replace(&mut summary, None, &first).expect("first");
        let second = round(1, 400, 300, 9);
        replace(&mut summary, Some(&first), &second).expect("replaced");
        let breakdown = summary.token_breakdown.expect("covered");
        assert_eq!(
            (
                breakdown.uncached_input,
                breakdown.cached_input,
                breakdown.output
            ),
            (100, 300, 9)
        );
        assert_eq!(breakdown.uncached_total(), 109);
        assert_eq!(summary.cumulative_metered_tokens, 409);

        // A summary recorded without a breakdown keeps none: what it covered is unknown.
        let mut legacy: SessionUsageSummary =
            serde_json::from_str(r#"{"cumulative_metered_tokens": 10, "observed_usage_count": 1}"#)
                .expect("legacy summary");
        assert_eq!(legacy.token_breakdown, None);
        replace(&mut legacy, None, &round(0, 10, 0, 1)).expect("legacy");
        assert_eq!(legacy.token_breakdown, None);
        assert_eq!(legacy.cumulative_metered_tokens, 21);
    }

    #[test]
    fn observations_are_idempotent_and_conflicts_fail_closed() {
        let initial = SessionTokenUsage {
            request_id: Some("request".into()),
            observation_id: Some("request:0".into()),
            ..SessionTokenUsage::default()
        };
        let mut final_usage = initial.clone();
        final_usage.observation_ordinal = 1;
        final_usage.terminal = true;
        assert_eq!(accepts(Some(&initial), &initial), Ok(false));
        assert_eq!(accepts(Some(&initial), &final_usage), Ok(true));
        assert_eq!(accepts(Some(&final_usage), &initial), Ok(false));
        let mut conflict = final_usage.clone();
        conflict.output_tokens = Some(1);
        assert!(accepts(Some(&final_usage), &conflict).is_err());
    }
}
