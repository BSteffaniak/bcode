use super::*;
use crate::{
    choose::{Which, choose},
    fleet::{Fleet, asking, failed, finished, git, working},
    panel::fleet::{self, agent},
};
use bcode_machine_models::{AgentState, CheckoutStatus};
use bcode_machines_ui::models::Doing;
use serde_json::json;

async fn seen(fleet: &Fleet, earlier: &Found, thorough: bool) -> Result<Found, String> {
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let chosen = choose(&providers, &Which::new(&[], true)).await;
    let one = &chosen.machines[0];
    at(one.provider, &one.machine, earlier, thorough).await
}

fn doing(found: &Found) -> Vec<bcode_machines_ui::models::AgentStatus> {
    let look = found.look.as_ref().expect("look");
    (look.agents.iter())
        .map(|told| agent(found, told, crate::cli::now()))
        .collect()
}

#[tokio::test]
async fn a_look_tells_what_an_agent_does_now_and_since_when() {
    let fleet = Fleet::new(["web"]);
    let checkout = fleet.home("web").join("work/app");
    std::fs::create_dir_all(checkout.join("src")).expect("directory");
    git(&checkout, &["init", "-q", "-b", "topic"]);
    std::fs::write(checkout.join("file"), "").expect("file");
    let mut session = working("Fix\u{1b}[2J it");
    session.working_directory = Some(checkout.join("src"));
    fleet.agents("web", std::slice::from_ref(&session));
    let began = crate::cli::now() - 300;
    let history = json!({"events": [
        {"sequence": 0, "timestamp_ms": began * 1000, "kind":
            {"submission_activated": {"submission_id": "a", "text": "Fix it"}}},
        {"sequence": 1, "timestamp_ms": began * 1000 + 5, "kind":
            {"positioned_tool_call_requested": {"tool_name": "shell.run",
                "arguments_json": "{\"command\":\"cargo test\"}"}}}]});
    fleet.write(
        "web",
        "history",
        &serde_json::to_string_pretty(&history).expect("JSON"),
    );

    let first = seen(&fleet, &Found::default(), true).await.expect("look");
    let [agent] = &doing(&first)[..] else {
        panic!("one agent");
    };
    assert_eq!((agent.doing, &*agent.title), (Doing::Working, "Fix[2J it"));
    // Its conversation is not known yet, but what it said last is.
    assert_eq!(agent.activity.as_deref(), Some("Said last in Fix[2J it[2J"));
    assert_eq!(agent.branch.as_deref(), Some("topic"));
    assert_eq!(agent.directory.as_deref(), Some("~/work/app/src"));

    std::fs::remove_dir_all(&checkout).expect("removed");
    let second = seen(&fleet, &first, false).await.expect("look");
    let [agent] = &doing(&second)[..] else {
        panic!("one agent");
    };
    assert_eq!(agent.activity.as_deref(), Some("shell.run cargo test"));
    assert!(agent.since.is_some_and(|since| since.abs_diff(began) < 5));
    let look = second.look.as_ref().expect("look");
    assert_eq!(
        look.checkouts.len(),
        1,
        "as they were at the last whole look"
    );
    assert!(fleet::usage(&look.resources).is_some_and(|usage| usage.disk_total > 0));

    // The conversation of an agent that is done is not read again and again.
    fleet.agents("web", &[finished("Fix it")]);
    let third = seen(&fleet, &second, false).await.expect("look");
    let read = || std::fs::read_to_string(fleet.home("web").join("read")).expect("read");
    let before = read();
    let fourth = seen(&fleet, &third, true).await.expect("look");
    assert_eq!(read(), before);
    assert_eq!(doing(&fourth)[0].doing, Doing::Finished);
    let checkouts = fourth.look.expect("look").checkouts;
    assert_eq!(checkouts, Vec::<CheckoutStatus>::new());
}

#[tokio::test]
async fn an_agent_that_asks_is_told_with_all_that_is_needed_to_answer() {
    let fleet = Fleet::new(["web"]);
    let session = asking("Clean", "p", "Run rm -r a");
    let id = session.glance.session_id;
    fleet.agents("web", &[session]);
    fleet.write(
        "web",
        "permissions",
        &serde_json::to_string_pretty(&json!([{"permission_id": "p", "session_id": id,
            "tool_name": "shell.run", "arguments_json": "{\"command\":\"rm -r a\"}",
            "can_remember_policy": true, "policy_reason": "it deletes"}]))
        .expect("JSON"),
    );
    let found = seen(&fleet, &Found::default(), false).await.expect("look");
    let [agent] = &doing(&found)[..] else {
        panic!("one agent");
    };
    assert_eq!(agent.activity.as_deref(), Some("Run rm -r a"));
    assert_eq!(
        agent.asks,
        [Ask {
            id: "p".to_owned(),
            kind: AskKind::Permission {
                tool: "shell.run".to_owned(),
                detail: "command: rm -r a\n\nWhy it asks: it deletes".to_owned(),
                can_remember: true,
            },
        }]
    );
}

#[tokio::test]
async fn a_machine_that_cannot_tell_all_tells_what_it_can() {
    let fleet = Fleet::new(["web"]);
    fleet.program("web", "bcode", "#!/bin/sh\nexit 2\n");
    let found = seen(&fleet, &Found::default(), false).await.expect("look");
    let look = found.look.expect("look");
    assert!(look.agents_unknown && look.resources.disk_total_bytes.is_some());

    fleet.write("web", "unreachable", "");
    assert!(seen(&fleet, &Found::default(), false).await.is_err());
    assert!(read("Welcome!\n", None, &Found::default(), false, 1).is_err());
}

#[test]
fn what_a_slow_machine_told_in_time_is_not_lost() {
    let report = json!({"version": 1, "observed_at_ms": 1, "sessions": [working("Docs")]});
    let output = format!("@look time 1\n@look home /home/me\n{report}\n--- load 2.5\n");
    let cut = || Some("did not answer within 45 seconds".to_owned());
    let found = read(&output, cut(), &Found::default(), true, 1).expect("found");
    assert_eq!(found.home, "/home/me");
    let look = found.look.expect("look");
    assert_eq!(look.agents.len(), 1);
    assert!(look.checkouts_unknown && look.problems[0].contains("45 seconds"));
    // The next look, which leaves the checkouts out, does not make them known.
    let earlier = Found {
        look: Some(look),
        ..Found::default()
    };
    let output = format!("{output}--- end\n");
    let next = read(&output, None, &earlier, false, 1).expect("found");
    assert!(next.look.expect("look").checkouts_unknown);
    let nothing = read("Welcome!", cut(), &earlier, false, 1);
    assert!(nothing.expect_err("nothing").contains("45 seconds"));
}

#[test]
fn questions_keep_what_is_needed_to_answer_them() {
    let id = SessionId::new();
    let list = json!([{"session_id": id, "request": {"exchange_id": "x",
        "schema": "bcode.question.request", "payload": {"title": "T", "questions": [
            {"question": "Which?", "selection_mode": "multiple", "custom": true, "options": [
                {"label": "One", "value": "1", "description": "first"}, {"label": "Two"}]}]}}},
        {"session_id": id, "request": {"exchange_id": "y", "schema": "other",
            "payload": {"title": "Sign in"}}}]);
    let mut asks = Asks::new();
    interactions(&list.to_string(), &mut asks);
    let kinds: Vec<_> = asks[&id].iter().map(|ask| &ask.kind).collect();
    let option = |value: &str, label: &str, about: Option<&str>| Choice {
        value: value.to_owned(),
        label: label.to_owned(),
        about: about.map(str::to_owned),
    };
    let question = Question {
        text: "Which?".to_owned(),
        options: vec![
            option("1", "One", Some("first")),
            option("Two", "Two", None),
        ],
        several: true,
        free: true,
    };
    assert_eq!(
        kinds,
        [
            &AskKind::Questions {
                questions: vec![question]
            },
            &AskKind::Other {
                text: "Sign in".to_owned()
            },
        ]
    );
}

#[test]
fn an_agent_is_shown_with_the_innermost_branch_and_the_reason_it_failed() {
    let session = failed("Fix it", "no\nroom");
    let checkout = |directory: &str, branch: &str| CheckoutStatus {
        directory: directory.to_owned(),
        branch: Some(branch.to_owned()),
        uncommitted_files: 0,
        unpushed_commits: 0,
        stashes: 0,
        unread: false,
        pull_request: None,
    };
    let mut look = look::read("--- nothing\n--- end", At::Agents, None).expect("look");
    look.checkouts = vec![checkout("work", "outer"), checkout("work/app", "inner")];
    let told = bcode_machine_models::AgentStatus {
        session_id: session.glance.session_id,
        parent_id: None,
        title: None,
        directory: Some("/home/me/work/app/src".to_owned()),
        state: AgentState::Failed {
            reason: Some("no\nroom".to_owned()),
        },
        created_at_ms: None,
        last_activity_ms: 1_000_000,
        last_text: Some("Trying".to_owned()),
        harness: None,
        model: None,
        queued_messages: 0,
    };
    let found = Found {
        look: Some(look),
        home: "/home/me".to_owned(),
        // The machine's clock is ten minutes ahead of this computer's.
        ahead: -600,
        ..Found::default()
    };
    let agent = agent(&found, &told, 5000);
    assert_eq!(agent.branch.as_deref(), Some("inner"));
    assert_eq!(agent.activity.as_deref(), Some("no room"));
    assert_eq!(agent.since, Some(400));
    let mut waiting = told;
    waiting.state = AgentState::Silent {
        tool: Some("Bash".into()),
        since_ms: 900_000,
    };
    let delayed = fleet::agent(&found, &waiting, 5000);
    assert_eq!(
        delayed.activity.as_deref(),
        Some("No start confirmed for Bash")
    );
    assert_eq!(delayed.since, Some(300));
}

#[test]
fn a_request_that_is_too_long_says_first_that_it_is_cut() {
    let session = bcode_session_models::SessionId::new();
    let ask = |text: &str| {
        let arguments = json!({"path": "a", "contents": text}).to_string();
        let list = json!([{"session_id": session, "permission_id": "p", "tool_name": "write",
            "arguments_json": arguments, "policy_reason": "It writes"}]);
        let mut asks = Asks::new();
        permissions(&list.to_string(), &mut asks);
        let AskKind::Permission { detail, .. } = asks[&session][0].kind.clone() else {
            panic!("a permission");
        };
        detail
    };
    let whole = "é\n".repeat(5000);
    assert_eq!(ask(&whole).matches('é').count(), 5000);
    let cut = ask(&"é\n".repeat(5_000_000));
    assert!(cut.chars().count() < MOST_ASKED + 500);
    assert!(cut.starts_with("This is only the beginning"));
    assert!(cut.contains("Open the session to see all") && cut.contains("path: a"));
    assert!(cut.ends_with("Why it asks: It writes"));
}
