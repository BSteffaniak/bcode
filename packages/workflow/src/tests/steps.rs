//! Built-in step kinds: `map`, `loop`, `call` (including recursion) and plan edits.

use bcode_workflow_models::{
    AdmissionLimits, AdmissionPolicy, Block, Body, CallStep, ClusterKind, Exhaustion, Expr,
    JoinPolicy, LoopStep, MapStep, PlanEdit, PlanOp, RunStatus, SignalKey, Step, StepKey, StepKind,
    TaskOutcome, TaskStatus, WaitStep, Workflow,
};
use serde_json::{Value, json};

use super::kinds::World;
use super::support::{
    Backend, START, Store, all_commits, config, engine, engine_with, plugin, result_of,
    root_outcome, status_of, submission, task_by_step,
};
use crate::{EngineError, ManualClock};

fn setup() -> (ManualClock, World) {
    (ManualClock::new(START), World::default())
}

fn map(key: &str, over: &str, body: Body, join: JoinPolicy, concurrency: Option<u32>) -> Step {
    Step::new(
        key.into(),
        StepKind::Map(MapStep {
            over: Expr::new(over),
            body,
            join,
            concurrency,
        }),
    )
}

/// A block body that parks when `park_when` holds, fails when `fail_when` holds, and otherwise
/// echoes `item`.
fn branching_body(park_when: &str, fail_when: &str) -> Body {
    Body::Block(Block {
        steps: vec![
            plugin("park", "park", json!({ "key": "p" })).with_when(park_when),
            plugin("bad", "fail", json!({ "class": "terminal" })).with_when(fail_when),
            plugin("echo", "echo", Value::Null)
                .with_when(format!("!({park_when}) && !({fail_when})"))
                .with_input("item"),
        ],
        output_from: Some(Expr::new("steps.echo.output")),
    })
}

async fn map_all_settled_respects_concurrency(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let body = Body::Step(Box::new(
        plugin("double", "echo", Value::Null).with_input("item * 2"),
    ));
    let workflow = Workflow::new(
        "fan",
        vec![map("m", "input", body, JoinPolicy::AllSettled, Some(2))],
    )
    .with_output_from("steps.m.output");
    let run = engine
        .submit(submission(workflow, json!([1, 2, 3])))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("run");
    assert_eq!(
        result_of(&engine, &run).await,
        json!([
            { "status": "completed", "result": 2 },
            { "status": "completed", "result": 4 },
            { "status": "completed", "result": 6 },
        ])
    );
    let tasks = engine.reader().tasks(&run).await.expect("tasks");
    let elements: Vec<&str> = tasks
        .iter()
        .filter_map(|task| task.step_key.as_ref().map(StepKey::as_str))
        .filter(|key| key.starts_with("m["))
        .collect();
    assert_eq!(elements, ["m[0]", "m[1]", "m[2]"]);
    let graph = engine.inspect(&run).await.expect("inspect").graph;
    let cluster = graph.clusters.first().expect("cluster");
    assert_eq!(cluster.kind, ClusterKind::Map);
    assert_eq!(cluster.members.len(), 3);
}

async fn map_fail_fast_aborts_running_elements(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let workflow = Workflow::new(
        "fan-fail",
        vec![map(
            "m",
            "[0, 1, 2]",
            branching_body("item != 1", "item == 1"),
            JoinPolicy::FailFast,
            None,
        )],
    );
    let run = engine
        .submit(submission(workflow, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("run");
    assert_eq!(status_of(&engine, &run).await, RunStatus::Failed);
    match task_by_step(&engine, &run, "m").await.terminal_outcome() {
        Some(TaskOutcome::Failed { error }) => assert_eq!(error.code, "element_failed"),
        other => panic!("map should fail: {other:?}"),
    }
    for element in ["m[0]", "m[2]"] {
        assert!(matches!(
            task_by_step(&engine, &run, element)
                .await
                .terminal_outcome(),
            Some(TaskOutcome::Aborted { .. })
        ));
        assert!(matches!(
            task_by_step(&engine, &run, &format!("{element}/park"))
                .await
                .terminal_outcome(),
            Some(TaskOutcome::Aborted { .. })
        ));
    }
}

async fn map_any_takes_the_first_result_and_aborts_the_rest(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let workflow = Workflow::new(
        "fan-any",
        vec![map(
            "m",
            "['slow', 'fast']",
            branching_body("item == 'slow'", "false"),
            JoinPolicy::Any,
            None,
        )],
    )
    .with_output_from("steps.m.output");
    let run = engine
        .submit(submission(workflow, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("run");
    assert_eq!(result_of(&engine, &run).await, json!("fast"));
    assert!(matches!(
        task_by_step(&engine, &run, "m[0]").await.terminal_outcome(),
        Some(TaskOutcome::Aborted { .. })
    ));
}

fn loop_step(until: Option<&str>, max: Option<u32>, on_exhausted: Exhaustion) -> Step {
    Step::new(
        "l".into(),
        StepKind::Loop(LoopStep {
            body: Body::Step(Box::new(
                plugin("body", "echo", Value::Null)
                    .with_input("iteration * 10 + (previous == null ? 0 : previous)"),
            )),
            until: until.map(Expr::new),
            max,
            on_exhausted,
        }),
    )
}

async fn loop_repeats_until_its_condition_or_maximum(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let until = Workflow::new(
        "loop",
        vec![loop_step(Some("output >= 30"), Some(10), Exhaustion::Fail)],
    )
    .with_output_from("steps.l.output");
    let run = engine
        .submit(submission(until, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("run");
    assert_eq!(result_of(&engine, &run).await, json!(30));
    for iteration in 0..3 {
        let task = task_by_step(&engine, &run, &format!("l#{iteration}")).await;
        assert_eq!(task.status(), TaskStatus::Terminal);
    }
    let graph = engine.inspect(&run).await.expect("inspect").graph;
    assert_eq!(graph.clusters[0].kind, ClusterKind::Loop);

    let emit = Workflow::new(
        "loop-emit",
        vec![loop_step(Some("false"), Some(2), Exhaustion::Emit)],
    )
    .with_output_from("steps.l.output");
    let run = engine
        .submit(submission(emit, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("run");
    assert_eq!(result_of(&engine, &run).await, json!(10));

    let fail = Workflow::new(
        "loop-fail",
        vec![loop_step(None, Some(2), Exhaustion::Fail)],
    );
    let run = engine
        .submit(submission(fail, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("run");
    match task_by_step(&engine, &run, "l").await.terminal_outcome() {
        Some(TaskOutcome::Failed { error }) => assert_eq!(error.code, "loop_exhausted"),
        other => panic!("loop should be exhausted: {other:?}"),
    }
}

async fn loop_and_map_inputs_become_their_bodies_input(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let looped = Step::new(
        "l".into(),
        StepKind::Loop(LoopStep {
            body: Body::Step(Box::new(
                plugin("body", "echo", Value::Null).with_input("input.base + iteration"),
            )),
            until: Some(Expr::new("iteration >= 1")),
            max: Some(5),
            on_exhausted: Exhaustion::Fail,
        }),
    )
    .with_needs(["seed"])
    .with_input("{'base': steps.seed.output}");
    let mapped = map(
        "m",
        "[1, 2]",
        Body::Step(Box::new(
            plugin("add", "echo", Value::Null).with_input("input.base + item"),
        )),
        JoinPolicy::AllSettled,
        None,
    )
    .with_needs(["seed"])
    .with_input("{'base': steps.seed.output}");
    let plain = map(
        "p",
        "[0]",
        Body::Step(Box::new(
            plugin("outer", "echo", Value::Null).with_input("input"),
        )),
        JoinPolicy::AllSettled,
        None,
    );
    let workflow = Workflow::new(
        "scoped",
        vec![
            plugin("seed", "echo", Value::Null).with_input("100"),
            looped,
            mapped,
            plain,
        ],
    )
    .with_output_from("{'loop': steps.l.output, 'map': steps.m.output, 'plain': steps.p.output}");
    let run = engine
        .submit(submission(workflow, json!("outer")))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("run");
    let result = result_of(&engine, &run).await;
    assert_eq!(result["loop"], json!(101));
    assert_eq!(result["map"][0]["result"], json!(101));
    assert_eq!(result["map"][1]["result"], json!(102));
    assert_eq!(result["plain"][0]["result"], json!("outer"));
}

fn countdown() -> Workflow {
    Workflow::new(
        "countdown",
        vec![
            Step::new(
                "down".into(),
                StepKind::Call(CallStep {
                    workflow: "countdown".into(),
                    hash: None,
                    params: None,
                }),
            )
            .with_when("input.n > 0")
            .with_input("{'n': input.n - 1}"),
        ],
    )
    .with_output_from("steps.down.status == 'skipped' ? 0 : steps.down.output + 1")
}

fn depth_limited(limits: AdmissionLimits) -> AdmissionPolicy {
    AdmissionPolicy {
        limits,
        ..AdmissionPolicy::default()
    }
}

async fn recursive_calls_are_governed_only_by_limits(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let run = engine
        .submit(submission(countdown(), json!({ "n": 4 })))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("run");
    assert_eq!(result_of(&engine, &run).await, json!(4));
    let tree = engine
        .reader()
        .runs(&crate::storage::RunQuery {
            root_run: Some(run.clone()),
            ..crate::storage::RunQuery::default()
        })
        .await
        .expect("tree");
    assert_eq!(tree.len(), 5);
    assert!(
        tree.iter()
            .all(|child| child.status == RunStatus::Completed)
    );
    assert_eq!(tree.iter().map(|child| child.depth).max(), Some(4));

    let limited =
        |limits| submission(countdown(), json!({ "n": 4 })).with_policy(depth_limited(limits));
    for limits in [
        AdmissionLimits {
            max_depth: Some(2),
            ..AdmissionLimits::default()
        },
        AdmissionLimits {
            max_descendants: Some(2),
            ..AdmissionLimits::default()
        },
    ] {
        let run = engine.submit(limited(limits)).await.expect("submit").run.id;
        engine.run_until_idle().await.expect("run");
        let outcome = root_outcome(&engine, &run).await;
        assert!(
            matches!(&outcome, TaskOutcome::Failed { .. })
                && serde_json::to_string(&outcome)
                    .expect("json")
                    .contains("limit_exceeded"),
            "{outcome:?}"
        );
    }
}

/// Nothing enforces a permission profile, so no run starts that names one: not by its own
/// definition, not by its submission, and not as a called workflow.
async fn a_permission_profile_refuses_the_run(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let refused = |result: Result<_, EngineError>| {
        let error = result.map(|_: crate::Submitted| ()).expect_err("refused");
        let EngineError::Validation(diagnostics) = error else {
            panic!("{error:?}");
        };
        assert_eq!(diagnostics[0].code, "permission_profile_unsupported");
        assert!(diagnostics[0].message.contains("review"));
    };
    let plain = Workflow::new("plain", vec![plugin("x", "echo", Value::Null)]);
    let mut restricted = plain.clone();
    restricted.name = "restricted".into();
    restricted.policy.permissions = Some("review".into());
    refused(
        engine
            .submit(submission(restricted.clone(), Value::Null))
            .await,
    );
    let policy = AdmissionPolicy {
        permissions: Some("review".into()),
        ..AdmissionPolicy::default()
    };
    refused(
        engine
            .submit(submission(plain, Value::Null).with_policy(policy))
            .await,
    );

    // An earlier version may have stored such a definition.
    store
        .storage
        .pin_definition(
            &crate::hash::definition_ref(&restricted).expect("hash"),
            &restricted,
            START,
        )
        .await
        .expect("stored");
    let caller = Workflow::new(
        "caller",
        vec![Step::new(
            "call".into(),
            StepKind::Call(CallStep {
                workflow: "restricted".into(),
                hash: None,
                params: None,
            }),
        )],
    );
    let run = engine
        .submit(submission(caller, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("run");
    let outcome = serde_json::to_string(&root_outcome(&engine, &run).await).expect("json");
    assert!(
        outcome.contains("permission_profile_unsupported"),
        "{outcome}"
    );
}

async fn aborting_a_call_aborts_the_child_run_first(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let gate = Workflow::new(
        "inner",
        vec![Step::new(
            "gate".into(),
            StepKind::Wait(WaitStep {
                signal: "approval".into(),
                signal_key: None,
                schema: Some(bcode_workflow_models::Schema(serde_json::json!({}))),
                prompt: None,
                on_timeout: bcode_workflow_models::TimeoutBehavior::Fail,
            }),
        )],
    );
    let inner = engine
        .submit(submission(gate, Value::Null))
        .await
        .expect("pin inner")
        .run
        .id;
    let outer = Workflow::new(
        "outer",
        vec![Step::new(
            "call".into(),
            StepKind::Call(CallStep {
                workflow: "inner".into(),
                hash: None,
                params: None,
            }),
        )],
    );
    let run = engine
        .submit(submission(outer, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("park");
    let call = task_by_step(&engine, &run, "call").await;
    let child =
        crate::models::RunId::from(call.memos["child_run"].as_str().expect("child run memo"));
    assert_ne!(child, inner);
    assert_eq!(status_of(&engine, &child).await, RunStatus::Active);
    engine
        .abort_run(&run, Some("stop".into()))
        .await
        .expect("abort");
    engine.run_until_idle().await.expect("abort drains");
    assert_eq!(status_of(&engine, &child).await, RunStatus::Aborted);
    assert_eq!(status_of(&engine, &run).await, RunStatus::Aborted);
    let child_end = engine
        .reader()
        .run(&child)
        .await
        .expect("child")
        .expect("child")
        .ended_at;
    let call = task_by_step(&engine, &run, "call").await;
    assert!(child_end <= call.ended_at);
    assert!(matches!(
        call.terminal_outcome(),
        Some(TaskOutcome::Aborted { .. })
    ));
}

async fn plan_edits_change_only_unstarted_work(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let workflow = Workflow::new(
        "plan",
        vec![
            plugin("a", "park", json!({ "key": "a" })),
            plugin("b", "echo", json!({ "value": "b" })).with_needs(["a"]),
        ],
    )
    .with_output_from("steps");
    let run = engine
        .submit(submission(workflow, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("park");

    let started = engine
        .edit_plan(
            &run,
            PlanEdit {
                target: None,
                ops: vec![PlanOp::RemoveStep { key: "a".into() }],
            },
        )
        .await;
    assert!(
        matches!(started, Err(EngineError::PlanEdit(_))),
        "{started:?}"
    );

    engine
        .edit_plan(
            &run,
            PlanEdit {
                target: None,
                ops: vec![
                    PlanOp::RemoveStep { key: "b".into() },
                    PlanOp::add_step(&plugin("c", "echo", json!({ "value": "c" }))),
                    PlanOp::add_step(
                        &plugin("d", "echo", json!({ "value": "d" })).with_needs(["a"]),
                    ),
                ],
            },
        )
        .await
        .expect("edit");
    engine.run_until_idle().await.expect("added step runs");
    assert_eq!(
        task_by_step(&engine, &run, "c").await.terminal_outcome(),
        Some(&TaskOutcome::Completed { result: json!("c") })
    );

    let mut other_config = config("b");
    other_config.adopt_runs = false;
    let other = engine_with(
        std::sync::Arc::clone(&store.storage),
        other_config,
        &clock,
        &world,
    );
    let foreign = other
        .edit_plan(
            &run,
            PlanEdit {
                target: None,
                ops: vec![PlanOp::RemoveStep { key: "d".into() }],
            },
        )
        .await;
    assert!(matches!(foreign, Err(EngineError::NotOwner(_))));

    let a = task_by_step(&engine, &run, "a").await;
    engine
        .signal(&run, a.id, SignalKey::new("test.go", "a"), json!("a"))
        .await
        .expect("signal");
    engine.run_until_idle().await.expect("finish");
    let result = result_of(&engine, &run).await;
    assert_eq!(result["a"]["output"], json!("a"));
    assert_eq!(result["c"]["output"], json!("c"));
    assert_eq!(result["d"]["output"], json!("d"));
    assert!(result.get("b").is_none());
    let edits = all_commits(&*engine.reader(), &run)
        .await
        .into_iter()
        .flat_map(|commit| commit.records)
        .filter(|record| matches!(record, bcode_workflow_models::CommitRecord::PlanEdited(_)))
        .count();
    assert_eq!(edits, 1);
}

both_backends!(
    map_all_settled_respects_concurrency,
    map_fail_fast_aborts_running_elements,
    map_any_takes_the_first_result_and_aborts_the_rest,
    loop_repeats_until_its_condition_or_maximum,
    loop_and_map_inputs_become_their_bodies_input,
    recursive_calls_are_governed_only_by_limits,
    aborting_a_call_aborts_the_child_run_first,
    a_permission_profile_refuses_the_run,
    plan_edits_change_only_unstarted_work,
);
