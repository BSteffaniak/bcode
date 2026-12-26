use serde_json::{Value, json};

use crate::workflow::{
    Catalog, CatalogEntry, DiscoveryRoot, Format, PackageExport, Readiness, RootKind, RunId,
    SignalKey, Step, StepKey, StepKind, TaskId, TemplateSource, WaitStep, Workflow,
};
use crate::{
    AbortTarget, CatalogSnapshot, FeedState, SignalTarget, TaskDetail, TaskTarget, approval_value,
};

fn workflow() -> Workflow {
    Workflow::new(
        "deploy",
        vec![Step::new(
            "approve".into(),
            StepKind::Wait(WaitStep {
                signal: "approval".into(),
                signal_key: None,
                schema: None,
                prompt: None,
                on_timeout: crate::workflow::TimeoutBehavior::Fail,
            }),
        )],
    )
}

fn entry(tier: u32) -> CatalogEntry {
    let definition = workflow();
    CatalogEntry {
        name: definition.name.clone(),
        path: Some("deploy.workflow.toml".to_owned()),
        format: Some(Format::Toml),
        language: None,
        tier,
        package: None,
        template: None,
        hash: None,
        readiness: Readiness::Ready,
        diagnostics: Vec::new(),
        outline: Some(crate::workflow::outline(&definition)),
        definition: crate::workflow::definition_json(&definition),
    }
}

#[test]
fn sources_are_named_by_template_package_or_root_tier() {
    let roots = vec![
        DiscoveryRoot {
            path: "/w/.bcode/workflows".to_owned(),
            kind: RootKind::WorkspaceBcode,
            tier: 0,
        },
        DiscoveryRoot {
            path: "/c/workflows".to_owned(),
            kind: RootKind::Config,
            tier: 3,
        },
    ];
    let mut packaged = entry(3);
    packaged.package = Some(PackageExport {
        package: "release".into(),
        version: "1".into(),
        export: "deploy".into(),
        member: "deploy.workflow.toml".into(),
    });
    let mut templated = entry(9);
    templated.template = Some(TemplateSource {
        plugin: "git".into(),
    });
    let snapshot = CatalogSnapshot::new(Catalog {
        entries: vec![entry(0), entry(3), entry(7), packaged, templated],
        ..Catalog::default()
    })
    .with_roots(roots);
    let sources: Vec<String> = snapshot
        .entries()
        .iter()
        .map(|entry| snapshot.source_of(entry))
        .collect();
    assert_eq!(
        sources,
        [
            "workspace_bcode",
            "config",
            "tier:7",
            "package:release",
            "template:git"
        ]
    );
}

#[test]
fn snapshots_carry_the_core_catalog_beside_its_roots() {
    let snapshot = CatalogSnapshot::new(Catalog {
        entries: vec![entry(0)],
        ..Catalog::default()
    });
    let value = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(value["catalog"]["entries"][0]["readiness"], "ready");
    assert_eq!(value["roots"], json!([]));
    assert_eq!(
        serde_json::from_value::<CatalogSnapshot>(value).unwrap(),
        snapshot
    );
}

#[test]
fn targets_and_feed_states_round_trip_through_json() {
    let target = SignalTarget {
        run: RunId::from("r1"),
        task: TaskTarget::Step(StepKey::from("approve")),
        key: SignalKey::new("approval", "approve"),
    };
    let text = serde_json::to_string(&target).unwrap();
    assert_eq!(serde_json::from_str::<SignalTarget>(&text).unwrap(), target);

    let abort = AbortTarget::Task {
        run: RunId::new("r1"),
        task: TaskId(4),
    };
    let value = serde_json::to_value(&abort).unwrap();
    assert_eq!(value, json!({"type": "task", "run": "r1", "task": 4}));

    let state = FeedState::Disconnected {
        reason: "daemon stopped".into(),
    };
    let value = serde_json::to_value(&state).unwrap();
    assert_eq!(
        value,
        json!({"state": "disconnected", "reason": "daemon stopped"})
    );
    assert_eq!(state.reason(), Some("daemon stopped"));
}

#[test]
fn approval_values_are_objects() {
    assert_eq!(approval_value(true), json!({"approved": true}));
    assert_eq!(approval_value(false), json!({"approved": false}));
}

#[test]
fn run_summaries_and_task_details_from_before_blocked_steps_still_decode() {
    let summary: crate::RunSummary = serde_json::from_value(json!({
        "run_id": "run-1",
        "definition": { "name": "deploy", "hash": "h" },
        "status": "active",
        "created_at": 0,
        "open_gates": 1,
    }))
    .expect("an older summary decodes");
    assert_eq!(summary.blocked_on_person, 0);
    let detail: crate::TaskDetail = serde_json::from_value(json!({
        "record": {
            "run_id": "run-1",
            "id": 2,
            "kind": "agent",
            "version": 1,
            "input": null,
            "state": { "status": "sleeping", "checkpoint": { "polls": 3 } },
            "created_at": 0,
            "revision": 1,
        },
        "child_session": "s-1",
    }))
    .expect("an older task detail decodes");
    assert_eq!(detail.waiting_on, None);
}

#[test]
fn a_followed_run_reports_steps_as_they_block_and_continue() {
    use crate::{BlockedChange, BlockedSteps, PersonWait, RunSnapshot};

    let run = |waits: &[(&str, Option<&str>)]| -> RunSnapshot {
        let tasks: Vec<_> = waits
            .iter()
            .enumerate()
            .map(|(index, (step, wait))| {
                json!({
                    "record": {
                        "run_id": "run-1",
                        "id": index + 2,
                        "kind": "agent",
                        "version": 1,
                        "step_key": step,
                        "input": null,
                        "state": { "status": "sleeping", "checkpoint": {} },
                        "created_at": 0,
                        "revision": 1,
                    },
                    "child_session": format!("s-{step}"),
                    "waiting_on": wait,
                })
            })
            .collect();
        serde_json::from_value(json!({
            "summary": {
                "run_id": "run-1",
                "definition": { "name": "deploy", "hash": "h" },
                "status": "active",
                "created_at": 0,
            },
            "graph": { "run_id": "run-1", "seq": 1, "nodes": [], "edges": [], "clusters": [] },
            "tree": { "run_id": "run-1", "seq": 1, "root": null },
            "tasks": tasks,
        }))
        .expect("a snapshot")
    };
    let mut blocked = BlockedSteps::default();
    assert_eq!(
        blocked.update(&run(&[("a", None), ("b", None)])),
        Vec::new()
    );
    let changes = blocked.update(&run(&[("a", Some("permission")), ("b", None)]));
    assert_eq!(
        changes,
        [BlockedChange::Blocked {
            task: TaskId(2),
            step: "a".into(),
            wait: PersonWait::Permission,
            session: Some("s-a".into()),
        }]
    );
    assert_eq!(
        blocked.update(&run(&[("a", Some("permission")), ("b", None)])),
        Vec::new(),
        "a lasting wait is reported once"
    );
    let changes = blocked.update(&run(&[("a", None), ("b", Some("input"))]));
    assert_eq!(
        changes,
        [
            BlockedChange::Unblocked {
                task: TaskId(2),
                step: "a".into(),
            },
            BlockedChange::Blocked {
                task: TaskId(3),
                step: "b".into(),
                wait: PersonWait::Input,
                session: Some("s-b".into()),
            },
        ]
    );
    assert_eq!(
        crate::blocked_lines("b", PersonWait::Input, &[]),
        ["⚠ b needs an answer: run `bcode inbox` to see and resolve it"]
    );
}

#[test]
fn a_task_lists_its_retried_failures_and_the_one_that_ended_it() {
    let failure = |attempt: u32| {
        json!({
            "attempt": attempt,
            "error": {"class": "transient", "code": format!("lost-{attempt}"), "message": "gone"},
            "at": 10 + attempt,
        })
    };
    let record = |state: Value| {
        serde_json::from_value(json!({
            "run_id": "r1", "id": 2, "kind": "agent", "version": 1, "input": null,
            "state": state, "attempt": 2, "failures": [failure(0), failure(1)],
            "created_at": 1, "ended_at": 30, "revision": 9,
        }))
        .expect("a task record")
    };
    let shown = |detail: &TaskDetail| -> Vec<(u32, String, u64)> {
        detail
            .failures
            .iter()
            .map(|failure| (failure.attempt, failure.error.code.clone(), failure.at.0))
            .collect()
    };
    let retried = [(0, "lost-0".to_owned(), 10), (1, "lost-1".to_owned(), 11)];
    let running = TaskDetail::new(record(json!({"status": "running", "checkpoint": null})));
    assert_eq!(shown(&running), retried);

    let ended = TaskDetail::new(record(json!({
        "status": "terminal",
        "outcome": {
            "status": "failed",
            "error": {"class": "terminal", "code": "refused", "message": "no"},
        },
    })));
    assert_eq!(shown(&ended)[..2], retried);
    assert_eq!(shown(&ended)[2..], [(2, "refused".to_owned(), 30)]);
}
