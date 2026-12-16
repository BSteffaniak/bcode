//! Work added to a running task from outside its phases: spawned child tasks and child runs.

use bcode_workflow_models::{
    AdmissionLimits, AdmissionPolicy, Body, Expr, JoinPolicy, MapStep, RunStatus, SignalKey,
    Submission, TaskOutcome, Workflow,
};
use serde_json::{Value, json};

use super::kinds::World;
use super::support::{Backend, START, Store, engine, plugin, result_of, status_of, task_by_step};
use crate::{EngineError, ManualClock, SpawnedTask, SpawnedWork};

fn setup() -> (ManualClock, World) {
    (ManualClock::new(START), World::default())
}

fn holding() -> Workflow {
    Workflow::new("holding", vec![plugin("hold", "park", Value::Null)])
        .with_output_from("steps.hold.output")
}

fn fan_out(key: &str, items: Vec<Value>) -> SpawnedTask {
    SpawnedTask {
        key: key.into(),
        work: SpawnedWork::Map {
            map: MapStep {
                over: Expr::from("[]"),
                body: Body::Step(Box::new(
                    plugin("double", "echo", Value::Null).with_input("item * 2"),
                )),
                join: JoinPolicy::AllSettled,
                concurrency: None,
            },
            items,
            input: Value::Null,
        },
        output: None,
        timeout_ms: None,
        retry: None,
    }
}

async fn spawned_tasks_run_under_their_parent_and_hold_its_end(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let run = engine
        .submit(Submission::new(holding(), Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("park");
    let hold = task_by_step(&engine, &run, "hold").await;

    let spawned = engine
        .spawn_tasks(
            &run,
            hold.id,
            vec![fan_out("fan", vec![json!(1), json!(2)])],
            JoinPolicy::AllSettled,
        )
        .await
        .expect("spawn");
    assert_eq!(spawned.len(), 1);
    assert_eq!(spawned[0].step_key, "hold/fan");

    let duplicate = engine
        .spawn_tasks(
            &run,
            hold.id,
            vec![fan_out("fan", vec![json!(3)])],
            JoinPolicy::AllSettled,
        )
        .await
        .expect_err("the key is taken");
    assert!(
        matches!(duplicate, EngineError::Invalid(_)),
        "{duplicate:?}"
    );
    let invalid = engine
        .spawn_tasks(
            &run,
            hold.id,
            vec![fan_out("a/b", vec![])],
            JoinPolicy::AllSettled,
        )
        .await
        .expect_err("keys may not nest");
    assert!(matches!(invalid, EngineError::Invalid(_)), "{invalid:?}");

    engine.run_until_idle().await.expect("children run");
    let fan = task_by_step(&engine, &run, "hold/fan").await;
    assert_eq!(fan.owner, Some(hold.id));
    match fan.terminal_outcome() {
        Some(TaskOutcome::Completed { result }) => {
            assert_eq!(
                result,
                &json!([
                    {"result": 2, "status": "completed"},
                    {"result": 4, "status": "completed"}
                ]),
                "{result}"
            );
        }
        other => panic!("the fan-out did not complete: {other:?}"),
    }

    engine
        .signal(
            &run,
            hold.id,
            SignalKey::new("test.go", "go"),
            json!("done"),
        )
        .await
        .expect("signal");
    engine.run_until_idle().await.expect("finish");
    assert_eq!(result_of(&engine, &run).await, json!("done"));

    let ended = engine
        .spawn_tasks(
            &run,
            hold.id,
            vec![fan_out("late", vec![json!(1)])],
            JoinPolicy::AllSettled,
        )
        .await
        .expect_err("the parent ended");
    assert!(matches!(ended, EngineError::Refused(_)), "{ended:?}");
}

async fn aborting_the_parent_aborts_spawned_tasks(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let run = engine
        .submit(Submission::new(holding(), Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("park");
    let hold = task_by_step(&engine, &run, "hold").await;
    let child = SpawnedTask {
        key: "inner".into(),
        work: SpawnedWork::Map {
            map: MapStep {
                over: Expr::from("[]"),
                body: Body::Step(Box::new(plugin("wait", "park", Value::Null))),
                join: JoinPolicy::AllSettled,
                concurrency: None,
            },
            items: vec![json!(1)],
            input: Value::Null,
        },
        output: None,
        timeout_ms: None,
        retry: None,
    };
    engine
        .spawn_tasks(&run, hold.id, vec![child], JoinPolicy::AllSettled)
        .await
        .expect("spawn");
    engine.run_until_idle().await.expect("children park");
    engine
        .abort_task(&run, hold.id, Some("stop".into()))
        .await
        .expect("abort");
    engine.run_until_idle().await.expect("abort settles");
    let inner = task_by_step(&engine, &run, "hold/inner").await;
    assert!(
        matches!(inner.terminal_outcome(), Some(TaskOutcome::Aborted { .. })),
        "{inner:?}"
    );
    // An aborted step fails the block that ran it.
    assert_eq!(status_of(&engine, &run).await, RunStatus::Failed);
}

async fn child_runs_inherit_the_parents_limits(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let policy = AdmissionPolicy {
        limits: AdmissionLimits {
            max_depth: Some(1),
            ..AdmissionLimits::default()
        },
        ..AdmissionPolicy::default()
    };
    let run = engine
        .submit(Submission::new(holding(), Value::Null).with_policy(policy))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("park");
    let hold = task_by_step(&engine, &run, "hold").await;
    let echo = Workflow::new(
        "echo",
        vec![plugin("say", "echo", Value::Null).with_input("input")],
    )
    .with_output_from("steps.say.output");

    let child = engine
        .submit_child(
            &run,
            hold.id,
            Submission::new(echo.clone(), json!("hi")).with_idempotency_key("child-1"),
        )
        .await
        .expect("a child run");
    assert!(child.created);
    assert_eq!(child.run.depth, 1);
    assert_eq!(child.run.root_run, run);
    assert_eq!(
        child.run.parent.as_ref().map(|parent| parent.task_id),
        Some(hold.id)
    );
    assert_eq!(child.run.policy.limits.max_depth, Some(1));
    let again = engine
        .submit_child(
            &run,
            hold.id,
            Submission::new(echo.clone(), json!("hi")).with_idempotency_key("child-1"),
        )
        .await
        .expect("the same child");
    assert!(!again.created);
    assert_eq!(again.run.id, child.run.id);
    engine.run_until_idle().await.expect("child runs");
    assert_eq!(result_of(&engine, &child.run.id).await, json!("hi"));

    let child_hold = engine
        .submit_child(&run, hold.id, Submission::new(holding(), Value::Null))
        .await
        .expect("a holding child")
        .run
        .id;
    engine.run_until_idle().await.expect("park");
    let nested_parent = task_by_step(&engine, &child_hold, "hold").await;
    let refused = engine
        .submit_child(
            &child_hold,
            nested_parent.id,
            Submission::new(echo, json!(1)),
        )
        .await
        .expect_err("depth 2 exceeds the limit");
    assert!(
        matches!(&refused, EngineError::Refused(refusal) if refusal.to_string().contains("depth")),
        "{refused:?}"
    );
}

async fn the_launch_context_is_stored_and_inherited_by_child_runs(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let launch = json!({ "version": 1, "execution_recipe": { "model": "m" } });
    let mut submission = Submission::new(holding(), Value::Null);
    submission.launch_context = Some(launch.clone());
    let run = engine.submit(submission).await.expect("submit").run;
    assert_eq!(run.launch_context.as_ref(), Some(&launch));
    engine.run_until_idle().await.expect("park");
    let stored = engine
        .reader()
        .run(&run.id)
        .await
        .expect("read")
        .expect("the run");
    assert_eq!(stored.launch_context.as_ref(), Some(&launch));
    let hold = task_by_step(&engine, &run.id, "hold").await;
    let echo = Workflow::new(
        "echo",
        vec![plugin("say", "echo", Value::Null).with_input("input")],
    );
    let child = engine
        .submit_child(&run.id, hold.id, Submission::new(echo, json!("hi")))
        .await
        .expect("a child run");
    assert_eq!(child.run.launch_context.as_ref(), Some(&launch));
}

both_backends!(
    spawned_tasks_run_under_their_parent_and_hold_its_end,
    aborting_the_parent_aborts_spawned_tasks,
    child_runs_inherit_the_parents_limits,
    the_launch_context_is_stored_and_inherited_by_child_runs,
);
