//! Definition validation and schema checks at the engine's boundaries: admission, step
//! completion, signal delivery and plan edits.

use bcode_workflow_models::{
    FailureClass, PlanEdit, PlanOp, RunStatus, Schema, SignalDelivery, SignalKey, Step, StepKind,
    Submission, TaskOutcome, TimeoutBehavior, WaitStep, Workflow,
};
use serde_json::{Value, json};

use super::kinds::World;
use super::support::{
    Backend, START, Store, engine, plugin, result_of, status_of, submission, task_by_step,
};
use crate::{EngineError, ManualClock};

fn setup() -> (ManualClock, World) {
    (ManualClock::new(START), World::default())
}

fn codes(error: EngineError) -> Vec<String> {
    match error {
        EngineError::Validation(diagnostics) => diagnostics
            .into_iter()
            .map(|diagnostic| diagnostic.code)
            .collect(),
        other => panic!("expected a validation failure, got {other:?}"),
    }
}

async fn admission_refuses_invalid_definitions_and_inputs(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let broken = Workflow::new(
        "broken",
        vec![plugin("a", "echo", Value::Null).with_needs(["missing"])],
    );
    let refused = engine
        .submit(submission(broken, Value::Null))
        .await
        .expect_err("invalid definition");
    assert_eq!(codes(refused), ["unknown_need"]);

    let mut typed = Workflow::new(
        "typed",
        vec![plugin("a", "echo", Value::Null).with_input("input.n")],
    )
    .with_output_from("steps.a.output");
    typed.input = Some(Schema(json!({
        "type": "object",
        "required": ["n"],
        "properties": {"n": {"type": "integer"}}
    })));
    typed.params = Some(Schema(json!({"type": "object", "required": ["mode"]})));
    let refused = engine
        .submit(submission(typed.clone(), json!({"n": "seven"})))
        .await
        .expect_err("invalid input");
    assert_eq!(codes(refused), ["invalid_input", "invalid_params"]);
    let run = engine
        .submit(submission(typed, json!({"n": 7})).with_params(json!({"mode": "fast"})))
        .await
        .expect("valid input")
        .run
        .id;
    engine.run_until_idle().await.expect("run");
    assert_eq!(result_of(&engine, &run).await, json!(7));
}

async fn outputs_must_match_declared_schemas(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let mut step = plugin("count", "echo", json!({ "value": "many" }));
    step.output = Some(Schema(json!({"type": "integer"})));
    let workflow = Workflow::new("outputs", vec![step]);
    let run = engine
        .submit(submission(workflow, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("run");
    match task_by_step(&engine, &run, "count")
        .await
        .terminal_outcome()
    {
        Some(TaskOutcome::Failed { error }) => {
            assert_eq!(error.code, "output_schema_violation");
            assert_eq!(error.class, FailureClass::Terminal);
        }
        other => panic!("a mismatched output fails the step: {other:?}"),
    }
    assert_eq!(status_of(&engine, &run).await, RunStatus::Failed);

    let mut run_output =
        Workflow::new("run-output", vec![plugin("a", "echo", json!({"value": 1}))])
            .with_output_from("steps.a.output");
    run_output.output = Some(Schema(json!({"type": "string"})));
    let run = engine
        .submit(submission(run_output, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("run");
    assert_eq!(status_of(&engine, &run).await, RunStatus::Failed);
}

async fn signal_values_must_match_the_wait_schema(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let workflow = Workflow::new(
        "approve",
        vec![Step::new(
            "gate".into(),
            StepKind::Wait(WaitStep {
                signal: "approval".into(),
                signal_key: None,
                schema: Some(Schema(json!({
                    "type": "object",
                    "required": ["approved"],
                    "properties": {"approved": {"type": "boolean"}}
                }))),
                prompt: None,
                on_timeout: TimeoutBehavior::Fail,
            }),
        )],
    )
    .with_output_from("steps.gate.output.approved");
    let run = engine
        .submit(submission(workflow, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("park");
    let key = SignalKey::new("approval", "gate");
    let rejected = engine
        .signal_step(&run, "gate", key.clone(), json!({"approved": "yes"}))
        .await
        .expect_err("rejected");
    assert_eq!(codes(rejected), ["invalid_signal_value"]);
    assert_eq!(
        engine
            .signal_step(&run, "gate", key, json!({"approved": true}))
            .await
            .expect("delivered"),
        SignalDelivery::Delivered
    );
    engine.run_until_idle().await.expect("wake");
    assert_eq!(result_of(&engine, &run).await, json!(true));
}

async fn plan_edits_are_validated(backend: Backend) {
    let store = Store::new(backend).await;
    let (clock, world) = setup();
    let engine = engine(&store, "a", &clock, &world);
    let workflow = Workflow::new(
        "editable",
        vec![
            plugin("hold", "park", Value::Null),
            plugin("after", "echo", Value::Null).with_needs(["hold"]),
        ],
    );
    let run = engine
        .submit(Submission::new(workflow, Value::Null))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("park");
    let invalid = engine
        .edit_plan(
            &run,
            PlanEdit {
                target: None,
                ops: vec![PlanOp::AddStep {
                    step: Box::new(
                        plugin("extra", "echo", Value::Null).with_input("steps.after.output"),
                    ),
                }],
            },
        )
        .await
        .expect_err("reads a step it does not need");
    assert_eq!(codes(invalid), ["step_not_needed"]);
    engine
        .edit_plan(
            &run,
            PlanEdit {
                target: None,
                ops: vec![PlanOp::AddStep {
                    step: Box::new(
                        plugin("extra", "echo", Value::Null)
                            .with_needs(["after"])
                            .with_input("steps.after.output"),
                    ),
                }],
            },
        )
        .await
        .expect("valid edit");
}

both_backends!(
    admission_refuses_invalid_definitions_and_inputs,
    outputs_must_match_declared_schemas,
    signal_values_must_match_the_wait_schema,
    plan_edits_are_validated,
);
