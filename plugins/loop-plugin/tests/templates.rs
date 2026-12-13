//! The `loop` and `goal` templates validate, and run end to end on the engine with the
//! plugin's `loop.judge` step behind the step contract and stand-in agents.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bcode_loop_plugin::LoopPlugin;
use bcode_plugin_sdk::{
    ConcurrentRustPlugin, NativeServiceContext, PluginConfigContext, ServiceBridge,
    ServiceCancellation, ServiceEventEmitter, ServiceRequest, TransientProgressLimits,
};
use bcode_workflow::catalog::{DiscoveryRequest, discover};
use bcode_workflow::models::contract::{STEP_INTERFACE_ID, TEMPLATE_INTERFACE_ID};
use bcode_workflow::models::{Catalog, Readiness, Severity, Submission, TaskOutcome};
use bcode_workflow::plugin::{ContributionOptions, PluginCall, PluginCallError, PluginServices};
use bcode_workflow::steps::AGENT_KIND;
use bcode_workflow::{
    CelEvaluator, Engine, EngineConfig, MemoryStorage, PhaseResult, TaskKind, TaskRegistry,
    TaskRuntime, TriggerKinds, WorkflowContributions, collect_contributions,
};
use serde_json::{Value, json};

const PLUGIN_ID: &str = "bcode.loop";

/// The loop plugin behind the plugin service boundary.
#[derive(Debug)]
struct Services;

#[async_trait]
impl PluginServices for Services {
    fn providers(&self, interface_id: &str) -> Vec<String> {
        if [STEP_INTERFACE_ID, TEMPLATE_INTERFACE_ID].contains(&interface_id) {
            vec![PLUGIN_ID.to_owned()]
        } else {
            Vec::new()
        }
    }

    async fn call(&self, call: PluginCall) -> Result<Value, PluginCallError> {
        let response = LoopPlugin.invoke_service_concurrent(NativeServiceContext {
            plugin_id: PLUGIN_ID.into(),
            request: ServiceRequest {
                interface_id: call.interface_id,
                operation: call.operation,
                payload: serde_json::to_vec(&call.payload).expect("encode"),
            },
            config: PluginConfigContext::default(),
            events: ServiceEventEmitter::default(),
            cancellation: ServiceCancellation::default(),
            bridge: ServiceBridge::default(),
            transient_progress_limits: TransientProgressLimits::default(),
        });
        match response.error {
            Some(error) => Err(PluginCallError::Service {
                code: error.code,
                message: error.message,
            }),
            None => response
                .payload_json()
                .map_err(|error| PluginCallError::Transport(error.to_string())),
        }
    }
}

/// Stand-in agents. Text agents report their step; schema agents answer by step: a plan, an
/// evaluation that finds the work done from iteration `done_at` on, and a verification.
struct Agent {
    done_at: u64,
    prompts: Mutex<Vec<Value>>,
}

#[async_trait]
impl TaskKind for Agent {
    fn name(&self) -> &'static str {
        AGENT_KIND
    }

    async fn run_phase(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        let task = runtime.input().clone();
        let input = task["input"].clone();
        self.prompts.lock().unwrap().push(input.clone());
        let key = runtime
            .record()
            .step_key
            .as_ref()
            .map(|key| key.as_str().to_owned())
            .unwrap_or_default();
        let output = if task["step"]["response"]["type"] != json!("schema") {
            json!({ "text": format!("worked on {key}"), "session_id": "s", "turn_id": "t" })
        } else if key == "plan" {
            json!({
                "outcome": "ready",
                "clarification": "",
                "implementation_prompt": "Implement it.",
                "stop_condition": "It is implemented.",
                "checkpoints": [{ "title": "first", "done_when": "it exists" }],
            })
        } else if key == "verify" {
            json!({ "verified": true, "evidence": ["checked"], "gaps": [] })
        } else {
            let done = input["iteration"].as_u64().unwrap_or(0) >= self.done_at;
            let mut verdict = json!({
                "condition_met": done,
                "evidence": if done { json!(["tests pass"]) } else { json!([]) },
                "summary": if done { "done" } else { "not yet" },
                "feedback": {
                    "attempted_action": "work",
                    "made_progress": true,
                    "next_action": "more work",
                },
            });
            if input.get("checkpoints").is_some() {
                verdict["checkpoints"] = json!([{ "title": "first", "done": done }]);
            }
            verdict
        };
        runtime.complete(output).await
    }
}

async fn contributions() -> WorkflowContributions {
    let services: Arc<dyn PluginServices> = Arc::new(Services);
    collect_contributions(
        &services,
        &[],
        TaskRegistry::with_builtins(),
        TriggerKinds::with_builtins(),
        ContributionOptions::default(),
    )
    .await
}

fn catalog(contributions: &WorkflowContributions) -> Catalog {
    discover(
        &DiscoveryRequest {
            templates: contributions.templates.clone(),
            ..DiscoveryRequest::default()
        },
        &CelEvaluator::default(),
    )
}

async fn run(name: &str, params: Value, done_at: u64) -> (Value, Arc<Agent>) {
    let contributions = contributions().await;
    let catalog = catalog(&contributions);
    let definition = catalog
        .runnable(name)
        .and_then(|entry| entry.definition.clone())
        .expect("a runnable template");
    let agent = Arc::new(Agent {
        done_at,
        prompts: Mutex::new(Vec::new()),
    });
    let mut registry = contributions.registry;
    registry.register(agent.clone());
    let engine = Engine::builder(Arc::new(MemoryStorage::new()), EngineConfig::new("loop"))
        .registry(registry)
        .build();
    let mut submission = Submission::new(definition, Value::Null);
    submission.params = params;
    let run = engine.submit(submission).await.expect("submit").run;
    engine.run_until_idle().await.expect("run");
    let root = engine
        .reader()
        .task(&run.id, run.root_task)
        .await
        .expect("read")
        .expect("root");
    let Some(TaskOutcome::Completed { result }) = root.terminal_outcome() else {
        panic!("{name} did not complete: {:?}", root.state);
    };
    (result.clone(), agent)
}

#[tokio::test]
async fn the_templates_are_cataloged_and_valid() {
    let contributions = contributions().await;
    assert!(
        contributions.diagnostics.is_empty(),
        "{:?}",
        contributions.diagnostics
    );
    assert!(contributions.registry.get("loop.judge").is_some());
    let catalog = catalog(&contributions);
    for name in ["loop", "goal"] {
        let entry = catalog.runnable(name).expect("the template");
        assert_eq!(entry.readiness, Readiness::Ready, "{:?}", entry.diagnostics);
        let problems: Vec<_> = entry
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.severity != Severity::Info)
            .collect();
        assert!(problems.is_empty(), "{name}: {problems:?}");
    }
}

#[tokio::test]
async fn a_loop_iterates_until_the_judge_accepts_completion() {
    let (output, agent) = run(
        "loop",
        json!({ "prompt": "Fix it.", "stop_condition": "Tests pass." }),
        2,
    )
    .await;
    assert_eq!(output["outcome"], json!("complete"));
    assert_eq!(output["iterations"], json!(3));
    assert_eq!(output["evidence"], json!(["tests pass"]));
    let prompts = agent.prompts.lock().unwrap();
    let second_work = prompts
        .iter()
        .find(|input| input["task"].is_string() && input["iteration"] == json!(1))
        .expect("the second working turn");
    assert_eq!(second_work["feedback"]["next_action"], json!("more work"));
}

#[tokio::test]
async fn a_loop_stops_at_its_allowance() {
    let (output, _) = run(
        "loop",
        json!({ "prompt": "Fix it.", "stop_condition": "Tests pass.", "max_iterations": 2 }),
        10,
    )
    .await;
    assert_eq!(output["outcome"], json!("exhausted"));
    assert_eq!(output["iterations"], json!(2));
}

#[tokio::test]
async fn a_goal_plans_iterates_over_checkpoints_and_verifies() {
    let (output, agent) = run("goal", json!({ "objective": "Build the thing." }), 1).await;
    assert_eq!(output["status"], json!("achieved"), "{output}");
    assert_eq!(output["iterations"], json!(2));
    assert_eq!(output["checkpoints"][0]["done"], json!(true));
    let prompts = agent.prompts.lock().unwrap();
    let implement = prompts
        .iter()
        .find(|input| input["implementation_prompt"].is_string() && input.get("report").is_none())
        .expect("an implementing turn");
    assert_eq!(implement["objective"], json!("Build the thing."));
    assert_eq!(implement["checkpoints"][0]["title"], json!("first"));
}
