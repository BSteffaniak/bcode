use bcode_model_provider_runtime::sanitize_provider_diagnostic;

#[test]
fn sanitizes_common_provider_credential_shapes_and_bounds_output() {
    let aws_key = "AKIA1234567890ABCDEF";
    let message = format!(
        "Authorization: Bearer sk-secret api_key=key-secret \
         {{\"refresh_token\":\"refresh-secret\",\"client_secret\":\"client-secret\"}} \
         https://user:password@example.test/path?access_token=query-secret&safe=yes \
         aws={aws_key}"
    );

    let sanitized = sanitize_provider_diagnostic(&message);

    for secret in [
        "sk-secret",
        "key-secret",
        "refresh-secret",
        "client-secret",
        "password",
        "query-secret",
        aws_key,
    ] {
        assert!(!sanitized.contains(secret), "leaked {secret}: {sanitized}");
    }
    assert!(sanitized.contains("[REDACTED]"));
    assert!(sanitized.contains("safe=yes"));

    let oversized = sanitize_provider_diagnostic(&"x".repeat(5_000));
    assert!(oversized.chars().count() <= 4_110);
    assert!(oversized.ends_with("…[TRUNCATED]"));
}

#[test]
fn does_not_redact_secret_words_without_assignment_or_credentials() {
    let message = "the provider reported an invalid secret configuration and password policy";
    assert_eq!(sanitize_provider_diagnostic(message), message);
}

#[test]
fn redacts_url_userinfo_with_and_without_a_password() {
    for (url, expected) in [
        (
            "https://token-secret@host.test/x",
            "https://[REDACTED]@host.test/x",
        ),
        (
            "https://token-secret:x-oauth-basic@host.test",
            "https://[REDACTED]@host.test",
        ),
        (
            "https://user:pa:ss@host.test",
            "https://[REDACTED]@host.test",
        ),
        (
            "https://token-secret:@host.test",
            "https://[REDACTED]@host.test",
        ),
        ("https://host.test/a@b", "https://host.test/a@b"),
        ("https://host.test and a@b", "https://host.test and a@b"),
    ] {
        assert_eq!(
            sanitize_provider_diagnostic(&format!("proxy {url} failed")),
            format!("proxy {expected} failed")
        );
    }
}

/// Messages of every shape the sanitizer looks for, each with `marker` in its credentials only.
fn messages_with_marker() -> Vec<String> {
    let mut messages: Vec<String> = [
        "Token marker",
        "Bearer marker",
        "Bearer  marker",
        "Basic bWFya2Vy/marker+x==",
        "ApiKey id:marker",
        "Negotiate YII/marker=",
        "marker",
        "Token token=\"marker\", id=\"a \\\" marker\"",
        "Digest username=\"marker\", realm=\"a, b\", nonce=marker,response=\"marker\"",
        "AWS4-HMAC-SHA256 Credential=marker/20260101/r/s/aws4_request, \
         SignedHeaders=host;x-amz-date, Signature=marker",
    ]
    .iter()
    .flat_map(|value| {
        let json = serde_json::json!({ "headers": { "Authorization": value } }).to_string();
        let list = serde_json::json!({ "authorization": [value] }).to_string();
        let two = serde_json::json!({ "authorization": ["Token a", value, value], "b": ["é"] });
        let two = two.to_string();
        let nested = serde_json::json!({ "error": { "message": json } }).to_string();
        [
            format!("Authorization: {value}"),
            format!("sent Proxy-Authorization: {value}\r\nHost: é.test\r\n"),
            format!("authorization={value} é failed"),
            format!("{{authorization: {value}}} failed"),
            json,
            list,
            serde_json::json!({ "message": two }).to_string(),
            two,
            nested,
        ]
    })
    .collect();
    messages.extend(
        [
            "curl -H 'Authorization: Token marker' https://host.test",
            "used bearer marker",
            "é basic marker; é",
            "https://user:marker@host.test/é and https://marker@host.test",
            "{\"api_key\":\"é marker\",\"password\": \"marker\\\"marker\"}",
            "{\\\"client_secret\\\":\\\"marker\\\"}",
            "secret = marker&token",
            "AKIA1234567890ABCDEF é",
        ]
        .map(str::to_owned),
    );
    messages
}

#[test]
fn a_credential_is_removed_whole_for_every_scheme() {
    for message in messages_with_marker() {
        let sanitized = sanitize_provider_diagnostic(&message);
        assert!(!sanitized.contains("marker"), "{message}\n{sanitized}");
    }
    for (message, expected) in [
        (
            "Authorization: Token abc, please sign in again",
            "Authorization: [REDACTED], please sign in again",
        ),
        (
            "Authorization: Token abc\nHost: example.test",
            "Authorization: [REDACTED]\nHost: example.test",
        ),
        (
            "{\"authorization\":\"Token abc\",\"status\":401}",
            "{\"authorization\":\"[REDACTED]\",\"status\":401}",
        ),
        (
            "{\"authorization\":[\"Token a\", \"Token b\"],\"accept\":[\"text/html\"]}",
            "{\"authorization\":[\"[REDACTED]\"],\"accept\":[\"text/html\"]}",
        ),
        (
            "{\\\"authorization\\\":\\\"Token abc\\\",\\\"status\\\":401}",
            "{\\\"authorization\\\":\\\"[REDACTED]\\\",\\\"status\\\":401}",
        ),
    ] {
        assert_eq!(sanitize_provider_diagnostic(message), expected);
    }
}

#[test]
fn a_message_cut_anywhere_is_sanitized_without_a_panic() {
    for message in messages_with_marker() {
        for cut in 0..=message.len() {
            // What a reader of cut bytes gets: a broken character is replaced.
            for part in [&message.as_bytes()[..cut], &message.as_bytes()[cut..]] {
                let _ = sanitize_provider_diagnostic(&String::from_utf8_lossy(part));
            }
        }
    }
    for end in [
        "bearer ",
        "Basic ",
        "https://",
        "://",
        "authorization:",
        "password=\"",
    ] {
        assert_eq!(sanitize_provider_diagnostic(end), end);
    }
}
