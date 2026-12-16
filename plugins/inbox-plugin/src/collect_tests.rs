use super::*;
use crate::test_support::{FakeSource, permission, question, routed, run};
use bcode_inbox_plugin_models::AttentionKind;
use serde_json::json;

fn ids(snapshot: &InboxSnapshot) -> Vec<&str> {
    snapshot.items.iter().map(|item| item.id.as_str()).collect()
}

#[tokio::test]
async fn related_items_come_first_and_nothing_is_hidden() {
    let viewer = SessionId::new();
    let child = SessionId::new();
    let grandchild = SessionId::new();
    let stranger = SessionId::new();
    let step = SessionId::new();
    let mut source = FakeSource::new();
    source.add_session(viewer, None, "Mine");
    source.add_session(child, Some(viewer), "Child");
    source.add_session(grandchild, Some(child), "Grandchild");
    source.add_session(stranger, None, "Elsewhere");
    source.add_session(step, None, "Agent step");
    source.permissions = vec![
        permission("p-stranger", stranger, "shell", &json!({ "command": "ls" })),
        permission(
            "p-grandchild",
            grandchild,
            "shell",
            &json!({ "command": "make" }),
        ),
        permission("p-step", step, "edit", &json!({ "path": "src/lib.rs" })),
        routed(
            permission("p-routed", stranger, "shell", &json!({})),
            viewer,
        ),
        permission(
            "p-mine",
            viewer,
            "shell",
            &json!({ "command": "cargo test" }),
        ),
    ];
    source.questions = vec![question("q-child", child, json!({ "question": "Which?" }))];
    source.runs = Some(vec![run("run-1", Some(viewer), 1_000, Some(step), &[])]);

    let snapshot = collect(&source, Some(viewer)).await.unwrap();

    assert_eq!(snapshot.items.len(), 6, "every pending item is listed");
    let mine: Vec<_> = snapshot
        .items
        .iter()
        .filter(|item| item.group == AttentionGroup::Mine)
        .map(|item| (item.id.as_str(), item.relation))
        .collect();
    assert_eq!(
        mine,
        [
            ("perm:p-grandchild", Some(AttentionRelation::ChildSession)),
            (
                "perm:p-step",
                Some(AttentionRelation::CurrentSessionWorkflow)
            ),
            (
                "perm:p-routed",
                Some(AttentionRelation::RoutedToCurrentSession)
            ),
            ("perm:p-mine", Some(AttentionRelation::CurrentSession)),
            ("ask:q-child", Some(AttentionRelation::ChildSession)),
        ]
    );
    assert_eq!(ids(&snapshot).last(), Some(&"perm:p-stranger"));
    let step_item = &snapshot.items[1];
    assert_eq!(step_item.session_name.as_deref(), Some("Agent step"));
    let workflow = step_item.workflow.as_ref().unwrap();
    assert_eq!(workflow.run_id, "run-1");
    assert_eq!(workflow.step_key.as_deref(), Some("build"));
    assert!(step_item.allows(AttentionAction::OpenRun));
}

#[tokio::test]
async fn oldest_first_within_a_group_and_untimed_items_keep_source_order() {
    let viewer = SessionId::new();
    let other = SessionId::new();
    let mut source = FakeSource::new();
    source.add_session(viewer, None, "Mine");
    source.permissions = vec![
        permission("p-2", other, "shell", &json!({})),
        permission("p-1", other, "shell", &json!({})),
    ];
    source.runs = Some(vec![
        run(
            "new",
            None,
            3_000,
            None,
            &[(1, "approval", "b", "approval", None, None)],
        ),
        run(
            "old",
            None,
            1_000,
            None,
            &[(1, "approval", "a", "approval", None, None)],
        ),
        run(
            "mine",
            Some(viewer),
            2_000,
            None,
            &[(1, "approval", "m", "approval", Some("Ship it?"), None)],
        ),
    ]);

    let snapshot = collect(&source, Some(viewer)).await.unwrap();

    assert_eq!(
        ids(&snapshot),
        [
            "gate:mine:1:approval/m",
            "gate:old:1:approval/a",
            "gate:new:1:approval/b",
            "perm:p-2",
            "perm:p-1",
        ]
    );
    assert_eq!(snapshot.items[0].since_ms, Some(2_000));
    assert_eq!(snapshot.items[0].summary, "deploy › review: Ship it?");
}

#[tokio::test]
async fn without_a_viewer_everything_is_one_group() {
    let session = SessionId::new();
    let mut source = FakeSource::new();
    source.permissions = vec![permission("p", session, "shell", &json!({}))];
    let snapshot = collect(&source, None).await.unwrap();
    assert_eq!(snapshot.items[0].group, AttentionGroup::Other);
    assert_eq!(snapshot.items[0].relation, None);
}

#[tokio::test]
async fn summaries_describe_requests_on_one_line() {
    let session = SessionId::new();
    let mut source = FakeSource::new();
    source.permissions = vec![
        permission(
            "p",
            session,
            "shell",
            &json!({ "command": "cargo test\n  --workspace", "timeout": 5 }),
        ),
        permission(
            "long",
            session,
            "web_fetch",
            &json!({ "url": "x".repeat(500) }),
        ),
    ];
    source.questions = vec![
        question(
            "q",
            session,
            json!({ "questions": [{ "question": "Pick one" }, { "question": "And?" }] }),
        ),
        question("opaque", session, json!([1, 2])),
    ];
    let snapshot = collect(&source, None).await.unwrap();
    let summary = |id: &str| {
        snapshot
            .items
            .iter()
            .find(|item| item.id == id)
            .unwrap()
            .summary
            .clone()
    };
    assert_eq!(summary("perm:p"), "shell: cargo test --workspace");
    assert!(summary("perm:long").ends_with('…'));
    assert_eq!(summary("perm:long").chars().count(), MAX_SUMMARY_CHARS + 1);
    assert_eq!(summary("ask:q"), "Pick one (+1 more)");
    assert_eq!(
        summary("ask:opaque"),
        "bcode.question asks (bcode.question.ask)"
    );
    let detail = &snapshot.items[0].detail;
    assert!(
        detail.contains("\"timeout\": 5"),
        "full arguments: {detail}"
    );
}

#[tokio::test]
async fn actions_follow_the_source_kind() {
    use AttentionAction::{Answer, Approve, Deny, OpenRun, OpenSession, RespondInSession};
    let session = SessionId::new();
    let mut source = FakeSource::new();
    let mut once = permission("once", session, "shell", &json!({}));
    once.can_remember_policy = false;
    source.permissions = vec![once];
    source.questions = vec![question("q", session, json!({}))];
    source.runs = Some(vec![run(
        "r",
        Some(session),
        1,
        None,
        &[
            (1, "approval", "a", "approval", None, None),
            (
                1,
                "input",
                "i",
                "input",
                None,
                Some(json!({ "type": "string" })),
            ),
        ],
    )]);
    let snapshot = collect(&source, None).await.unwrap();
    let actions = |id: &str| {
        snapshot
            .items
            .iter()
            .find(|item| item.id == id)
            .unwrap()
            .actions
            .clone()
    };
    assert_eq!(actions("perm:once"), [Approve, Deny, OpenSession]);
    assert_eq!(actions("ask:q"), [RespondInSession, OpenSession]);
    assert_eq!(
        actions("gate:r:1:approval/a"),
        [Approve, Deny, OpenRun, OpenSession]
    );
    assert_eq!(actions("gate:r:1:input/i"), [Answer, OpenRun, OpenSession]);
}

#[tokio::test]
async fn a_missing_workflow_plugin_is_a_diagnostic_not_a_failure() {
    let session = SessionId::new();
    let mut source = FakeSource::new();
    source.runs = None;
    source.permissions = vec![permission("p", session, "shell", &json!({}))];
    let snapshot = collect(&source, None).await.unwrap();
    assert_eq!(snapshot.items.len(), 1);
    assert_eq!(snapshot.items[0].kind, AttentionKind::Permission);
    assert!(snapshot.diagnostics[0].contains("workflow gates could not be read"));
}

#[tokio::test]
async fn an_unreachable_daemon_says_what_to_do() {
    let source = FakeSource {
        unreachable: true,
        ..FakeSource::new()
    };
    let error = collect(&source, None).await.unwrap_err();
    assert!(error.message().contains("bcode server status"), "{error}");
}

#[tokio::test]
async fn summary_counts_mine_and_lists_the_first_items() {
    let viewer = SessionId::new();
    let other = SessionId::new();
    let mut source = FakeSource::new();
    source.add_session(viewer, None, "Mine");
    source.permissions = vec![
        permission("other", other, "shell", &json!({})),
        permission("mine", viewer, "shell", &json!({})),
    ];
    source.questions = vec![question("q", other, json!({}))];
    let summary = collect(&source, Some(viewer)).await.unwrap().summary(2);
    assert_eq!(summary.counts.total, 3);
    assert_eq!(summary.counts.mine, 1);
    assert_eq!(summary.counts.of(AttentionKind::Permission), 2);
    assert_eq!(summary.counts.of(AttentionKind::Question), 1);
    assert_eq!(
        summary
            .items
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        ["perm:mine", "perm:other"]
    );
}

#[tokio::test]
async fn run_inspection_is_bounded() {
    let mut source = FakeSource::new();
    source.runs = Some(
        (0..MAX_INSPECTED_RUNS + 3)
            .map(|index| {
                run(
                    &format!("run-{index}"),
                    None,
                    u64::try_from(index).unwrap(),
                    None,
                    &[(1, "approval", "a", "approval", None, None)],
                )
            })
            .collect(),
    );
    let snapshot = collect(&source, None).await.unwrap();
    assert_eq!(snapshot.items.len(), MAX_INSPECTED_RUNS);
    assert!(
        snapshot.diagnostics[0].contains("3 open gates not listed"),
        "{:?}",
        snapshot.diagnostics
    );
}

#[tokio::test]
async fn a_workflow_agent_prompt_routed_to_the_launching_session_is_listed_once_as_routed() {
    let launcher = SessionId::new();
    let step = SessionId::new();
    let mut source = FakeSource::new();
    source.add_session(launcher, None, "Chat");
    // The agent step's child of the launching session routes its prompts there.
    source.add_session(step, Some(launcher), "review · implement");
    source.permissions = vec![routed(
        permission("p-step", step, "shell", &json!({ "command": "make" })),
        launcher,
    )];
    source.runs = Some(vec![run("run-1", Some(launcher), 1_000, Some(step), &[])]);

    let snapshot = collect(&source, Some(launcher)).await.unwrap();

    assert_eq!(
        ids(&snapshot),
        ["perm:p-step"],
        "one item, not one per path"
    );
    let item = &snapshot.items[0];
    assert_eq!(item.group, AttentionGroup::Mine);
    assert_eq!(
        item.relation,
        Some(AttentionRelation::RoutedToCurrentSession)
    );
    assert_eq!(
        item.session_id,
        Some(step),
        "the source stays the agent's session"
    );
    assert_eq!(
        item.workflow
            .as_ref()
            .map(|workflow| workflow.run_id.as_str()),
        Some("run-1")
    );
    // Summaries carry the relation, so the TUI can tell the prompt is already on screen.
    assert_eq!(
        item.brief().relation,
        Some(AttentionRelation::RoutedToCurrentSession)
    );
}
