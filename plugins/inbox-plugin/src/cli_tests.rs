use super::*;
use crate::test_support::{Call, FakeSource, permission, question, run as run_fixture};
use serde_json::json;

fn parse(args: &[&str]) -> Result<InboxCli, clap::Error> {
    let matches = InboxCli::command().try_get_matches_from(args)?;
    InboxCli::from_arg_matches(&matches)
}

fn fixture() -> (FakeSource, SessionId) {
    let viewer = SessionId::new();
    let other = SessionId::new();
    let mut source = FakeSource::new();
    source.add_session(viewer, None, "Fix tests");
    source.permissions = vec![
        permission(
            "perm-1",
            other,
            "shell",
            &json!({ "command": "rm -rf build" }),
        ),
        permission(
            "perm-2",
            viewer,
            "shell",
            &json!({ "command": "cargo test" }),
        ),
    ];
    source.questions = vec![question("ex-1", other, json!({ "question": "Which?" }))];
    source.runs = Some(vec![run_fixture(
        "run-1",
        None,
        1_000,
        None,
        &[(3, "answer", "k", "input", Some("Name?"), None)],
    )]);
    (source, viewer)
}

#[test]
fn grammar_accepts_every_subcommand() {
    let session = SessionId::new().to_string();
    assert!(parse(&["inbox"]).unwrap().command.is_none());
    assert!(parse(&["inbox", "--json"]).unwrap().json);
    assert_eq!(
        parse(&["inbox", "--session", &session]).unwrap().session,
        Some(session.parse().unwrap())
    );
    assert!(matches!(
        parse(&["inbox", "approve", "perm:a", "--remember"])
            .unwrap()
            .command,
        Some(InboxCommand::Approve { remember: true, .. })
    ));
    assert!(matches!(
        parse(&["inbox", "deny", "perm:a", "--session", &session])
            .unwrap()
            .command,
        Some(InboxCommand::Deny { .. })
    ));
    assert!(matches!(
        parse(&["inbox", "answer", "gate:x", "hello"])
            .unwrap()
            .command,
        Some(InboxCommand::Answer {
            text: Some(_),
            json: None,
            ..
        })
    ));
    assert!(matches!(
        parse(&["inbox", "answer", "gate:x", "--json", "{\"a\":1}"])
            .unwrap()
            .command,
        Some(InboxCommand::Answer {
            text: None,
            json: Some(_),
            ..
        })
    ));
    assert!(parse(&["inbox", "answer", "gate:x"]).is_err());
    assert!(parse(&["inbox", "answer", "gate:x", "text", "--json", "1"]).is_err());
    assert!(matches!(
        parse(&["inbox", "open", "perm:a", "--run"])
            .unwrap()
            .command,
        Some(InboxCommand::Open { run: true, .. })
    ));
    assert!(parse(&["inbox", "show", "perm:a", "--json"]).is_ok());
    assert!(parse(&["inbox", "approve"]).is_err());
}

#[test]
fn registration_requires_the_daemon() {
    let registration = registration();
    let matches = (registration.command)()
        .try_get_matches_from(["inbox"])
        .unwrap();
    assert!((registration.requires_daemon)(&matches));
}

#[tokio::test]
async fn list_groups_related_items_first_with_action_commands() {
    let (source, viewer) = fixture();
    let cli = parse(&["inbox", "--session", &viewer.to_string()]).unwrap();
    let out = run(&source, cli, 61_000).await.unwrap().stdout;
    let mine = out.find("Related to this session (1)").expect(&out);
    let rest = out.find("Everything else (3)").expect(&out);
    assert!(mine < rest, "{out}");
    let related = &out[mine..rest];
    assert!(
        related.contains("perm:perm-2  [permission]  shell: cargo test"),
        "{out}"
    );
    assert!(related.contains("session \"Fix tests\""), "{out}");
    assert!(
        related.contains("$ bcode inbox approve perm:perm-2 --remember"),
        "{out}"
    );
    assert!(out.contains("deploy › review: Name?  1m ago"), "{out}");
    assert!(
        out.contains("$ bcode inbox answer gate:run-1:3:answer/k <text>"),
        "{out}"
    );
    assert!(
        out.contains("$ bcode interaction respond ex-1 --payload <file>"),
        "{out}"
    );
}

#[tokio::test]
async fn empty_inbox_says_nothing_is_waiting() {
    let source = FakeSource::new();
    let out = run(&source, parse(&["inbox"]).unwrap(), 0)
        .await
        .unwrap()
        .stdout;
    assert_eq!(out, "Nothing is waiting on you.\n");
}

#[tokio::test]
async fn json_output_is_the_versioned_snapshot() {
    let (source, viewer) = fixture();
    let cli = parse(&["inbox", "--json", "--session", &viewer.to_string()]).unwrap();
    let out = run(&source, cli, 0).await.unwrap().stdout;
    let value: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(value["version"], 1);
    assert_eq!(value["viewer_session_id"], viewer.to_string());
    let first = &value["items"][0];
    assert_eq!(first["id"], "perm:perm-2");
    assert_eq!(first["kind"], "permission");
    assert_eq!(first["group"], "mine");
    assert_eq!(first["relation"], "current_session");
    assert_eq!(first["session_name"], "Fix tests");
    assert_eq!(first["summary"], "shell: cargo test");
    assert_eq!(
        first["actions"],
        json!(["approve", "approve_and_remember", "deny", "open_session"])
    );
    assert_eq!(first["source"]["kind"], "permission");
    assert_eq!(first["source"]["permission_id"], "perm-2");
    let snapshot: InboxSnapshot = serde_json::from_str(&out).unwrap();
    assert_eq!(snapshot.items.len(), 4);
}

#[tokio::test]
async fn approve_routes_to_the_permission_and_answer_to_the_gate() {
    let (source, _) = fixture();
    let out = run(
        &source,
        parse(&["inbox", "approve", "perm-1", "--remember"]).unwrap(),
        0,
    )
    .await
    .unwrap()
    .stdout;
    assert_eq!(out, "Approved shell: rm -rf build (remembered)\n");
    run(
        &source,
        parse(&["inbox", "answer", "gate:run-1", "Ada"]).unwrap(),
        0,
    )
    .await
    .unwrap();
    run(
        &source,
        parse(&["inbox", "answer", "gate:run-1", "--json", "{\"n\":1}"]).unwrap(),
        0,
    )
    .await
    .unwrap();
    let calls = source.calls();
    assert_eq!(
        calls[0],
        Call::Permission {
            permission_id: "perm-1".into(),
            approved: true,
            remember: true,
        }
    );
    assert!(matches!(&calls[1], Call::Signal { value, .. } if value == &json!("Ada")));
    assert!(matches!(&calls[2], Call::Signal { value, .. } if value == &json!({ "n": 1 })));
}

#[tokio::test]
async fn invalid_json_answers_say_how_to_send_text() {
    let (source, _) = fixture();
    let error = run(
        &source,
        parse(&["inbox", "answer", "gate:run-1", "--json", "{oops"]).unwrap(),
        0,
    )
    .await
    .unwrap_err();
    assert!(error.message().contains("without --json"), "{error}");
    assert_eq!(source.calls(), []);
}

#[tokio::test]
async fn open_asks_the_host_for_the_session_or_the_run() {
    let (source, viewer) = fixture();
    let outcome = run(&source, parse(&["inbox", "open", "perm-2"]).unwrap(), 0)
        .await
        .unwrap();
    assert_eq!(
        outcome.host_action,
        Some(StaticCliHostAction::OpenSessionTui { session_id: viewer })
    );
    assert_eq!(outcome.stdout, "");
    let outcome = run(
        &source,
        parse(&["inbox", "open", "gate:run-1", "--run"]).unwrap(),
        0,
    )
    .await
    .unwrap();
    assert_eq!(
        outcome.host_action,
        Some(StaticCliHostAction::OpenTuiSurface {
            surface_kind: "workflows".into(),
            repo_path: None,
            options: BTreeMap::from([("target".into(), "run-1".into())]),
        })
    );
    let error = run(&source, parse(&["inbox", "open", "gate:run-1"]).unwrap(), 0)
        .await
        .unwrap_err();
    assert!(error.message().contains("--run"), "{error}");
    let error = run(
        &source,
        parse(&["inbox", "open", "perm-1", "--run"]).unwrap(),
        0,
    )
    .await
    .unwrap_err();
    assert!(
        error.message().contains("bcode inbox open perm:perm-1"),
        "{error}"
    );
}

#[tokio::test]
async fn show_prints_the_full_request() {
    let (source, _) = fixture();
    let out = run(&source, parse(&["inbox", "show", "perm-1"]).unwrap(), 0)
        .await
        .unwrap()
        .stdout;
    assert!(out.contains("\"command\": \"rm -rf build\""), "{out}");
    assert!(out.contains("$ bcode inbox deny perm:perm-1"), "{out}");
}
