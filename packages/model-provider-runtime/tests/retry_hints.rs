use bcode_model::ProviderRetryHint;
use bcode_model_provider_runtime::{retry_hint_from_headers, retry_hint_from_json_value};
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_DELAY_SECONDS: u64 = 31 * 24 * 60 * 60;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock is after the epoch")
        .as_secs()
}

fn header_hint(name: &str, value: &str) -> ProviderRetryHint {
    retry_hint_from_headers(&BTreeMap::from([(name.to_string(), value.to_string())]))
        .expect("reset value is recognized")
}

fn body_reset(value: &serde_json::Value) -> u64 {
    retry_hint_from_json_value(&serde_json::json!({ "error": { "reset_at": value } }))
        .and_then(|hint| hint.retry_at_unix)
        .expect("reset value is recognized")
}

#[test]
fn absolute_reset_times_are_recognized_in_seconds_and_milliseconds() {
    let reset = now() + 3_600;
    for value in [
        serde_json::json!(reset),
        serde_json::json!(reset * 1_000),
        serde_json::json!(reset.to_string()),
        serde_json::json!((reset * 1_000).to_string()),
        serde_json::json!(format!("{reset}.0")),
    ] {
        assert_eq!(body_reset(&value), reset, "{value}");
    }
    for name in ["x-ratelimit-reset", "retry-after"] {
        for value in [reset, reset * 1_000] {
            assert_eq!(
                header_hint(name, &value.to_string()).retry_at_unix,
                Some(reset),
                "{name}: {value}"
            );
        }
    }
}

#[test]
fn small_numbers_and_durations_stay_relative() {
    for value in [
        serde_json::json!(90),
        serde_json::json!(89.5),
        serde_json::json!("90"),
        serde_json::json!("1m30s"),
    ] {
        let before = now();
        let reset = body_reset(&value);
        assert!((before + 90..=now() + 90).contains(&reset), "{value}");
    }
    assert_eq!(header_hint("retry-after", "2").retry_after_ms, Some(2_000));
}

#[test]
fn a_codex_limit_ends_with_its_used_up_window() {
    let reset = (now() + 7_200).to_string();
    let mut headers = BTreeMap::from(
        [
            ("x-codex-primary-used-percent", "100"),
            ("x-codex-primary-window-minutes", "300"),
            ("x-codex-primary-reset-at", reset.as_str()),
            ("x-codex-secondary-used-percent", "40"),
            ("x-codex-secondary-window-minutes", "10080"),
            ("x-codex-secondary-reset-after-seconds", "500000"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned())),
    );
    let hint = retry_hint_from_headers(&headers).expect("the window is used up");
    assert_eq!(hint.retry_at_unix, reset.parse().ok());
    // Both are used up: the later one counts.
    headers.insert("x-codex-secondary-used-percent".into(), "100".into());
    let hint = retry_hint_from_headers(&headers).expect("both windows are used up");
    assert!(hint.retry_after_ms.is_some_and(|after| after > 490_000_000));
    // The length of a window is no time to wait.
    headers.retain(|name, _| name.ends_with("window-minutes"));
    assert_eq!(retry_hint_from_headers(&headers), None);

    let body = serde_json::json!({
        "error": { "type": "usage_limit_reached", "resets_in_seconds": 90 }
    });
    let hint = retry_hint_from_json_value(&body).expect("reset value is recognized");
    assert!(hint.retry_after_ms.is_some_and(|after| after <= 90_000));
}

#[test]
fn past_reset_times_do_not_ask_for_a_delay() {
    let past = now() - 60;
    let hint = retry_hint_from_json_value(&serde_json::json!({ "reset_at": past }))
        .expect("reset value is recognized");
    assert_eq!(hint.retry_at_unix, Some(past));
    assert_eq!(hint.retry_after_ms, Some(0));
}

#[test]
fn implausible_reset_times_are_limited() {
    let before = now();
    let hints = [
        serde_json::json!({ "reset_at": 9_999_999_999_u64 }),
        serde_json::json!({ "reset_at": u64::MAX }),
        serde_json::json!({ "retry_after": 900_000_000 }),
        serde_json::json!({ "retry_after_ms": u64::MAX }),
    ]
    .iter()
    .map(|body| retry_hint_from_json_value(body).expect("reset value is recognized"))
    .chain(
        [
            ("retry-after", "900000000"),
            ("retry-after-ms", "18446744073709551615"),
            ("x-ratelimit-reset", "99999d"),
        ]
        .map(|(name, value)| header_hint(name, value)),
    )
    .collect::<Vec<_>>();
    let after = now();
    for hint in hints {
        assert_eq!(
            hint.retry_after_ms,
            Some(MAX_DELAY_SECONDS * 1_000),
            "{hint:?}"
        );
        let retry_at = hint.retry_at_unix.expect("absolute time");
        assert!(
            (before + MAX_DELAY_SECONDS..=after + MAX_DELAY_SECONDS).contains(&retry_at),
            "{hint:?}"
        );
    }
}
