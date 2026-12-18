//! The `loop` and `goal` templates validate, and run end to end on the engine with the
//! plugin's `loop.judge` step behind the step contract and stand-in agents.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bcode_loop_plugin::LoopPlugin;
use bcode_loop_plugin::continuation::{CLARIFICATION_SIGNAL, answer_value, continuation};
use bcode_plugin_sdk::{
    ConcurrentRustPlugin, NativeServiceContext, PluginConfigContext, ServiceBridge,
    ServiceCancellation, ServiceEventEmitter, ServiceRequest, TransientProgressLimits,
};
use bcode_workflow::catalog::{DiscoveryRequest, discover};
use bcode_workflow::models::contract::{TEMPLATE_INTERFACE_ID, step};
use bcode_workflow::models::{
    Catalog, Readiness, RunId, RunStatus, Severity, SignalDelivery, SignalKey, Submission, TaskId,
    TaskOutcome, TaskRecord, TaskState,
};
use bcode_workflow::plugin::{ContributionOptions, PluginCall, PluginCallError, PluginServices};
use bcode_workflow::steps::{AGENT_KIND, WAIT_KIND};
use bcode_workflow::{
    CelEvaluator, Engine, EngineConfig, MemoryStorage, PhaseResult, SqliteStorage, Storage,
    TaskKind, TaskRegistry, TaskRuntime, TriggerKinds, WorkflowContributions,
    collect_contributions,
};
use bcode_workflow_plugin_models::StartRunRequest;
use bcode_workflow_plugin_models::ui::{RunSnapshot, RunSummary, TaskDetail};
use serde_json::{Value, json};

const PLUGIN_ID: &str = "bcode.loop";

/// The loop plugin behind the plugin service boundary.
#[derive(Debug)]
struct Services;

#[async_trait]
impl PluginServices for Services {
    fn providers(&self, interface_id: &str) -> Vec<String> {
        if [step::INTERFACE_ID_STR, TEMPLATE_INTERFACE_ID].contains(&interface_id) {
            vec![PLUGIN_ID.to_owned()]
        } else {
            Vec::new()
        }
    }

    async fn call(&self, call: PluginCall) -> Result<Value, PluginCallError> {
        let serve = |interface_id: String, operation: String, payload: Vec<u8>| {
            LoopPlugin.invoke_service_concurrent(NativeServiceContext {
                plugin_id: PLUGIN_ID.into(),
                request: ServiceRequest {
                    interface_id,
                    operation,
                    payload,
                },
                config: PluginConfigContext::default(),
                events: ServiceEventEmitter::default(),
                cancellation: ServiceCancellation::default(),
                bridge: ServiceBridge::default(),
                transient_progress_limits: TransientProgressLimits::default(),
            })
        };
        if call.interface_id == step::INTERFACE_ID_STR {
            return bcode_workflow::testing::bridge_contract_call(&call, |payload| {
                let response = serve(call.interface_id.clone(), call.operation.clone(), payload);
                match response.error {
                    None => Ok(response.payload),
                    Some(error) => Err(PluginCallError::Service {
                        code: error.code,
                        message: error.message,
                    }),
                }
            });
        }
        let response = serve(
            call.interface_id,
            call.operation,
            serde_json::to_vec(&call.payload).expect("encode"),
        );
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

/// Stand-in agents. Text agents report their step; schema agents answer by step: a plan (or,
/// with `ask` set and no answers yet or `keep_asking`, a question), an evaluation that finds the work done from
/// iteration `done_at` on, and a verification.
#[derive(Default)]
struct Agent {
    done_at: AtomicU64,
    ask: Option<&'static str>,
    /// Ask even after answers.
    keep_asking: bool,
    prompts: Mutex<Vec<Value>>,
}

impl Agent {
    fn done_at(done_at: u64) -> Self {
        Self {
            done_at: AtomicU64::new(done_at),
            ..Self::default()
        }
    }

    fn inputs(&self) -> Vec<Value> {
        self.prompts.lock().unwrap().clone()
    }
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
            .map(|key| key.as_str().rsplit('/').next().unwrap_or("").to_owned())
            .unwrap_or_default();
        let output = if task["step"]["response"]["type"] != json!("schema") {
            json!({ "text": format!("worked on {key}"), "session_id": "s", "turn_id": "t" })
        } else if key == "plan" {
            let answered = input["clarifications"]
                .as_array()
                .is_some_and(|answers| !answers.is_empty());
            match self.ask {
                Some(question) if !answered || self.keep_asking => json!({
                    "outcome": "clarification_required",
                    "clarification": question,
                    "implementation_prompt": "",
                    "stop_condition": "",
                    "checkpoints": [],
                }),
                _ => json!({
                    "outcome": "ready",
                    "clarification": "",
                    "implementation_prompt": "Implement it.",
                    "stop_condition": "It is implemented.",
                    "checkpoints": [{ "title": "first", "done_when": "it exists" }],
                }),
            }
        } else if key == "verify" {
            json!({ "verified": true, "evidence": ["checked"], "gaps": [] })
        } else {
            let done =
                input["iteration"].as_u64().unwrap_or(0) >= self.done_at.load(Ordering::SeqCst);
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

/// An engine over `storage` running the templates with `agent`, and the templates.
async fn engine(storage: Arc<dyn Storage>, agent: Arc<Agent>) -> (Engine, Catalog) {
    let contributions = contributions().await;
    let catalog = catalog(&contributions);
    let mut registry = contributions.registry;
    registry.register(agent);
    let engine = Engine::builder(storage, EngineConfig::new("loop"))
        .registry(registry)
        .build();
    (engine, catalog)
}

/// Start the template `name` with `params` and run until nothing more can happen.
async fn start(engine: &Engine, catalog: &Catalog, name: &str, params: Value) -> RunId {
    let definition = catalog
        .runnable(name)
        .and_then(|entry| entry.definition.clone())
        .expect("a runnable template");
    let mut submission = Submission::new(definition, Value::Null);
    submission.params = params;
    let run = engine.submit(submission).await.expect("submit").run.id;
    engine.run_until_idle().await.expect("run");
    run
}

/// The run's output once it completed.
async fn output(engine: &Engine, run: &RunId) -> Value {
    let record = engine.reader().run(run).await.expect("read").expect("run");
    let root = engine
        .reader()
        .task(run, record.root_task)
        .await
        .expect("read")
        .expect("root");
    let Some(TaskOutcome::Completed { result }) = root.terminal_outcome() else {
        panic!("{run} did not complete: {:?}", root.state);
    };
    result.clone()
}

async fn run(name: &str, params: Value, done_at: u64) -> (Value, Arc<Agent>) {
    let agent = Arc::new(Agent::done_at(done_at));
    let (engine, catalog) = engine(Arc::new(MemoryStorage::new()), agent.clone()).await;
    let run = start(&engine, &catalog, name, params).await;
    (output(&engine, &run).await, agent)
}

/// The run as the workflow service shows it, as far as continuing it needs.
async fn snapshot(engine: &Engine, run: &RunId) -> RunSnapshot {
    let inspection = engine.inspect(run).await.expect("inspect");
    let output = inspection
        .tasks
        .iter()
        .find(|task| task.id == inspection.run.root_task)
        .and_then(TaskRecord::terminal_outcome)
        .and_then(TaskOutcome::result)
        .cloned();
    let record = inspection.run;
    RunSnapshot {
        summary: RunSummary {
            run_id: record.id.clone(),
            definition: record.definition.clone(),
            status: record.status,
            created_at: record.created_at,
            ended_at: record.ended_at,
            open_gates: 0,
            failed_tasks: 0,
            blocked_on_person: 0,
            session: record.session.clone(),
            parent: None,
            working_directory: record.working_directory,
            pre_approved_tools: Vec::new(),
        },
        graph: inspection.graph,
        tree: inspection.tree,
        tasks: inspection.tasks.into_iter().map(TaskDetail::new).collect(),
        gates: Vec::new(),
        outputs: inspection.outputs,
        definition: None,
        input: Value::Null,
        output,
        error: None,
    }
}

/// Start the run `request` asks for, as the workflow service would.
async fn start_request(engine: &Engine, catalog: &Catalog, request: &StartRunRequest) -> RunId {
    assert_eq!(request.input, Value::Null);
    start(engine, catalog, &request.definition, request.params.clone()).await
}

/// The waiting task of the goal's `clarification` gate: its id, signal key and input.
async fn clarification_gate(engine: &Engine, run: &RunId) -> Option<(TaskId, SignalKey, Value)> {
    let inspection = engine.inspect(run).await.expect("inspect");
    inspection
        .tasks
        .into_iter()
        .find_map(|task| match &task.state {
            TaskState::Sleeping { signals, .. } if task.kind == WAIT_KIND => signals
                .iter()
                .find(|key| key.signal == CLARIFICATION_SIGNAL)
                .map(|key| (task.id, key.clone(), task.input.clone())),
            _ => None,
        })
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
    let prompts = agent.inputs();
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
    let prompts = agent.inputs();
    let implement = prompts
        .iter()
        .find(|input| input["implementation_prompt"].is_string() && input.get("report").is_none())
        .expect("an implementing turn");
    assert_eq!(implement["objective"], json!("Build the thing."));
    assert_eq!(implement["checkpoints"][0]["title"], json!("first"));
}

#[tokio::test]
async fn a_goal_waits_for_the_answer_to_its_question_across_a_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("workflows.db");
    let question = "Which database should the cache use?";
    let agent = Arc::new(Agent {
        ask: Some(question),
        ..Agent::done_at(0)
    });
    let run = {
        let storage = Arc::new(SqliteStorage::open(&path).await.expect("open"));
        let (engine, catalog) = engine(storage, agent.clone()).await;
        let run = start(
            &engine,
            &catalog,
            "goal",
            json!({ "objective": "Add a cache." }),
        )
        .await;
        let record = engine.reader().run(&run).await.expect("read").expect("run");
        assert_eq!(record.status, RunStatus::Active, "the goal waits");
        let (_, _, input) = clarification_gate(&engine, &run)
            .await
            .expect("a clarification gate");
        assert_eq!(
            input["prompt"],
            json!(question),
            "the gate shows the question"
        );
        run
    };

    // A new daemon over the same store finds the goal still waiting.
    let storage = Arc::new(SqliteStorage::open(&path).await.expect("reopen"));
    let (engine, _) = engine(storage, agent.clone()).await;
    let (task, key, _) = clarification_gate(&engine, &run)
        .await
        .expect("the gate survives the restart");
    let refused = engine
        .signal(&run, task, key.clone(), json!({ "answer": "" }))
        .await
        .expect_err("an empty answer is refused");
    assert!(
        refused.to_string().contains("invalid_signal_value")
            || format!("{refused:?}").contains("invalid_signal_value"),
        "{refused:?}"
    );
    assert_eq!(
        engine
            .signal(&run, task, key, answer_value("SQLite"))
            .await
            .expect("signal"),
        SignalDelivery::Delivered
    );
    engine.run_until_idle().await.expect("run");

    let output = output(&engine, &run).await;
    assert_eq!(output["status"], json!("achieved"), "{output}");
    let inputs = agent.inputs();
    let answered = [json!({ "question": question, "answer": "SQLite" })];
    let replan = inputs
        .iter()
        .filter(|input| input.get("guidance").is_some() && input.get("report").is_none())
        .nth(1)
        .expect("the planner ran again");
    assert_eq!(replan["clarifications"], json!(answered));
    let implement = inputs
        .iter()
        .find(|input| input["implementation_prompt"].is_string() && input.get("report").is_none())
        .expect("an implementing turn");
    assert_eq!(implement["clarifications"], json!(answered));
}

#[tokio::test]
async fn a_goal_whose_question_stays_unanswered_ends_asking_it() {
    let agent = Arc::new(Agent {
        ask: Some("What is the objective?"),
        keep_asking: true,
        ..Agent::done_at(0)
    });
    let (engine, catalog) = engine(Arc::new(MemoryStorage::new()), agent.clone()).await;
    let run = start(&engine, &catalog, "goal", json!({ "objective": "Do it." })).await;
    let mut answers = 0;
    while let Some((task, key, _)) = clarification_gate(&engine, &run).await {
        engine
            .signal(&run, task, key, answer_value(&format!("answer {answers}")))
            .await
            .expect("signal");
        engine.run_until_idle().await.expect("run");
        answers += 1;
        assert!(answers < 20, "the planning rounds are bounded");
    }
    assert_eq!(answers, 9, "the last planning round does not wait");
    let output = output(&engine, &run).await;
    assert_eq!(
        output,
        json!({ "status": "clarification_required", "question": "What is the objective?" })
    );
    let last_plan = agent
        .inputs()
        .into_iter()
        .rfind(|input| input.get("guidance").is_some() && input.get("report").is_none())
        .expect("a planning turn");
    assert_eq!(
        last_plan["clarifications"].as_array().map(Vec::len),
        Some(9),
        "every answer reaches the planner"
    );
}

#[tokio::test]
async fn an_exhausted_goal_continues_with_its_plan_checkpoints_and_feedback() {
    let agent = Arc::new(Agent::done_at(100));
    let (engine, catalog) = engine(Arc::new(MemoryStorage::new()), agent.clone()).await;
    let first = start(
        &engine,
        &catalog,
        "goal",
        json!({ "objective": "Build the thing.", "max_iterations": 1, "agents": "solo" }),
    )
    .await;
    assert_eq!(output(&engine, &first).await["status"], json!("exhausted"));

    let earlier = snapshot(&engine, &first).await;
    let request = continuation(&earlier, Some(3)).expect("an exhausted goal continues");
    assert_eq!(request.definition, "goal");
    let params = &request.params;
    assert_eq!(params["objective"], json!("Build the thing."));
    assert_eq!(
        params["agents"],
        json!("solo"),
        "the parameters carry forward"
    );
    assert_eq!(params["max_iterations"], json!(3));
    assert_eq!(params["continues"]["run"], json!(first.to_string()));
    assert_eq!(params["continues"]["iterations"], json!(1));
    assert_eq!(
        params["continues"]["plan"]["stop_condition"],
        json!("It is implemented.")
    );

    agent.done_at.store(0, Ordering::SeqCst);
    let planned = agent.inputs().len();
    let second = start_request(&engine, &catalog, &request).await;
    let output = output(&engine, &second).await;
    assert_eq!(output["status"], json!("achieved"), "{output}");
    let inputs = agent.inputs();
    let continued = &inputs[planned..];
    assert!(
        continued.iter().all(|input| input.get("guidance").is_none()
            || input.get("report").is_some()
            || input["implementation_prompt"].is_string()),
        "the continuation does not plan again: {continued:?}"
    );
    let implement = continued
        .iter()
        .find(|input| input["implementation_prompt"].is_string() && input.get("report").is_none())
        .expect("an implementing turn");
    assert_eq!(implement["implementation_prompt"], json!("Implement it."));
    assert_eq!(
        implement["checkpoints"],
        json!([{ "title": "first", "done": false }])
    );
    assert_eq!(implement["feedback"]["next_action"], json!("more work"));
    assert_eq!(implement["earlier"]["run"], json!(first.to_string()));
    assert_eq!(
        implement["earlier"]["summary"],
        json!("not yet\nStopped: all 1 iterations ran.")
    );

    // The earlier run is left as it ended, and an achieved goal is not continued.
    assert_eq!(snapshot(&engine, &first).await, earlier);
    let error = continuation(&snapshot(&engine, &second).await, None).expect_err("achieved");
    assert!(
        error.contains("already reached its stop condition"),
        "{error}"
    );
}

#[tokio::test]
async fn a_goal_waiting_for_an_answer_is_not_continued() {
    let agent = Arc::new(Agent {
        ask: Some("Which one?"),
        ..Agent::done_at(0)
    });
    let (engine, catalog) = engine(Arc::new(MemoryStorage::new()), agent).await;
    let run = start(&engine, &catalog, "goal", json!({ "objective": "Pick." })).await;
    let mut waiting = snapshot(&engine, &run).await;
    let (task, key, input) = clarification_gate(&engine, &run).await.expect("gate");
    waiting.gates.push(bcode_workflow_plugin_models::ui::Gate {
        task,
        step_key: None,
        key,
        kind: bcode_workflow_plugin_models::ui::GateKind::Input,
        schema: None,
        prompt: input["prompt"].as_str().map(str::to_owned),
    });
    let error = continuation(&waiting, None).expect_err("still waiting");
    assert!(error.contains("waiting for your answer"), "{error}");
}

#[tokio::test]
async fn an_exhausted_loop_continues_from_its_last_handoff() {
    let agent = Arc::new(Agent::done_at(100));
    let (engine, catalog) = engine(Arc::new(MemoryStorage::new()), agent.clone()).await;
    let first = start(
        &engine,
        &catalog,
        "loop",
        json!({ "prompt": "Fix it.", "stop_condition": "Tests pass.", "max_iterations": 2 }),
    )
    .await;
    assert_eq!(output(&engine, &first).await["outcome"], json!("exhausted"));
    let request = continuation(&snapshot(&engine, &first).await, None).expect("continues");
    assert!(
        request.params.get("max_iterations").is_none(),
        "the new run gets the default allowance"
    );
    assert_eq!(request.params["continues"]["iterations"], json!(2));

    agent.done_at.store(0, Ordering::SeqCst);
    let before = agent.inputs().len();
    let second = start_request(&engine, &catalog, &request).await;
    assert_eq!(output(&engine, &second).await["outcome"], json!("complete"));
    let inputs = agent.inputs();
    let work = inputs[before..]
        .iter()
        .find(|input| input["task"].is_string())
        .expect("a working turn");
    assert_eq!(work["task"], json!("Fix it."));
    assert_eq!(work["feedback"]["next_action"], json!("more work"));
    assert!(
        work["last_summary"]
            .as_str()
            .unwrap()
            .starts_with("not yet")
    );
}
