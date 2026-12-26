//! Plugin contributions through a fake plugin runtime that crosses a JSON wire.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bcode_workflow_models::contract::{
    HANDLE_UNKNOWN_CODE, INVALID_CONFIG_CODE, RuntimeDescription, StepAbortRequest,
    StepKindDescriptor, StepKindsDescription, StepRunRequest, StepRunResponse,
    TriggerKindDescriptor, TriggerKindsDescription, TriggerPollRequest, TriggerPollResponse,
    runtime, step, trigger,
};
use bcode_workflow_models::{
    Diagnostic, EffectClass, PluginStep, ScriptStep, Step, StepKind, Submission, TaskId,
    TaskOutcome, Timestamp, TriggerBinding, TriggerEvent, TriggerHealth, Workflow,
};
use serde_json::{Value, json};

use super::{
    ContributionOptions, LinkedRuntime, PluginCall, PluginCallError, PluginServices,
    collect_contributions,
};
use crate::clock::ManualClock;
use crate::registry::TaskRegistry;
use crate::script::{
    ScriptContext, ScriptLimits, ScriptModule, ScriptResult, ScriptRuntime, ScriptSource,
};
use crate::storage::{MemoryStorage, RunQuery, Storage};
use crate::trigger::{TriggerKinds, TriggerSource};
use crate::{Engine, EngineConfig};

type Handler = Box<dyn Fn(&str, Value) -> Result<Value, PluginCallError> + Send + Sync>;

/// A plugin runtime: providers per interface and one handler per plugin. Requests and
/// responses go through JSON text, as they do across the plugin boundary.
#[derive(Default)]
struct FakeServices {
    providers: BTreeMap<String, BTreeSet<String>>,
    handlers: BTreeMap<String, Handler>,
    calls: Mutex<Vec<PluginCall>>,
}

impl std::fmt::Debug for FakeServices {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeServices")
            .field("providers", &self.providers)
            .finish_non_exhaustive()
    }
}

impl FakeServices {
    fn plugin(
        mut self,
        id: &str,
        interfaces: &[&str],
        handler: impl Fn(&str, Value) -> Result<Value, PluginCallError> + Send + Sync + 'static,
    ) -> Self {
        for interface in interfaces {
            self.providers
                .entry((*interface).to_owned())
                .or_default()
                .insert(id.to_owned());
        }
        self.handlers.insert(id.to_owned(), Box::new(handler));
        self
    }
}

#[async_trait]
impl PluginServices for FakeServices {
    fn providers(&self, interface_id: &str) -> Vec<String> {
        self.providers
            .get(interface_id)
            .map_or_default(|plugins| plugins.iter().cloned().collect())
    }

    async fn call(&self, call: PluginCall) -> Result<Value, PluginCallError> {
        self.calls.lock().unwrap().push(call.clone());
        if !self.providers(&call.interface_id).contains(&call.plugin_id) {
            return Err(PluginCallError::Unavailable(call.plugin_id));
        }
        // The daemon's bridge hands a generated contract's provider the operation's
        // parameters; the fake handlers read the one parameter they take.
        let payload =
            if [STEP_INTERFACE_ID, TRIGGER_INTERFACE_ID].contains(&call.interface_id.as_str()) {
                call.payload.get("request").cloned().unwrap_or(Value::Null)
            } else {
                call.payload.clone()
            };
        let wire = serde_json::to_string(&payload).unwrap();
        let handler = &self.handlers[&call.plugin_id];
        let operation = format!("{}:{}", call.interface_id, call.operation);
        let response = handler(&operation, serde_json::from_str(&wire).unwrap())?;
        Ok(serde_json::from_str(&serde_json::to_string(&response).unwrap()).unwrap())
    }
}

const STEP_INTERFACE_ID: &str = step::INTERFACE_ID_STR;
const TRIGGER_INTERFACE_ID: &str = trigger::INTERFACE_ID_STR;
const RUNTIME_INTERFACE_ID: &str = runtime::INTERFACE_ID_STR;

fn step_op(op: &str) -> String {
    format!("{STEP_INTERFACE_ID}:{op}")
}

fn trigger_op(op: &str) -> String {
    format!("{TRIGGER_INTERFACE_ID}:{op}")
}

fn descriptor(namespace: &str, op: &str, effect: EffectClass) -> StepKindDescriptor {
    StepKindDescriptor {
        namespace: namespace.into(),
        op: op.into(),
        version: 1,
        effect,
        description: None,
        input: Some(json!({"type": "integer"})),
        config: None,
        output: None,
    }
}

/// `math.double` doubles its input; `math.slow` answers pending once, then completes with
/// the handle it was resumed with.
fn math_plugin(operation: &str, payload: Value, resumed: &Mutex<Vec<Value>>) -> Value {
    if operation == step_op("describe") {
        return serde_json::to_value(StepKindsDescription {
            contract_version: 1,
            kinds: vec![
                descriptor("math", "double", EffectClass::Pure),
                descriptor("math", "slow", EffectClass::Reconcilable),
                descriptor("bcode", "sneaky", EffectClass::Pure),
            ],
        })
        .unwrap();
    }
    assert_eq!(operation, step_op("run"));
    let request: StepRunRequest = serde_json::from_value(payload).unwrap();
    let response = match (request.kind.as_str(), request.resume) {
        ("math.double", _) => StepRunResponse::Completed {
            output: json!(request.input.as_i64().unwrap() * 2),
        },
        ("math.slow", None) => StepRunResponse::Pending {
            handle: json!({ "job": request.idempotency_key }),
            poll_after_ms: 50,
        },
        ("math.slow", Some(handle)) => {
            resumed.lock().unwrap().push(handle.clone());
            StepRunResponse::Completed { output: handle }
        }
        (other, _) => panic!("unexpected kind {other}"),
    };
    serde_json::to_value(response).unwrap()
}

fn plugin_step(key: &str, namespace: &str, op: &str, input: &str) -> Step {
    Step::new(
        key.into(),
        StepKind::Plugin(PluginStep {
            plugin: namespace.into(),
            op: op.into(),
            version: 1,
            config: Value::Null,
        }),
    )
    .with_input(input)
}

fn engine(
    contributions: super::WorkflowContributions,
    clock: &ManualClock,
) -> (Engine, Arc<dyn Storage>) {
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let mut config = EngineConfig::new("plugins");
    config.watch_poll = Duration::from_millis(5);
    let engine = Engine::builder(Arc::clone(&storage), config)
        .clock(Arc::new(clock.clone()))
        .registry(contributions.registry)
        .triggers(contributions.triggers)
        .build();
    (engine, storage)
}

fn codes(diagnostics: &[Diagnostic]) -> Vec<&str> {
    diagnostics.iter().map(|d| d.code.as_str()).collect()
}

#[tokio::test]
async fn plugin_steps_run_through_the_contract_and_resume_pending_work() {
    let resumed = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&resumed);
    let services: Arc<dyn PluginServices> = Arc::new(
        FakeServices::default()
            .plugin("test.math", &[STEP_INTERFACE_ID], move |op, payload| {
                Ok(math_plugin(op, payload, &seen))
            })
            .plugin("test.broken", &[STEP_INTERFACE_ID], |_, _| {
                Err(PluginCallError::Service {
                    code: "boom".into(),
                    message: "no".into(),
                })
            }),
    );
    let contributions = collect_contributions(
        &services,
        &[],
        TaskRegistry::with_builtins(),
        TriggerKinds::with_builtins(),
        ContributionOptions::default(),
    )
    .await;
    let names: Vec<&str> = contributions.registry.names().collect();
    assert!(names.contains(&"math.double") && names.contains(&"math.slow"));
    assert!(!names.contains(&"bcode.sneaky"));
    assert!(names.contains(&"bcode.script"));
    assert_eq!(
        codes(&contributions.diagnostics),
        ["contribution_unavailable", "step_kind_skipped"]
    );

    let clock = ManualClock::new(Timestamp(1_000));
    let (engine, _) = engine(contributions, &clock);
    let workflow = Workflow::new(
        "math",
        vec![
            plugin_step("twice", "math", "double", "input"),
            plugin_step("later", "math", "slow", "steps.twice.output").with_needs(["twice"]),
        ],
    )
    .with_output_from("[steps.twice.output, steps.later.output]");
    let run = engine
        .submit(Submission::new(workflow.clone(), json!(21)))
        .await
        .unwrap()
        .run;
    engine.run_until_idle().await.unwrap();
    assert!(
        resumed.lock().unwrap().is_empty(),
        "the slow step sleeps first"
    );
    clock.advance(50);
    engine.run_until_idle().await.unwrap();
    let root = engine
        .reader()
        .task(&run.id, run.root_task)
        .await
        .unwrap()
        .unwrap();
    let handle = resumed.lock().unwrap()[0].clone();
    assert_eq!(
        root.terminal_outcome(),
        Some(&TaskOutcome::Completed {
            result: json!([42, handle])
        })
    );
    assert!(handle["job"].as_str().unwrap().starts_with(run.id.as_str()));

    let bad = engine
        .submit(Submission::new(workflow, json!("text")))
        .await
        .unwrap()
        .run;
    engine.run_until_idle().await.unwrap();
    let failed = engine
        .reader()
        .task(&bad.id, bad.root_task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(failed.terminal_outcome(), Some(TaskOutcome::Failed { .. })),
        "input outside the declared schema fails the step: {failed:?}"
    );
}

/// `job.<effect>` steps start a job and answer pending until it is lost (`lost` holds), when
/// they answer [`HANDLE_UNKNOWN_CODE`] for its handle. Every request is recorded.
#[derive(Default)]
struct Jobs {
    lost: std::sync::atomic::AtomicBool,
    runs: Mutex<Vec<StepRunRequest>>,
    aborts: Mutex<Vec<StepAbortRequest>>,
}

fn job_plugin(jobs: &Jobs, operation: &str, payload: Value) -> Value {
    if operation == step_op("describe") {
        let job = |op: &str, effect| StepKindDescriptor {
            input: None,
            ..descriptor("job", op, effect)
        };
        return serde_json::to_value(StepKindsDescription {
            contract_version: 1,
            kinds: vec![
                job("unsafe", EffectClass::Unsafe),
                job("idempotent", EffectClass::Idempotent),
            ],
        })
        .unwrap();
    }
    if operation == step_op("abort") {
        jobs.aborts
            .lock()
            .unwrap()
            .push(serde_json::from_value(payload).unwrap());
        return Value::Null;
    }
    let request: StepRunRequest = serde_json::from_value(payload).unwrap();
    jobs.runs.lock().unwrap().push(request.clone());
    let response =
        if request.resume.is_some() && jobs.lost.load(std::sync::atomic::Ordering::SeqCst) {
            StepRunResponse::Failed {
                class: bcode_workflow_models::FailureClass::Ambiguous,
                code: HANDLE_UNKNOWN_CODE.into(),
                message: "no such job".into(),
                detail: None,
            }
        } else {
            StepRunResponse::Pending {
                handle: json!({ "job": request.idempotency_key }),
                poll_after_ms: 50,
            }
        };
    serde_json::to_value(response).unwrap()
}

#[tokio::test]
async fn plugin_steps_get_the_run_directory_their_aborts_and_lost_work_by_effect() {
    let jobs = Arc::new(Jobs::default());
    let plugin = Arc::clone(&jobs);
    let services: Arc<dyn PluginServices> = Arc::new(FakeServices::default().plugin(
        "test.jobs",
        &[STEP_INTERFACE_ID],
        move |op, payload| Ok(job_plugin(&plugin, op, payload)),
    ));
    let contributions = collect_contributions(
        &services,
        &[],
        TaskRegistry::with_builtins(),
        TriggerKinds::with_builtins(),
        ContributionOptions::default(),
    )
    .await;
    let clock = ManualClock::new(Timestamp(1_000));
    let (engine, storage) = engine(contributions, &clock);
    let submit = |op: &str| {
        let mut submission = Submission::new(
            Workflow::new(op, vec![plugin_step("job", "job", op, "null")]),
            Value::Null,
        );
        submission.working_directory = Some("/work/tree".into());
        submission
    };

    // An aborted pending job is told to stop, with its handle.
    let aborted = engine.submit(submit("unsafe")).await.unwrap().run;
    engine.run_until_idle().await.unwrap();
    assert_eq!(
        jobs.runs.lock().unwrap()[0].working_directory.as_deref(),
        Some("/work/tree")
    );
    engine
        .abort_run(&aborted.id, Some("stop".into()))
        .await
        .unwrap();
    engine.run_until_idle().await.unwrap();
    let abort = jobs.aborts.lock().unwrap()[0].clone();
    assert_eq!(
        abort.idempotency_key,
        format!("{}/{}", aborted.id, crate::models::task_label(TaskId(2)))
    );
    assert_eq!(abort.handle, Some(json!({ "job": abort.idempotency_key })));
    assert_eq!(abort.reason.as_deref(), Some("owner cancelled"));

    // Lost work: an unsafe job fails as interrupted, an idempotent one starts again.
    let unsafe_run = engine.submit(submit("unsafe")).await.unwrap().run;
    let idempotent_run = engine.submit(submit("idempotent")).await.unwrap().run;
    engine.run_until_idle().await.unwrap();
    jobs.lost.store(true, std::sync::atomic::Ordering::SeqCst);
    clock.advance(50);
    engine.run_until_idle().await.unwrap();
    let job = |run: &bcode_workflow_models::RunRecord| {
        let storage = Arc::clone(&storage);
        let run = run.id.clone();
        async move { storage.task(&run, TaskId(2)).await.unwrap().unwrap() }
    };
    match job(&unsafe_run).await.terminal_outcome() {
        Some(TaskOutcome::Failed { error }) => {
            assert_eq!(error.code, "interrupted");
            assert_eq!(error.class, bcode_workflow_models::FailureClass::Ambiguous);
        }
        other => panic!("an unsafe step is not repeated: {other:?}"),
    }
    let idempotent = job(&idempotent_run).await;
    assert!(idempotent.is_live(), "{idempotent:?}");
    let restarted = jobs
        .runs
        .lock()
        .unwrap()
        .iter()
        .filter(|request| request.run_id == idempotent_run.id.as_str() && request.resume.is_none())
        .count();
    assert_eq!(restarted, 2, "the idempotent step started its job again");
}

/// Events queued for every binding; the trigger answers each poll with what is queued after the
/// cursor and starts from the current end on a binding's first poll.
#[derive(Default)]
struct Feed {
    events: Mutex<Vec<String>>,
    polls: Mutex<Vec<TriggerPollRequest>>,
}

fn feed_plugin(feed: &Feed, operation: &str, payload: Value) -> Value {
    if operation == trigger_op("describe") {
        return serde_json::to_value(TriggerKindsDescription {
            contract_version: 1,
            kinds: vec![
                TriggerKindDescriptor {
                    kind: "feed".into(),
                    version: 1,
                    description: None,
                    config: Some(json!({
                        "type": "object",
                        "properties": {"topic": {"type": "string"}},
                        "required": ["topic"]
                    })),
                },
                TriggerKindDescriptor {
                    kind: "cron".into(),
                    version: 1,
                    description: None,
                    config: None,
                },
            ],
        })
        .unwrap();
    }
    assert_eq!(operation, trigger_op("poll"));
    let request: TriggerPollRequest = serde_json::from_value(payload).unwrap();
    feed.polls.lock().unwrap().push(request.clone());
    let events = feed.events.lock().unwrap().clone();
    let Some(cursor) = request.cursor.as_ref().and_then(|c| c["at"].as_u64()) else {
        return serde_json::to_value(TriggerPollResponse {
            cursor: Some(json!({ "at": events.len() })),
            ..TriggerPollResponse::default()
        })
        .unwrap();
    };
    let start = usize::try_from(cursor).unwrap();
    let fresh = events
        .iter()
        .enumerate()
        .skip(start)
        .map(|(index, text)| {
            TriggerEvent::new(
                format!("event-{index}"),
                json!({ "at": index + 1 }),
                json!({ "text": text }),
            )
        })
        .collect();
    serde_json::to_value(TriggerPollResponse {
        events: fresh,
        retry_after_ms: Some(5),
        ..TriggerPollResponse::default()
    })
    .unwrap()
}

#[tokio::test]
async fn plugin_triggers_admit_each_event_once_with_its_cursor() {
    let feed = Arc::new(Feed::default());
    feed.events.lock().unwrap().push("before".into());
    let handler_feed = Arc::clone(&feed);
    let services: Arc<dyn PluginServices> = Arc::new(FakeServices::default().plugin(
        "test.feed",
        &[TRIGGER_INTERFACE_ID],
        move |op, payload| Ok(feed_plugin(&handler_feed, op, payload)),
    ));
    let contributions = collect_contributions(
        &services,
        &[],
        TaskRegistry::with_builtins(),
        TriggerKinds::with_builtins(),
        ContributionOptions {
            trigger_wait: Duration::from_millis(1),
            ..ContributionOptions::default()
        },
    )
    .await;
    assert!(contributions.triggers.get("feed").is_some());
    assert_eq!(codes(&contributions.diagnostics), ["trigger_kind_skipped"]);

    let clock = ManualClock::new(Timestamp(1_000));
    let (engine, storage) = engine(contributions, &clock);
    let mut workflow = Workflow::new("fed", Vec::new());
    workflow.triggers.push(
        TriggerBinding::new("feed", json!({"topic": "news"}))
            .named("news")
            .with_input("event"),
    );
    let diagnostics = engine
        .bind_triggers(&[TriggerSource::new(workflow)], &[])
        .await
        .unwrap();
    assert_eq!(diagnostics, Vec::new());
    engine.supervise_triggers().await.unwrap();
    eventually(|| async { storage.trigger_cursor("fed#news").await.unwrap().is_some() }).await;
    assert_eq!(
        runs(&*storage).await,
        Vec::<String>::new(),
        "existing events are skipped"
    );

    feed.events
        .lock()
        .unwrap()
        .extend(["one".into(), "two".into()]);
    for _ in 0..200 {
        clock.advance(5);
        if runs(&*storage).await.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    engine.stop_triggers().await.unwrap();
    assert_eq!(
        runs(&*storage).await,
        ["trigger/fed#news/event-1", "trigger/fed#news/event-2"]
    );
    assert_eq!(
        storage
            .trigger_cursor("fed#news")
            .await
            .unwrap()
            .map(|cursor| cursor.cursor),
        Some(json!({"at": 3}))
    );
    let poll = feed.polls.lock().unwrap()[0].clone();
    assert_eq!(
        (poll.binding.as_str(), &poll.config, poll.wait_ms),
        ("fed#news", &json!({"topic": "news"}), 1)
    );

    // A restarted trigger resumes from the stored cursor and admits nothing again.
    engine.supervise_triggers().await.unwrap();
    for _ in 0..20 {
        clock.advance(5);
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    engine.stop_triggers().await.unwrap();
    assert_eq!(runs(&*storage).await.len(), 2);
}

#[tokio::test]
async fn a_plugin_that_refuses_the_configuration_is_not_polled_again() {
    let feed = Arc::new(Feed::default());
    let handler_feed = Arc::clone(&feed);
    let services: Arc<dyn PluginServices> = Arc::new(FakeServices::default().plugin(
        "test.feed",
        &[TRIGGER_INTERFACE_ID],
        move |op, payload| {
            if op == trigger_op("poll") {
                feed_plugin(&handler_feed, op, payload);
                return Err(PluginCallError::Service {
                    code: INVALID_CONFIG_CODE.into(),
                    message: "there is no topic named news".into(),
                });
            }
            Ok(feed_plugin(&handler_feed, op, payload))
        },
    ));
    let contributions = collect_contributions(
        &services,
        &[],
        TaskRegistry::with_builtins(),
        TriggerKinds::with_builtins(),
        ContributionOptions::default(),
    )
    .await;
    let clock = ManualClock::new(Timestamp(1_000));
    let (engine, _) = engine(contributions, &clock);
    let mut workflow = Workflow::new("fed", Vec::new());
    workflow
        .triggers
        .push(TriggerBinding::new("feed", json!({"topic": "news"})).named("news"));
    engine
        .bind_triggers(&[TriggerSource::new(workflow)], &[])
        .await
        .unwrap();
    let failed = TriggerHealth::Failed {
        error: "there is no topic named news".into(),
    };
    eventually(|| async {
        engine.supervise_triggers().await.unwrap();
        engine.trigger_status().await.unwrap()[0].health == failed
    })
    .await;
    clock.advance(1_000_000);
    engine.supervise_triggers().await.unwrap();
    assert_eq!(engine.trigger_status().await.unwrap()[0].health, failed);
    assert_eq!(feed.polls.lock().unwrap().len(), 1);
}

async fn runs(storage: &dyn Storage) -> Vec<String> {
    let mut keys: Vec<String> = storage
        .runs(&RunQuery::default())
        .await
        .unwrap()
        .into_iter()
        .filter_map(|run| run.idempotency_key.map(|key| key.as_str().to_owned()))
        .collect();
    keys.sort();
    keys
}

async fn eventually<F, Fut>(mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..2_000 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("timed out");
}

/// A runtime that only names its language.
struct Named(&'static str, &'static [&'static str]);

impl ScriptRuntime for Named {
    fn language(&self) -> &str {
        self.0
    }

    fn extensions(&self) -> &[&str] {
        self.1
    }

    fn load(
        &self,
        source: &ScriptSource,
        _: &ScriptLimits,
    ) -> Result<ScriptModule, Vec<Diagnostic>> {
        Ok(ScriptModule {
            language: self.0.into(),
            name: source.name.clone(),
            code: source.text.clone(),
            exports: crate::script::ScriptExports {
                runnable: true,
                ..crate::script::ScriptExports::default()
            },
        })
    }

    fn run(&self, _: &ScriptModule, _: ScriptContext) -> ScriptResult {
        ScriptResult::Completed(json!(self.0))
    }
}

#[tokio::test]
async fn a_disabled_runtime_plugin_leaves_a_clear_diagnostic_instead_of_running() {
    let runtime_plugin = |language: &'static str| {
        move |operation: &str, _: Value| {
            assert_eq!(operation, format!("{RUNTIME_INTERFACE_ID}:describe"));
            Ok(serde_json::to_value(RuntimeDescription {
                contract_version: 1,
                language: language.into(),
                extensions: Vec::new(),
                version: None,
            })
            .unwrap())
        }
    };
    let fake = FakeServices::default()
        .plugin("test.lang-b", &[RUNTIME_INTERFACE_ID], runtime_plugin("b"))
        .plugin(
            "test.unlinked",
            &[RUNTIME_INTERFACE_ID],
            runtime_plugin("c"),
        );
    let services: Arc<dyn PluginServices> = Arc::new(fake);
    let linked = [
        LinkedRuntime::new("test.lang-a", Arc::new(Named("a", &["a"]))),
        LinkedRuntime::new("test.lang-b", Arc::new(Named("b", &["b"]))),
    ];
    let contributions = collect_contributions(
        &services,
        &linked,
        TaskRegistry::with_builtins(),
        TriggerKinds::with_builtins(),
        ContributionOptions::default(),
    )
    .await;
    assert_eq!(codes(&contributions.diagnostics), ["runtime_not_linked"]);
    let disabled = contributions.runtimes.get("a").expect("a stand-in for a");
    let problems = disabled
        .load(
            &ScriptSource::new("x.workflow.a", ""),
            &ScriptLimits::default(),
        )
        .unwrap_err();
    assert_eq!(codes(&problems), ["runtime_disabled"]);
    assert!(problems[0].message.contains("test.lang-a is disabled"));
    assert!(contributions.runtimes.for_file("x.workflow.a").is_some());

    let clock = ManualClock::new(Timestamp(1_000));
    let (engine, _) = engine(contributions, &clock);
    let script = |language: &str| {
        let mut step = ScriptStep::new(language, format!("main.{language}"));
        step.source = Some("main".into());
        Workflow::new("s", vec![Step::new("main".into(), StepKind::Script(step))])
            .with_output_from("steps.main.output")
    };
    let enabled = engine
        .submit(Submission::new(script("b"), json!(null)))
        .await
        .unwrap()
        .run;
    let off = engine
        .submit(Submission::new(script("a"), json!(null)))
        .await
        .unwrap()
        .run;
    engine.run_until_idle().await.unwrap();
    let outcome = |run: bcode_workflow_models::RunRecord| {
        let engine = engine.clone();
        async move {
            engine
                .reader()
                .task(&run.id, run.root_task)
                .await
                .unwrap()
                .unwrap()
                .terminal_outcome()
                .cloned()
        }
    };
    assert_eq!(
        outcome(enabled).await,
        Some(TaskOutcome::Completed { result: json!("b") })
    );
    let Some(TaskOutcome::Failed { error }) = outcome(off).await else {
        panic!("a script in a disabled runtime's language fails");
    };
    let step = &error.detail.as_ref().expect("the step's failure")["error"];
    assert_eq!(step["code"], "script_invalid");
    assert_eq!(step["detail"][0]["code"], "runtime_disabled");
    assert!(
        step["message"]
            .as_str()
            .is_some_and(|message| message.contains("plugin test.lang-a is disabled")),
        "{error:?}"
    );
}

#[tokio::test]
async fn templates_are_parsed_from_their_source_and_bad_ones_are_skipped() {
    use bcode_workflow_models::Format;
    use bcode_workflow_models::contract::{TemplateDescriptor, TemplatesDescription, template};
    const TEMPLATE_INTERFACE_ID: &str = template::INTERFACE_ID_STR;

    let services: Arc<dyn PluginServices> = Arc::new(FakeServices::default().plugin(
        "test.templates",
        &[TEMPLATE_INTERFACE_ID],
        |operation, _| {
            assert_eq!(operation, format!("{TEMPLATE_INTERFACE_ID}:describe"));
            Ok(serde_json::to_value(TemplatesDescription {
                contract_version: 1,
                templates: vec![
                    TemplateDescriptor {
                        format: Format::Yaml,
                        source: "name: greet\nparams: {type: object}\nsteps:\n  - key: wait\n    kind: sleep\n    duration: 1s\n    retires: 3\n".into(),
                    },
                    TemplateDescriptor {
                        format: Format::Toml,
                        source: "name = [".into(),
                    },
                ],
            })
            .unwrap())
        },
    ));
    let contributions = collect_contributions(
        &services,
        &[],
        TaskRegistry::with_builtins(),
        TriggerKinds::with_builtins(),
        ContributionOptions::default(),
    )
    .await;
    assert_eq!(contributions.templates.len(), 1);
    assert_eq!(contributions.templates[0].workflow.name, "greet");
    assert_eq!(contributions.templates[0].source.plugin, "test.templates");
    assert_eq!(
        codes(&contributions.diagnostics),
        ["unknown_field", "template_skipped"]
    );
    let unknown = &contributions.diagnostics[0].message;
    for named in ["greet", "test.templates", "retires"] {
        assert!(unknown.contains(named), "{unknown}");
    }
}
