//! A [`WorkflowUiHost`] backed by a real engine on memory storage and a manual clock, so tests
//! drive live runs step by step and publish their snapshots when they choose.

#![allow(dead_code, clippy::missing_panics_doc)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use bcode_workflow::{Engine, EngineConfig, ManualClock, MemoryStorage};
use bcode_workflow_ui::graph::Motion;
use bcode_workflow_ui::models::Submission;
use bcode_workflow_ui::models::{
    Block, Body, Catalog, CatalogEntry, DefinitionRef, DiscoveryRoot, Expr, JoinPolicy, MapStep,
    NodeStatus, Readiness, RootKind, RunId, RunStatus, Schema, SignalDelivery, SleepStep, Step,
    StepKey, StepKind, TaskOutcome, TaskState, TimeoutBehavior, Timestamp, WaitStep, Workflow,
};
use bcode_workflow_ui::ui_models::{
    AbortTarget, CatalogSnapshot, FeedState, Gate, GateKind, PersonRequest, PersonWait,
    RetryTarget, RunList, RunSnapshot, RunSummary, SessionGlance, SignalTarget, StartRun,
    TaskDetail, TaskTarget,
};
use bcode_workflow_ui::{
    ComponentTheme, Feed, FeedEvent, HostError, HostFuture, HostTask, UiOptions, WorkflowUi,
    WorkflowUiHost,
};
use serde_json::Value;
use tokio::sync::mpsc::Sender;

/// Engine time at the start of every test.
pub const START: Timestamp = Timestamp(1_700_000_000_000);

/// A control action the UI asked the host for, with its exact target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    Start(StartRun),
    Abort(AbortTarget),
    Signal(SignalTarget, Value),
    Retry(RetryTarget),
    Detach(RunId),
    OpenSession(String),
    Glance(String),
    Requests(String),
    Decide {
        permission_id: String,
        approved: bool,
        remember: bool,
    },
    OpenInbox,
    Save(Option<PathBuf>, Box<Workflow>),
    Copy(String),
}

#[derive(Default)]
struct Subscribers {
    catalog: Vec<Sender<FeedEvent<CatalogSnapshot>>>,
    runs: Vec<Sender<FeedEvent<RunList>>>,
    run: Vec<(RunId, Sender<FeedEvent<RunSnapshot>>)>,
}

/// The engine-backed host.
pub struct EngineHost {
    pub engine: Engine,
    pub clock: Arc<ManualClock>,
    pub catalog: Arc<Mutex<Vec<CatalogEntry>>>,
    pub started: Arc<Mutex<Vec<RunId>>>,
    pub calls: Mutex<Vec<Call>>,
    /// Holds the next save until its sender is used or dropped.
    pub hold_save: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    /// Inputs `start_run` rejects, by definition name.
    pub reject_input: Mutex<Option<String>>,
    /// Child sessions shown for tasks, by step key, as if their steps were agents.
    pub sessions: Mutex<BTreeMap<String, String>>,
    /// What a glance at any session answers.
    pub glance: Mutex<SessionGlance>,
    /// Steps shown as blocked on a person, by step key, as if their agents waited.
    pub blocked: Mutex<BTreeMap<String, PersonWait>>,
    /// What any session's requests are.
    pub requests: Mutex<Vec<PersonRequest>>,
    subscribers: Mutex<Subscribers>,
}

impl EngineHost {
    /// A host whose catalog holds `definitions`, ready, from the `workspace` root.
    pub fn new(definitions: Vec<Workflow>) -> Arc<Self> {
        let clock = Arc::new(ManualClock::new(START));
        let engine = Engine::builder(Arc::new(MemoryStorage::new()), EngineConfig::new("ui-test"))
            .clock(clock.clone())
            .build();
        let catalog = definitions.into_iter().map(workspace_entry).collect();
        Arc::new(Self {
            engine,
            clock,
            catalog: Arc::new(Mutex::new(catalog)),
            started: Arc::new(Mutex::new(Vec::new())),
            calls: Mutex::new(Vec::new()),
            hold_save: Mutex::new(None),
            reject_input: Mutex::new(None),
            sessions: Mutex::new(BTreeMap::new()),
            glance: Mutex::new(SessionGlance::default()),
            blocked: Mutex::new(BTreeMap::new()),
            requests: Mutex::new(Vec::new()),
            subscribers: Mutex::new(Subscribers::default()),
        })
    }

    /// Submit a run of catalog entry `name` directly.
    pub async fn submit(&self, name: &str, input: Value) -> RunId {
        submit(&self.engine, &self.catalog, &self.started, name, input)
            .await
            .expect("submit")
    }

    /// Run the engine until nothing more can happen now, then publish.
    pub async fn settle(&self) {
        self.engine.run_until_idle().await.expect("engine runs");
        self.publish().await;
    }

    /// Advance the clock by `millis`, run, and publish.
    pub async fn advance(&self, millis: u64) {
        self.clock.advance(millis);
        self.settle().await;
    }

    /// Send every subscriber a fresh snapshot.
    pub async fn publish(&self) {
        let catalog = catalog_snapshot(self.catalog.lock().unwrap().clone());
        let mut runs = Vec::new();
        let started = self.started.lock().unwrap().clone();
        for run in started.iter().rev() {
            if let Ok(snapshot) = self.snapshot(run).await {
                runs.push(snapshot.summary);
            }
        }
        let run_ids: Vec<RunId> = self
            .subscribers
            .lock()
            .unwrap()
            .run
            .iter()
            .map(|(id, _)| id.clone())
            .collect();
        let mut snapshots = Vec::new();
        for run in run_ids {
            if let Ok(snapshot) = self.snapshot(&run).await {
                snapshots.push(snapshot);
            }
        }
        let subscribers = self.subscribers.lock().unwrap();
        for sender in &subscribers.catalog {
            let _ = sender.try_send(FeedEvent::Snapshot(catalog.clone()));
        }
        for sender in &subscribers.runs {
            let _ = sender.try_send(FeedEvent::Snapshot(RunList { runs: runs.clone() }));
        }
        for (run, sender) in &subscribers.run {
            if let Some(snapshot) = snapshots.iter().find(|s| &s.summary.run_id == run) {
                let _ = sender.try_send(FeedEvent::Snapshot(snapshot.clone()));
            }
        }
    }

    /// Tell every run subscriber its feed is in `state`.
    pub fn set_feed_state(&self, state: &FeedState) {
        for (_, sender) in &self.subscribers.lock().unwrap().run {
            let _ = sender.try_send(FeedEvent::State(state.clone()));
        }
    }

    /// The run's snapshot as the host would show it.
    pub async fn snapshot(&self, run: &RunId) -> Result<RunSnapshot, String> {
        let mut snapshot = snapshot(&self.engine, run).await?;
        let sessions = self.sessions.lock().unwrap().clone();
        let blocked = self.blocked.lock().unwrap().clone();
        for task in &mut snapshot.tasks {
            let key = task.record.step_key.as_ref().map(StepKey::as_str);
            if let Some(session) = key.and_then(|key| sessions.get(key)) {
                task.child_session = Some(session.clone());
            }
            task.waiting_on = key
                .and_then(|key| blocked.get(key).copied())
                .filter(|_| task.record.is_live());
        }
        snapshot.summary.blocked_on_person =
            u32::try_from(snapshot.blocked_tasks().count()).unwrap_or(u32::MAX);
        Ok(snapshot)
    }

    pub fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }
}

/// The root every test entry is discovered from.
const WORKSPACE_ROOT: &str = "workflows";

/// A ready catalog entry for `definition` in the workspace root, without a projected outline
/// (the UI projects one from the definition).
pub fn workspace_entry(definition: Workflow) -> CatalogEntry {
    CatalogEntry {
        name: definition.name.clone(),
        path: Some(format!(
            "{WORKSPACE_ROOT}/{}.workflow.toml",
            definition.name
        )),
        format: None,
        language: None,
        tier: 0,
        package: None,
        template: None,
        hash: None,
        readiness: Readiness::Ready,
        diagnostics: Vec::new(),
        definition: bcode_workflow_ui::models::definition_json(&definition),
        outline: None,
    }
}

fn catalog_snapshot(entries: Vec<CatalogEntry>) -> CatalogSnapshot {
    CatalogSnapshot::new(Catalog {
        entries,
        ..Catalog::default()
    })
    .with_roots(vec![DiscoveryRoot {
        path: WORKSPACE_ROOT.to_owned(),
        kind: RootKind::Workspace,
        tier: 0,
    }])
}

async fn submit(
    engine: &Engine,
    catalog: &Mutex<Vec<CatalogEntry>>,
    started: &Mutex<Vec<RunId>>,
    name: &str,
    input: Value,
) -> Result<RunId, HostError> {
    let definition = catalog
        .lock()
        .unwrap()
        .iter()
        .find(|entry| entry.name == name)
        .and_then(|entry| entry.workflow())
        .ok_or_else(|| HostError::rejected(format!("no definition named {name}")))?;
    let submitted = engine
        .submit(Submission::new(definition, input))
        .await
        .map_err(|error| HostError::failed(error.to_string()))?;
    started.lock().unwrap().push(submitted.run.id.clone());
    Ok(submitted.run.id)
}

/// A run's snapshot: its inspection plus gates (sleeping tasks waiting for signals; signals
/// named `approval` are approvals).
pub async fn snapshot(engine: &Engine, run: &RunId) -> Result<RunSnapshot, String> {
    let inspection = engine.inspect(run).await.map_err(|e| e.to_string())?;
    let record = &inspection.run;
    let mut gates = Vec::new();
    for task in &inspection.tasks {
        if let TaskState::Sleeping { signals, .. } = &task.state {
            for key in signals {
                gates.push(Gate {
                    task: task.id,
                    step_key: task.step_key.clone(),
                    key: key.clone(),
                    kind: if key.signal == "approval" {
                        GateKind::Approval
                    } else {
                        GateKind::Input
                    },
                    schema: None,
                    prompt: None,
                });
            }
        }
    }
    let failed = inspection
        .graph
        .nodes
        .iter()
        .filter(|node| matches!(node.status, NodeStatus::Failed | NodeStatus::Faulted))
        .count();
    let root = inspection.tasks.iter().find(|t| t.id == record.root_task);
    let output = root
        .and_then(|t| t.terminal_outcome())
        .and_then(TaskOutcome::result)
        .cloned();
    let error = root.and_then(|t| match t.terminal_outcome() {
        Some(TaskOutcome::Failed { error } | TaskOutcome::Faulted { error }) => Some(error.clone()),
        _ => None,
    });
    Ok(RunSnapshot {
        summary: RunSummary {
            run_id: record.id.clone(),
            definition: record.definition.clone(),
            status: record.status,
            created_at: record.created_at,
            ended_at: record.ended_at,
            open_gates: u32::try_from(gates.len()).unwrap_or(u32::MAX),
            failed_tasks: u32::try_from(failed).unwrap_or(u32::MAX),
            blocked_on_person: 0,
            session: record.session.clone(),
            parent: record.parent.as_ref().map(|p| p.run_id.clone()),
            working_directory: None,
            pre_approved_tools: record.pre_approved_tools.clone(),
        },
        graph: inspection.graph,
        tree: inspection.tree,
        input: root.map_or(Value::Null, |t| t.input.clone()),
        tasks: inspection.tasks.into_iter().map(TaskDetail::new).collect(),
        gates,
        outputs: Vec::new(),
        definition: None,
        output,
        error,
    })
}

impl WorkflowUiHost for EngineHost {
    fn theme(&self) -> ComponentTheme {
        ComponentTheme::default()
    }

    fn now(&self) -> Timestamp {
        START.plus_millis(60_000)
    }

    fn subscribe_catalog(&self) -> Result<Feed<CatalogSnapshot>, HostError> {
        let (sender, feed) = Feed::channel(64);
        let entries = self.catalog.lock().unwrap().clone();
        let _ = sender.try_send(FeedEvent::Snapshot(catalog_snapshot(entries)));
        self.subscribers.lock().unwrap().catalog.push(sender);
        Ok(feed)
    }

    fn subscribe_runs(&self) -> Result<Feed<RunList>, HostError> {
        let (sender, feed) = Feed::channel(64);
        self.subscribers.lock().unwrap().runs.push(sender);
        Ok(feed)
    }

    fn subscribe_run(&self, run: RunId) -> Result<Feed<RunSnapshot>, HostError> {
        let (sender, feed) = Feed::channel(64);
        self.subscribers.lock().unwrap().run.push((run, sender));
        Ok(feed)
    }

    fn start_run(&self, request: StartRun) -> HostFuture<RunId> {
        self.calls
            .lock()
            .unwrap()
            .push(Call::Start(request.clone()));
        let rejected = self
            .reject_input
            .lock()
            .unwrap()
            .clone()
            .filter(|name| *name == request.definition);
        let engine = self.engine.clone();
        let catalog = self.catalog.clone();
        let started = self.started.clone();
        Box::pin(async move {
            if let Some(name) = rejected {
                return Err(HostError::rejected(format!("{name} rejected the input")));
            }
            submit(
                &engine,
                &catalog,
                &started,
                &request.definition,
                request.input,
            )
            .await
        })
    }

    fn abort(&self, target: AbortTarget, _reason: Option<String>) -> HostFuture<()> {
        self.calls.lock().unwrap().push(Call::Abort(target.clone()));
        let engine = self.engine.clone();
        Box::pin(async move {
            match target {
                AbortTarget::Run { run } => engine.abort_run(&run, None).await,
                AbortTarget::Task { run, task } => engine.abort_task(&run, task, None).await,
            }
            .map_err(|e| HostError::failed(e.to_string()))
        })
    }

    fn signal(&self, target: SignalTarget, value: Value) -> HostFuture<SignalDelivery> {
        self.calls
            .lock()
            .unwrap()
            .push(Call::Signal(target.clone(), value.clone()));
        let engine = self.engine.clone();
        Box::pin(async move {
            match target.task {
                TaskTarget::Task(task) => engine.signal(&target.run, task, target.key, value).await,
                TaskTarget::Step(step) => {
                    engine
                        .signal_step(&target.run, step.as_str(), target.key, value)
                        .await
                }
            }
            .map_err(|e| HostError::failed(e.to_string()))
        })
    }

    fn retry(&self, target: RetryTarget) -> HostFuture<RunId> {
        self.calls.lock().unwrap().push(Call::Retry(target));
        Box::pin(async { Err(HostError::failed("retry is not supported here")) })
    }

    fn detach(&self, run: RunId) -> HostFuture<()> {
        self.calls.lock().unwrap().push(Call::Detach(run));
        Box::pin(async { Ok(()) })
    }

    fn open_session(&self, session_id: String) -> HostFuture<()> {
        self.calls
            .lock()
            .unwrap()
            .push(Call::OpenSession(session_id));
        Box::pin(async { Ok(()) })
    }

    fn session_glance(&self, session_id: String) -> HostFuture<SessionGlance> {
        self.calls
            .lock()
            .unwrap()
            .push(Call::Glance(session_id.clone()));
        let mut glance = self.glance.lock().unwrap().clone();
        glance.session = session_id;
        Box::pin(async move { Ok(glance) })
    }

    fn person_requests(&self, session_id: String) -> HostFuture<Vec<PersonRequest>> {
        self.calls
            .lock()
            .unwrap()
            .push(Call::Requests(session_id.clone()));
        let requests: Vec<PersonRequest> = self
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.session_id == session_id)
            .cloned()
            .collect();
        Box::pin(async move { Ok(requests) })
    }

    fn resolve_permission(
        &self,
        permission_id: String,
        approved: bool,
        remember: bool,
    ) -> HostFuture<bool> {
        self.calls.lock().unwrap().push(Call::Decide {
            permission_id: permission_id.clone(),
            approved,
            remember,
        });
        let mut requests = self.requests.lock().unwrap();
        let before = requests.len();
        requests.retain(|request| request.source_id != permission_id);
        let resolved = requests.len() < before;
        drop(requests);
        Box::pin(async move { Ok(resolved) })
    }

    fn open_inbox(&self) -> HostFuture<()> {
        self.calls.lock().unwrap().push(Call::OpenInbox);
        Box::pin(async { Ok(()) })
    }

    fn save_definition(&self, path: Option<PathBuf>, workflow: Workflow) -> HostFuture<PathBuf> {
        self.calls
            .lock()
            .unwrap()
            .push(Call::Save(path.clone(), Box::new(workflow)));
        let gate = self.hold_save.lock().unwrap().take();
        Box::pin(async move {
            if let Some(gate) = gate {
                let _ = gate.await;
            }
            Ok(path.unwrap_or_else(|| PathBuf::from("new.toml")))
        })
    }

    fn copy_to_clipboard(&self, text: &str) -> Result<(), HostError> {
        self.calls.lock().unwrap().push(Call::Copy(text.to_owned()));
        Ok(())
    }

    fn open_url(&self, _url: &str) -> Result<(), HostError> {
        Ok(())
    }

    fn spawn(&self, task: HostTask) {
        tokio::spawn(task);
    }

    fn request_redraw(&self) {}
}

/// Let spawned host actions finish, then poll the UI.
pub async fn settle_ui(ui: &mut WorkflowUi, now: Instant) {
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
    ui.poll(now);
}

/// A UI over `host` without animation.
pub fn ui(host: &Arc<EngineHost>) -> WorkflowUi {
    WorkflowUi::new(
        host.clone(),
        UiOptions {
            motion: Motion::Reduced,
            ..UiOptions::default()
        },
    )
}

pub fn sleep(key: &str, millis: u64) -> Step {
    Step::new(
        key.into(),
        StepKind::Sleep(SleepStep {
            duration_ms: Some(millis),
            until: None,
        }),
    )
}

/// A wait for `signal`, whose value is an approval (`{"approved": bool}`).
pub fn wait(key: &str, signal: &str) -> Step {
    Step::new(
        key.into(),
        StepKind::Wait(WaitStep {
            signal: signal.into(),
            signal_key: None,
            schema: Some(Schema(serde_json::json!({
                "type": "object",
                "properties": { "approved": { "type": "boolean" } },
                "required": ["approved"],
            }))),
            prompt: None,
            on_timeout: TimeoutBehavior::Fail,
        }),
    )
}

/// `build` (1 s) → `fan` (a map over the input, two at a time, each element sleeping 1 s) →
/// `approve` (an approval gate).
pub fn release() -> Workflow {
    Workflow::new(
        "release",
        vec![
            sleep("build", 1000),
            Step::new(
                "fan".into(),
                StepKind::Map(MapStep {
                    over: Expr::new("input"),
                    body: Body::Block(Block {
                        steps: vec![sleep("check", 1000)],
                        output_from: None,
                    }),
                    join: JoinPolicy::AllSettled,
                    concurrency: Some(2),
                }),
            )
            .with_needs(["build"]),
            wait("approve", "approval").with_needs(["fan"]),
        ],
    )
}

/// Definition reference helper for assertions.
pub fn definition(name: &str) -> DefinitionRef {
    DefinitionRef::new(name, "")
}

/// Whether `status` is final.
pub const fn ended(status: RunStatus) -> bool {
    status.is_terminal()
}
