use super::*;

fn error(category: ProviderErrorCategory) -> ProviderError {
    ProviderError {
        code: "refused".into(),
        category,
        message: "the weekly limit is reached".into(),
        retryable: true,
        provider_message: None,
        failure: None,
        request_id: None,
        diagnostic_context: BTreeMap::new(),
        sources: Vec::new(),
        retry: None,
    }
}

#[test]
fn a_limit_is_told_until_the_model_is_asked_again() {
    let limits = RefusedRequests::default();
    let session = SessionId::new();
    limits.met(session, &error(ProviderErrorCategory::Overloaded), 1_000);
    assert_eq!(
        limits.outcome(session, true),
        None,
        "that is no usage limit"
    );

    limits.met(session, &error(ProviderErrorCategory::RateLimit), 1_000);
    limits.retries_in(session, Duration::from_secs(2), 1_000);
    assert_eq!(
        limits.outcome(session, true),
        Some(SessionGlanceOutcome::UsageLimit {
            reason: Some("the weekly limit is reached".into()),
            until_ms: Some(3_000),
            goes_on: true,
        })
    );
    assert_eq!(
        limits.outcome(session, false),
        None,
        "somebody ended the turn while it waited"
    );
    // Nothing is tried again after this one.
    limits.met(session, &error(ProviderErrorCategory::RateLimit), 5_000);
    let ended = limits.outcome(session, false);
    let Some(SessionGlanceOutcome::UsageLimit { goes_on, .. }) = ended else {
        panic!("{ended:?}");
    };
    assert!(!goes_on);
    limits.forget(session);
    assert_eq!(limits.outcome(session, true), None);
}

#[test]
fn the_limits_that_are_remembered_are_bounded() {
    let limits = RefusedRequests::default();
    let first = SessionId::new();
    let error = error(ProviderErrorCategory::RateLimit);
    limits.met(first, &error, 0);
    for now in 1..=MOST_SESSIONS {
        limits.met(SessionId::new(), &error, u64::try_from(now).unwrap());
    }
    assert_eq!(limits.outcome(first, true), None);
    assert_eq!(limits.0.lock().unwrap().len(), MOST_SESSIONS);
}
