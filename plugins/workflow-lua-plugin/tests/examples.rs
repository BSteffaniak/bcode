//! The Lua example in `examples/workflows/scripts` is discovered and runs end to end.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use bcode_workflow::catalog::{DiscoveryRequest, discover};
use bcode_workflow::models::{
    DiscoveryRoot, Readiness, RootKind, SignalKey, Submission, TaskOutcome, TaskState, Timestamp,
};
use bcode_workflow::script::ScriptRuntimes;
use bcode_workflow::script::conformance::{registry, test_limits};
use bcode_workflow::steps::AGENT_KIND;
use bcode_workflow::{
    CelEvaluator, Engine, EngineConfig, ManualClock, MemoryStorage, PhaseResult, TaskKind,
    TaskRuntime,
};
use serde_json::{Value, json};

fn scripts() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/workflows/scripts")
}

/// An agent that answers with its prompt and input.
struct Agent;

#[async_trait]
impl TaskKind for Agent {
    fn name(&self) -> &'static str {
        AGENT_KIND
    }

    async fn run_phase(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        let input = runtime.input().clone();
        runtime
            .complete(json!({ "prompt": input["step"]["prompt"], "input": input["input"] }))
            .await
    }
}

async fn script_state(engine: &Engine, run: &bcode_workflow::models::RunId) -> TaskState {
    engine
        .reader()
        .tasks(run)
        .await
        .expect("tasks")
        .into_iter()
        .find(|task| task.kind == "bcode.script")
        .expect("the script task")
        .state
}

async fn approve(engine: &Engine, run: &bcode_workflow::models::RunId, round: u32, value: Value) {
    let key = format!("approve-{round}");
    engine
        .signal_step(
            run,
            &format!("main/{key}"),
            SignalKey::new("approval", key),
            value,
        )
        .await
        .expect("signal");
    engine.run_until_idle().await.expect("run");
}

#[tokio::test]
async fn the_approval_loop_revises_until_approved() {
    let mut runtimes = ScriptRuntimes::new();
    runtimes.register(bcode_workflow_lua_plugin::runtime());
    let catalog = discover(
        &DiscoveryRequest {
            roots: vec![DiscoveryRoot {
                path: scripts().to_string_lossy().into_owned(),
                kind: RootKind::Repository,
                tier: 0,
            }],
            scripts: runtimes,
            script_limits: test_limits(),
            ..DiscoveryRequest::default()
        },
        &CelEvaluator::default(),
    );
    let entry = catalog
        .runnable("approval-loop")
        .expect("the approval loop example");
    assert_eq!(
        entry.readiness,
        Readiness::Ready,
        "{:#?}",
        entry.diagnostics
    );

    let mut kinds = registry(bcode_workflow_lua_plugin::runtime(), test_limits());
    kinds.register(Arc::new(Agent));
    let engine = Engine::builder(
        Arc::new(MemoryStorage::new()),
        EngineConfig::new("examples"),
    )
    .clock(Arc::new(ManualClock::new(Timestamp(1_000))))
    .registry(kinds)
    .build();
    let run = engine
        .submit(Submission::new(
            entry.workflow().expect("a definition"),
            json!({ "request": "add a retry" }),
        ))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("run");
    assert!(matches!(
        script_state(&engine, &run).await,
        TaskState::Waiting { .. }
    ));

    approve(
        &engine,
        &run,
        1,
        json!({ "approved": false, "note": "cover the timeout" }),
    )
    .await;
    assert!(matches!(
        script_state(&engine, &run).await,
        TaskState::Waiting { .. }
    ));
    approve(&engine, &run, 2, json!({ "approved": true })).await;

    let TaskState::Terminal {
        outcome: TaskOutcome::Completed { result },
    } = script_state(&engine, &run).await
    else {
        panic!("the loop did not complete");
    };
    assert_eq!(result["approved"], json!(true));
    assert_eq!(result["rounds"], json!(2));
    assert_eq!(
        result["draft"]["input"]["feedback"],
        json!("cover the timeout")
    );
}
