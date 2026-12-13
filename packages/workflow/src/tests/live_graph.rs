//! Live run graphs: the outline of unstarted work merged with live task nodes.

use bcode_workflow_models::{
    Body, ClusterKind, Expr, JoinPolicy, MapStep, NodeStatus, PlanEdit, PlanOp, RunGraph, RunId,
    SignalKey, Step, StepKind, Workflow,
};
use serde_json::{Value, json};

use super::kinds::World;
use super::support::{Backend, START, Store, engine, plugin, submission, task_by_step};
use crate::{Engine, ManualClock};

fn map(key: &str, over: &str) -> Step {
    Step::new(
        key.into(),
        StepKind::Map(MapStep {
            over: Expr::new(over),
            body: Body::Step(Box::new(
                plugin("w", "echo", Value::Null).with_input("item"),
            )),
            join: JoinPolicy::AllSettled,
            concurrency: None,
        }),
    )
}

/// `plan` parks until signalled with a list, then `work` maps over it.
fn gated_fan_out() -> Workflow {
    Workflow::new(
        "gated",
        vec![
            plugin("plan", "park", json!({ "key": "plan" })),
            map("work", "steps.plan.output").with_needs(["plan"]),
        ],
    )
}

fn statuses(graph: &RunGraph) -> Vec<(&str, NodeStatus)> {
    graph
        .nodes
        .iter()
        .map(|node| (node.step_key.as_str(), node.status))
        .collect()
}

fn members(graph: &RunGraph, cluster: &str) -> Vec<String> {
    graph
        .clusters
        .iter()
        .find(|candidate| candidate.key.as_str() == cluster)
        .map(|cluster| cluster.members.iter().map(ToString::to_string).collect())
        .unwrap_or_default()
}

async fn graph(engine: &Engine, run: &RunId) -> RunGraph {
    engine.inspect(run).await.expect("inspect").graph
}

async fn a_live_graph_starts_from_the_whole_outline(backend: Backend) {
    let store = Store::new(backend).await;
    let clock = ManualClock::new(START);
    let world = World::default();
    let engine = engine(&store, "a", &clock, &world);
    let run = engine
        .submit(submission(gated_fan_out(), Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    let mut live = engine.watch(&run, 0);

    // Admitted, nothing started: the definition's outline.
    let admitted = graph(&engine, &run).await;
    assert_eq!(
        statuses(&admitted),
        [
            ("plan", NodeStatus::Planned),
            ("work", NodeStatus::Planned),
            ("work/w", NodeStatus::Planned),
        ]
    );
    assert_eq!(members(&admitted, "work"), ["work/w"]);
    live.catch_up().await.expect("catch up");
    assert_eq!(live.graph().nodes, admitted.nodes);

    // `plan` is parked: it is live, and the map's body still stands in for its elements.
    engine.run_until_idle().await.expect("park");
    let parked = graph(&engine, &run).await;
    assert_eq!(
        statuses(&parked),
        [
            ("plan", NodeStatus::Sleeping),
            ("work", NodeStatus::Planned),
            ("work/w", NodeStatus::Planned),
        ]
    );
    let cluster = &parked.clusters[0];
    assert_eq!(cluster.kind, ClusterKind::Map);
    assert_eq!(cluster.summary[&NodeStatus::Planned], 1);
    live.catch_up().await.expect("catch up");
    assert_eq!(live.graph(), parked);

    // The elements replace the outlined body.
    let plan = task_by_step(&engine, &run, "plan").await;
    engine
        .signal(
            &run,
            plan.id,
            SignalKey::new("test.go", "plan"),
            json!([1, 2]),
        )
        .await
        .expect("signal");
    engine.run_until_idle().await.expect("finish");
    let done = graph(&engine, &run).await;
    assert_eq!(
        statuses(&done),
        [
            ("plan", NodeStatus::Completed),
            ("work", NodeStatus::Completed),
            ("work[0]", NodeStatus::Completed),
            ("work[1]", NodeStatus::Completed),
        ]
    );
    assert_eq!(members(&done, "work"), ["work[0]", "work[1]"]);
    assert!(
        done.edges
            .iter()
            .all(|edge| edge.from.as_str() != "work/w" && edge.to.as_str() != "work/w")
    );
    assert_eq!(done.clusters[0].summary[&NodeStatus::Completed], 2);
    live.catch_up().await.expect("catch up");
    assert_eq!(live.graph(), done);
}

async fn an_outlined_body_that_never_ran_is_skipped(backend: Backend) {
    let store = Store::new(backend).await;
    let clock = ManualClock::new(START);
    let world = World::default();
    let engine = engine(&store, "a", &clock, &world);
    let workflow = Workflow::new("empty", vec![map("work", "[]")]);
    let run = engine
        .submit(submission(workflow, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("run");
    assert_eq!(
        statuses(&graph(&engine, &run).await),
        [
            ("work", NodeStatus::Completed),
            ("work/w", NodeStatus::Skipped),
        ]
    );
}

async fn steps_a_block_ended_before_are_skipped(backend: Backend) {
    let store = Store::new(backend).await;
    let clock = ManualClock::new(START);
    let world = World::default();
    let engine = engine(&store, "a", &clock, &world);
    let failing = Workflow::new(
        "fails-early",
        vec![
            plugin("first", "fail", Value::Null),
            plugin("second", "echo", Value::Null).with_needs(["first"]),
            map("fan", "[1]").with_needs(["second"]),
        ],
    );
    let run = engine
        .submit(submission(failing, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("run");
    assert_eq!(
        statuses(&graph(&engine, &run).await),
        [
            ("first", NodeStatus::Failed),
            ("second", NodeStatus::Skipped),
            ("fan", NodeStatus::Skipped),
            ("fan/w", NodeStatus::Skipped),
        ]
    );

    let gated = engine
        .submit(submission(gated_fan_out(), Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("run");
    engine
        .abort_run(&gated, Some("stop".into()))
        .await
        .expect("abort");
    engine.run_until_idle().await.expect("run");
    assert_eq!(
        statuses(&graph(&engine, &gated).await),
        [
            ("plan", NodeStatus::Aborted),
            ("work", NodeStatus::Skipped),
            ("work/w", NodeStatus::Skipped),
        ]
    );
}

async fn plan_edits_reshape_the_outline(backend: Backend) {
    let store = Store::new(backend).await;
    let clock = ManualClock::new(START);
    let world = World::default();
    let engine = engine(&store, "a", &clock, &world);
    let workflow = Workflow::new(
        "edited",
        vec![
            plugin("a", "park", json!({ "key": "a" })),
            plugin("b", "echo", json!({ "value": "b" })).with_needs(["a"]),
        ],
    );
    let run = engine
        .submit(submission(workflow, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("park");
    engine
        .edit_plan(
            &run,
            PlanEdit {
                target: None,
                ops: vec![
                    PlanOp::RemoveStep { key: "b".into() },
                    PlanOp::AddStep {
                        step: Box::new(map("fan", "[1]").with_needs(["a"])),
                    },
                ],
            },
        )
        .await
        .expect("edit");
    let mut live = engine.watch(&run, 0);
    live.catch_up().await.expect("catch up");
    let edited = graph(&engine, &run).await;
    assert_eq!(
        statuses(&edited),
        [
            ("a", NodeStatus::Sleeping),
            ("fan", NodeStatus::Planned),
            ("fan/w", NodeStatus::Planned),
        ],
        "the removed step is gone although the definition has it"
    );
    assert!(
        edited
            .edges
            .iter()
            .any(|edge| edge.from.as_str() == "a" && edge.to.as_str() == "fan")
    );
    assert_eq!(live.graph(), edited);
}

both_backends!(
    a_live_graph_starts_from_the_whole_outline,
    an_outlined_body_that_never_ran_is_skipped,
    steps_a_block_ended_before_are_skipped,
    plan_edits_reshape_the_outline,
);
