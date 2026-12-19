//! The JavaScript example in `examples/workflows/scripts` is discovered and runs end to end.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use bcode_workflow::catalog::{DiscoveryRequest, discover};
use bcode_workflow::models::{
    ClusterKind, DiscoveryRoot, Readiness, RootKind, Submission, TaskOutcome, Timestamp,
};
use bcode_workflow::script::ScriptRuntimes;
use bcode_workflow::script::conformance::{registry, test_limits};
use bcode_workflow::steps::AGENT_KIND;
use bcode_workflow::{
    CelEvaluator, Engine, EngineConfig, ManualClock, MemoryStorage, PhaseResult, TaskKind,
    TaskRuntime,
};
use serde_json::json;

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

#[tokio::test]
async fn the_review_example_fans_out_and_reports() {
    let mut runtimes = ScriptRuntimes::new();
    runtimes.register(bcode_workflow_js_plugin::runtime());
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
    let entry = catalog.runnable("review").expect("the review example");
    assert_eq!(
        entry.readiness,
        Readiness::Ready,
        "{:#?}",
        entry.diagnostics
    );
    assert_eq!(
        entry.outline.as_ref().expect("an outline").clusters[0].kind,
        ClusterKind::Script
    );

    let mut kinds = registry(bcode_workflow_js_plugin::runtime(), test_limits());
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
            json!({ "files": ["src/a.rs", "src/b.rs"] }),
        ))
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("run");
    let inspection = engine.inspect(&run).await.expect("inspect");
    let script = inspection
        .tasks
        .iter()
        .find(|task| task.kind == "bcode.script")
        .expect("the script task");
    let Some(TaskOutcome::Completed { result }) = script.terminal_outcome() else {
        panic!("the review did not complete: {:?}", script.state);
    };
    assert_eq!(
        result["input"]["reviews"][1]["result"]["input"]["file"],
        json!("src/b.rs")
    );
    assert_eq!(
        result["input"]["risks"]["input"]["files"][0],
        json!("src/a.rs")
    );
    assert!(
        inspection
            .graph
            .clusters
            .iter()
            .any(|cluster| cluster.kind == ClusterKind::Map && cluster.members.len() == 2)
    );
}
