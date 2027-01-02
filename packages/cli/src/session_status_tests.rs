use super::*;
use serde_json::json;

fn permission(session: SessionId) -> PermissionSummary {
    serde_json::from_value(json!({
        "permission_id": "p1", "session_id": session, "tool_call_id": "t", "agent_id": "build",
        "tool_name": "shell", "arguments_json": "{\"command\":\"git push\\n--force\"}",
    }))
    .unwrap()
}

fn question(session: SessionId, background: bool) -> PendingToolExchangeSummary {
    serde_json::from_value(json!({
        "session_id": session, "background": background,
        "request": {
            "invocation_id": "i", "exchange_id": "e1", "producer_id": "bcode.question",
            "schema": "question", "schema_version": 1, "payload": {"question": "Which port?"},
            "response_policy": "required",
        },
    }))
    .unwrap()
}

#[test]
fn a_harness_permission_has_the_same_id_in_status_and_interactions() {
    let id = SessionId::new();
    let mut pending = permission(id);
    pending.native_request = Some(bcode_session_models::NativeRequestIdentity {
        generation: 1,
        request_id: "native".into(),
    });
    let permissions = [pending];
    let asks = asked(&permissions, &[]);
    let mut output = Vec::new();
    crate::write_interaction_list(&mut output, &[], &permissions, false).unwrap();
    let text = String::from_utf8(output).unwrap();
    assert!(text.starts_with(&format!("{}\t{id}\tharness permission", asks[&id][0].id)));
    assert!(!text.contains("no pending"));
}

#[test]
fn what_sessions_ask_is_told_in_one_line() {
    let [first, second, third] = [(); 3].map(|()| SessionId::new());
    let asks = asked(
        &[permission(first)],
        &[question(second, false), question(third, true)],
    );
    assert_eq!(asks[&first][0].kind, SessionAskKind::Permission);
    assert_eq!(asks[&first][0].text, "shell: git push --force");
    assert_eq!(asks[&second][0].id, "e1");
    assert_eq!(asks[&second][0].text, "Which port?");
    assert!(!asks.contains_key(&third), "nothing waits for that answer");
}

fn session(states: &[&str], outcome: &serde_json::Value) -> SessionStatus {
    let id = SessionId::new();
    let glance = serde_json::from_value(json!({
        "session_id": id, "parent_id": null, "title": "a\u{1b}[2Jb", "updated_at_ms": 1,
        "activity": {
            "session_id": id, "parent_id": null, "states": states, "evidence": null,
            "coverage": "complete", "observed_at_ms": 1,
        },
        "model": null, "usage": null, "preview": null,
        "children": {"observed": 0, "more": false, "complete": true},
        "pending_interactions": 0, "coverage": "complete", "issues": [],
        "work": {"outcome": outcome, "last_text": "I am\ndone"},
    }))
    .unwrap();
    SessionStatus {
        glance,
        working_directory: None,
        created_at_ms: None,
        asks: Vec::new(),
    }
}

#[test]
fn each_state_has_its_word() {
    let none = serde_json::Value::Null;
    for (states, outcome, word) in [
        (["running"], json!({"outcome": "unfinished"}), "working"),
        (["permission_wait"], none.clone(), "waits for an answer"),
        (
            ["running"],
            json!({"outcome": "usage_limit", "reason": null, "until_ms": 1, "goes_on": true}),
            "waits for a usage limit",
        ),
        (
            ["idle"],
            json!({"outcome": "usage_limit", "reason": null, "until_ms": null}),
            "at a usage limit",
        ),
        // The turn stays open although the limit stopped it, until that ends.
        (
            ["running"],
            json!({"outcome": "usage_limit", "reason": null, "until_ms": 6}),
            "at a usage limit",
        ),
        (
            ["running"],
            json!({"outcome": "usage_limit", "reason": null, "until_ms": 5}),
            "working",
        ),
        (["idle"], json!({"outcome": "completed"}), "finished"),
        (["idle"], json!({"outcome": "interrupted"}), "interrupted"),
        (
            ["idle"],
            json!({"outcome": "failed", "reason": "x"}),
            "failed",
        ),
        (["idle"], json!({"outcome": "unfinished"}), "failed"),
        (["unknown"], none.clone(), "unknown"),
        (["idle"], none, "idle"),
    ] {
        assert_eq!(doing(&session(&states, &outcome), 5), word, "{outcome}");
    }
}

#[test]
fn a_report_has_a_line_for_each_session() {
    let report = SessionStatusReport {
        version: SESSION_STATUS_VERSION,
        observed_at_ms: 1,
        sessions: vec![session(&["idle"], &json!({"outcome": "completed"}))],
        issues: vec!["something\nis missing".into()],
    };
    let mut output = Vec::new();
    write_report(&mut output, &report).unwrap();
    let id = report.sessions[0].glance.session_id;
    assert_eq!(
        String::from_utf8(output).unwrap(),
        format!("{id}\tfinished\ta [2Jb\tI am done\nissue: something is missing\n")
    );
}

#[test]
fn a_delayed_tool_shows_its_age_without_hiding_a_prompt() {
    let mut running = session(&["running"], &serde_json::Value::Null);
    running.glance.work.tool_wait =
        serde_json::from_value(json!({"tool":"Bash","since_ms":123})).unwrap();
    let mut report = SessionStatusReport {
        version: SESSION_STATUS_VERSION,
        observed_at_ms: 240_123,
        sessions: vec![running],
        issues: Vec::new(),
    };
    let mut output = Vec::new();
    write_report(&mut output, &report).unwrap();
    assert!(
        String::from_utf8(output)
            .unwrap()
            .ends_with("\tsilent\ta [2Jb\tNo start confirmed for Bash (4m)\n")
    );
    report.sessions[0]
        .glance
        .activity
        .states
        .push(SessionActivityState::PermissionWait);
    assert_eq!(
        doing(&report.sessions[0], report.observed_at_ms),
        "waits for an answer"
    );
}
