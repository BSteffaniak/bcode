//! The hosted engine end to end through its service, with sessions answered in process.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bcode_workflow::models::{
    Format, OwnerId, RunId, RunStatus, SignalDelivery, TriggerEventOutcome,
};
use bcode_workflow_plugin_models::{
    AbortRequest, CatalogRequest, EmitTriggerEventRequest, SaveDefinitionRequest, SignalRequest,
    StartRunRequest, ValidateRequest, WatchRunRequest,
};
use bcode_workflow_ui_client::{ServiceHost, ServiceHostOptions, WorkflowClient};
use bcode_workflow_ui_models::{
    AbortTarget, PersonWait, RunSnapshot, SignalTarget, TaskDetail, TaskTarget,
};
use serde_json::{Value, json};

use crate::agent::sessions::{
    Activity, AgentSessions, AgentTurnRequest, SessionError, TurnEnd, TurnResult,
};
use crate::config::WorkflowConfig;
use crate::host::{
    Autostart, HostOptions, HostStorage, InProcessService, RegistrationsFactory, WorkflowHost,
};
use crate::registration::{collect_registrations, linked_runtimes};

/// The plugin that contributes [`TEMPLATE`] unless disabled.
const TEMPLATE_PLUGIN: &str = "test.templates";

/// A template: a timed pause whose length callers choose.
const TEMPLATE: &str = r#"
name = "pause"
description = "Pause for a while"
output_from = "params.ms"

[params]
type = "object"
required = ["ms"]
properties = { ms = { type = "integer" } }

[[steps]]
key = "wait"
kind = "sleep"
duration = "1ms"
"#;

/// The shell plugin's id.
const SHELL_PLUGIN: &str = "bcode.shell";

/// The agent policy owner's id.
const POLICY_PLUGIN: &str = "bcode.default-agents";

/// Plugins as a daemon would list them: the shell plugin, which serves `shell.exec` through
/// the step contract, the plugins of the linked runtimes, and the [`TEMPLATE_PLUGIN`], which
/// contributes [`TEMPLATE`], each enabled unless named in `disabled`.
#[derive(Debug, Default)]
struct LinkedPlugins {
    disabled: BTreeSet<String>,
}

impl LinkedPlugins {
    fn enabled(&self, plugin: &str) -> bool {
        !self.disabled.contains(plugin)
    }
}

#[async_trait]
impl bcode_workflow::PluginServices for LinkedPlugins {
    fn providers(&self, interface_id: &str) -> Vec<String> {
        let plugins = match interface_id {
            bcode_workflow::models::contract::step::INTERFACE_ID_STR => {
                vec![SHELL_PLUGIN.to_owned()]
            }
            bcode_workflow::models::contract::runtime::INTERFACE_ID_STR => linked_runtimes()
                .into_iter()
                .map(|runtime| runtime.plugin_id)
                .collect(),
            bcode_workflow::models::contract::template::INTERFACE_ID_STR => {
                vec![TEMPLATE_PLUGIN.to_owned()]
            }
            bcode_agent_profile::contract::INTERFACE_ID_STR => vec![POLICY_PLUGIN.to_owned()],
            _ => Vec::new(),
        };
        plugins
            .into_iter()
            .filter(|plugin| self.enabled(plugin))
            .collect()
    }

    async fn call(
        &self,
        call: bcode_workflow::PluginCall,
    ) -> Result<Value, bcode_workflow::PluginCallError> {
        if !self.providers(&call.interface_id).contains(&call.plugin_id) {
            return Err(bcode_workflow::PluginCallError::Unavailable(call.plugin_id));
        }
        if call.plugin_id == TEMPLATE_PLUGIN {
            use bcode_workflow::models::Format;
            use bcode_workflow::models::contract::{TemplateDescriptor, TemplatesDescription};
            return Ok(serde_json::to_value(TemplatesDescription {
                contract_version: 1,
                templates: vec![TemplateDescriptor {
                    format: Format::Toml,
                    source: TEMPLATE.to_owned(),
                }],
            })
            .expect("encode"));
        }
        if call.plugin_id == POLICY_PLUGIN {
            assert_eq!(
                call.operation,
                bcode_agent_profile::contract::OP_PREVIEW_TOOL_APPROVALS.as_str()
            );
            let bcode_agent_profile::contract::client::PreviewToolApprovalsRequest { request } =
                serde_json::from_value(call.payload).expect("preview request");
            // A policy whose agents ask before shell commands and file writes.
            let tools = ["filesystem.write", "shell.run"]
                .into_iter()
                .filter(|tool| {
                    request
                        .tool_allowlist
                        .as_ref()
                        .is_none_or(|allowed| allowed.iter().any(|allowed| allowed == tool))
                })
                .map(|tool| bcode_agent_profile::ToolApprovalPreview {
                    tool: tool.to_owned(),
                    likelihood: bcode_agent_profile::ToolApprovalLikelihood::Asks,
                    reason: "asks by rule".to_owned(),
                })
                .collect();
            return Ok(
                serde_json::to_value(bcode_agent_profile::PreviewToolApprovalsResponse {
                    agent_id: request.agent_id.unwrap_or_else(|| "build".to_owned()),
                    tools,
                })
                .expect("encode"),
            );
        }
        if call.plugin_id == SHELL_PLUGIN {
            return tokio::task::spawn_blocking(move || {
                bcode_workflow::testing::bridge_contract_call(&call, |payload| {
                    use bcode_workflow::models::contract::step::v1::WorkflowStep;
                    use bmux_plugin_sdk::author::{Call, Provides};
                    let provider = <dyn WorkflowStep as Provides<
                        bcode_shell_plugin::ShellPlugin,
                    >>::portable(
                        Arc::new(bcode_shell_plugin::ShellPlugin), Call::detached()
                    );
                    tokio::runtime::Handle::current()
                        .block_on(provider.dispatch_checked(&call.operation, &payload, None))
                        .map_err(|error| {
                            bcode_workflow::PluginCallError::Transport(error.to_string())
                        })
                })
            })
            .await
            .expect("join");
        }
        let runtime = linked_runtimes()
            .into_iter()
            .find(|runtime| runtime.plugin_id == call.plugin_id)
            .ok_or(bcode_workflow::PluginCallError::Unavailable(call.plugin_id))?;
        Ok(
            serde_json::to_value(bcode_workflow::plugin::runtime_description(
                runtime.runtime.as_ref(),
                None,
            ))
            .expect("encode"),
        )
    }
}

/// Registrations over `sessions` with the plugins in `disabled` disabled.
fn registrations(sessions: Arc<dyn AgentSessions>, disabled: &[&str]) -> RegistrationsFactory {
    let plugins = LinkedPlugins {
        disabled: disabled.iter().map(|plugin| (*plugin).to_owned()).collect(),
    };
    Box::new(move || {
        Box::pin(async move {
            let services: Arc<dyn bcode_workflow::PluginServices> = Arc::new(plugins);
            collect_registrations(
                &services,
                sessions,
                &linked_runtimes(),
                bcode_workflow::plugin::ContributionOptions::default(),
            )
            .await
        })
    })
}

/// Sessions that record every call and finish turns when told to.
#[derive(Default)]
struct FakeSessions {
    finish: AtomicBool,
    /// The first turn is lost: it never finishes and its session shows no work.
    lose_first_turn: AtomicBool,
    /// This daemon does not schedule the sessions: their activity is unknown.
    unscheduled: AtomicBool,
    /// Another live daemon owns the sessions: reading a turn's result is refused.
    elsewhere: AtomicBool,
    /// How the first turn ends instead of completing: `(reason, message)`.
    first_turn_fails: Mutex<Option<(String, String)>>,
    /// How many more operations fail before they reach a session, and with which code.
    passing_failures: Mutex<(u32, String)>,
    /// How many more admitted spawns and submissions lose their answer on the way back.
    lost_answers: AtomicU32,
    /// Submissions never reach their session, while everything else works.
    refuse_submissions: AtomicBool,
    /// How many more lookups come too early to find an admitted turn.
    late_admissions: AtomicU32,
    /// The sessions wait on a person for this.
    waiting_on: Mutex<Option<PersonWait>>,
    state: Mutex<FakeState>,
}

#[derive(Default, Clone)]
struct FakeState {
    /// Every `spawn_child` call: (parent, child).
    spawns: Vec<(String, String)>,
    created: Vec<String>,
    /// Admitted turns by idempotency key: (session, turn, prompt).
    turns: BTreeMap<String, (String, String, String)>,
    /// Every cancellation: (session, turn).
    cancelled: Vec<(String, Option<String>)>,
    /// Cancellations that kept the session's queued work.
    kept_queues: Vec<String>,
    /// Every fork: (source, fork).
    forks: Vec<(Value, String)>,
    /// Each admitted turn's interaction destination, by idempotency key.
    routes: BTreeMap<String, Option<String>>,
    /// Each admitted turn's pre-approved tools, by idempotency key.
    pre_approved: BTreeMap<String, Vec<String>>,
    /// The model selection each admitted turn acts with, by idempotency key.
    recipes: BTreeMap<String, Option<Box<bcode_session_models::SubmissionExecutionDescriptor>>>,
}

impl FakeSessions {
    fn state(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A copy of everything recorded so far.
    fn recorded(&self) -> FakeState {
        self.state().clone()
    }

    /// Fail the next `count` spawns, submissions and result reads with the transient `code`.
    fn fail_next(&self, count: u32, code: &str) {
        *self
            .passing_failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = (count, code.to_owned());
    }

    fn reachable(&self) -> Result<(), SessionError> {
        let mut failures = self
            .passing_failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if failures.0 == 0 {
            return Ok(());
        }
        failures.0 -= 1;
        Err(SessionError::transient(
            failures.1.clone(),
            "try again later",
        ))
    }

    /// The answer to an admission of `turn`, unless it is to be lost.
    fn answer(&self, turn: String) -> Result<String, SessionError> {
        if self
            .lost_answers
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok()
        {
            return Err(SessionError::transient(
                "session_transport_unavailable",
                "the answer was lost",
            ));
        }
        Ok(turn)
    }

    fn admit(&self, session: &str, request: &AgentTurnRequest) -> String {
        let mut state = self.state();
        state.recipes.insert(
            request.idempotency_key.clone(),
            request.execution.recipe.clone(),
        );
        let count = state.turns.len();
        state
            .routes
            .entry(request.idempotency_key.clone())
            .or_insert_with(|| request.interaction_destination.clone());
        state
            .pre_approved
            .entry(request.idempotency_key.clone())
            .or_insert_with(|| request.execution.pre_approved_tools.clone());
        state
            .turns
            .entry(request.idempotency_key.clone())
            .or_insert_with(|| {
                (
                    session.to_owned(),
                    format!("turn-{count}"),
                    request.prompt.clone(),
                )
            })
            .1
            .clone()
    }
}

#[async_trait]
impl AgentSessions for FakeSessions {
    async fn spawn_child(
        &self,
        parent: &str,
        child: &str,
        request: &AgentTurnRequest,
    ) -> Result<String, SessionError> {
        self.state()
            .spawns
            .push((parent.to_owned(), child.to_owned()));
        self.reachable()?;
        self.answer(self.admit(child, request))
    }

    async fn create_session(
        &self,
        _title: &str,
        _directory: &Path,
    ) -> Result<String, SessionError> {
        let mut state = self.state();
        let id = format!("session-{}", state.created.len());
        state.created.push(id.clone());
        drop(state);
        Ok(id)
    }

    async fn submit(
        &self,
        session: &str,
        request: &AgentTurnRequest,
    ) -> Result<String, SessionError> {
        self.reachable()?;
        if self.refuse_submissions.load(Ordering::SeqCst) {
            return Err(SessionError::transient("daemon_unavailable", "not reached"));
        }
        self.answer(self.admit(session, request))
    }

    async fn find_turn(
        &self,
        session: &str,
        idempotency_key: &str,
        _since: u64,
    ) -> Result<Option<String>, SessionError> {
        self.reachable()?;
        if self
            .late_admissions
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok()
        {
            return Ok(None);
        }
        Ok(self
            .state()
            .turns
            .get(idempotency_key)
            .filter(|(admitted_in, _, _)| admitted_in == session)
            .map(|(_, turn, _)| turn.clone()))
    }

    async fn turn_result(
        &self,
        session: &str,
        turn: &str,
    ) -> Result<Option<TurnResult>, SessionError> {
        self.reachable()?;
        let state = self.recorded();
        if state.cancelled.iter().any(|(cancelled, cancelled_turn)| {
            cancelled == session && cancelled_turn.as_deref().is_none_or(|t| t == turn)
        }) {
            return Ok(Some(TurnResult {
                outcome: TurnEnd::Cancelled,
                text: None,
                answer: None,
            }));
        }
        if self.elsewhere.load(Ordering::SeqCst) {
            return Err(SessionError::transient(
                crate::agent::sessions::SESSION_ACTIVE_ELSEWHERE,
                "another daemon owns the session",
            ));
        }
        if turn == "turn-0"
            && let Some((reason, message)) = self
                .first_turn_fails
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        {
            return Ok(Some(TurnResult {
                outcome: TurnEnd::Failed {
                    reason,
                    message: Some(message),
                },
                text: None,
                answer: None,
            }));
        }
        if !self.finish.load(Ordering::SeqCst)
            || (self.lose_first_turn.load(Ordering::SeqCst) && turn == "turn-0")
        {
            return Ok(None);
        }
        let prompt = state
            .turns
            .values()
            .find(|(_, admitted, _)| admitted == turn)
            .map_or_default(|(_, _, prompt)| prompt.clone());
        let text = format!("reviewed: {}", prompt.lines().next().unwrap_or(""));
        Ok(Some(TurnResult {
            outcome: TurnEnd::Completed,
            text: Some(text.clone()),
            answer: Some(text),
        }))
    }

    async fn activity(&self, _session: &str) -> Result<Activity, SessionError> {
        let waiting = *self
            .waiting_on
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(wait) = waiting {
            return Ok(Activity::WaitingOnPerson(wait));
        }
        Ok(if self.unscheduled.load(Ordering::SeqCst) {
            Activity::Unknown
        } else if self.lose_first_turn.load(Ordering::SeqCst) {
            Activity::Idle
        } else {
            Activity::Busy
        })
    }

    async fn cancel(
        &self,
        session: &str,
        turn: Option<&str>,
        clear_queue: bool,
    ) -> Result<(), SessionError> {
        let mut state = self.state();
        state
            .cancelled
            .push((session.to_owned(), turn.map(str::to_owned)));
        if !clear_queue {
            state.kept_queues.push(session.to_owned());
        }
        drop(state);
        Ok(())
    }

    async fn fork_source(&self, parent: &str) -> Result<Value, SessionError> {
        Ok(json!({ "parent": parent, "at": self.state().turns.len() }))
    }

    async fn fork(
        &self,
        source: &Value,
        _idempotency_key: &str,
        _title: &str,
    ) -> Result<String, SessionError> {
        let mut state = self.state();
        let fork = format!("fork-{}", state.forks.len());
        state.forks.push((source.clone(), fork.clone()));
        drop(state);
        Ok(fork)
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    workspace: PathBuf,
    sessions: Arc<FakeSessions>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = std::fs::canonicalize(dir.path()).expect("canonical");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(workspace.join(".bcode").join("workflows")).expect("workspace");
        Self {
            _dir: dir,
            root,
            workspace,
            sessions: Arc::new(FakeSessions::default()),
        }
    }

    /// Write `<name>.workflow.toml` into the workspace.
    fn definition(&self, name: &str, toml: &str) {
        std::fs::write(
            self.workspace
                .join(".bcode")
                .join("workflows")
                .join(format!("{name}.workflow.toml")),
            toml,
        )
        .expect("write definition");
    }

    fn config_dir(&self) -> PathBuf {
        self.root.join("config")
    }

    /// A host over the fixture's store; each call is a new daemon.
    fn host(&self, owner: &str) -> Arc<WorkflowHost> {
        self.host_with(owner, &[], |_| {})
    }

    /// A host over the fixture's store with the plugins in `disabled` disabled and its
    /// configuration adjusted by `configure`.
    fn host_with(
        &self,
        owner: &str,
        disabled: &[&str],
        configure: impl FnOnce(&mut WorkflowConfig),
    ) -> Arc<WorkflowHost> {
        let sessions: Arc<dyn AgentSessions> = self.sessions.clone();
        let store = self.root.join("store");
        let mut config = WorkflowConfig {
            start_delay_ms: 0,
            lease_ttl_ms: 2_000,
            state_dir: Some(store.clone()),
            ..WorkflowConfig::default()
        };
        configure(&mut config);
        Arc::new(
            WorkflowHost::start(HostOptions {
                config,
                storage: HostStorage::Directory(store),
                registrations: registrations(sessions, disabled),
                owner: OwnerId::from(owner),
                config_dir: Some(self.config_dir()),
                state_dir: Some(self.root.join("state")),
                autostart: Autostart::Always,
            })
            .expect("host"),
        )
    }

    fn start(&self, definition: &str) -> StartRunRequest {
        StartRunRequest {
            workspace: Some(self.workspace.to_string_lossy().into_owned()),
            ..StartRunRequest::new(definition, Value::Null)
        }
    }
}

fn client(host: &Arc<WorkflowHost>) -> WorkflowClient {
    WorkflowClient::new(Arc::new(InProcessService::new(Arc::clone(host))))
}

/// Follow `run` through the watch operation until `done` holds for a snapshot.
async fn watch_until(
    client: &WorkflowClient,
    run: &RunId,
    done: impl Fn(&RunSnapshot) -> bool,
) -> RunSnapshot {
    watch_within(client, run, Duration::from_secs(30), done).await
}

/// Like [`watch_until`], for at most `limit`.
async fn watch_within(
    client: &WorkflowClient,
    run: &RunId,
    limit: Duration,
    done: impl Fn(&RunSnapshot) -> bool,
) -> RunSnapshot {
    let deadline = Instant::now() + limit;
    let mut after = None;
    loop {
        assert!(
            Instant::now() < deadline,
            "run {run} did not get there in time"
        );
        let response = client
            .watch_run(&WatchRunRequest {
                run: run.clone(),
                after_seq: after,
                wait_ms: 1_000,
            })
            .await
            .expect("watch");
        if let Some(snapshot) = response.snapshot {
            if after.is_some() {
                assert!(
                    response
                        .commits
                        .iter()
                        .all(|commit| commit.seq > after.unwrap_or(0)),
                    "a watch returns only commits after its cursor"
                );
            }
            if done(&snapshot) {
                return *snapshot;
            }
        }
        after = Some(response.head_seq);
    }
}

fn agent_session(snapshot: &RunSnapshot, step: &str) -> Option<String> {
    snapshot
        .tasks
        .iter()
        .find(|task| {
            task.record
                .step_key
                .as_ref()
                .is_some_and(|key| key.as_str() == step)
        })
        .and_then(|task| task.child_session.clone())
}

const REVIEW: &str = r#"
name = "review"

[[steps]]
key = "review"
kind = "agent"
prompt = "Review the change."
"#;

#[tokio::test(flavor = "multi_thread")]
async fn a_toml_workflow_runs_shell_and_agent_steps_to_completion() {
    let fixture = Fixture::new();
    fixture.definition(
        "build-and-review",
        r#"
name = "build-and-review"
output_from = "{'build': steps.build.output.stdout, 'review': steps.review.output.text}"

[[steps]]
key = "build"
kind = "shell.exec"
config = { command = "printf built" }

[[steps]]
key = "review"
kind = "agent"
needs = "build"
prompt = "Review the build."
input = "{'stdout': steps.build.output.stdout}"
"#,
    );
    fixture.sessions.finish.store(true, Ordering::SeqCst);
    let host = fixture.host("daemon-a");
    let client = client(&host);
    let started = client
        .start(&fixture.start("build-and-review"))
        .await
        .expect("start");
    let snapshot = watch_until(&client, &started.run_id, |snapshot| {
        snapshot.summary.status.is_terminal()
    })
    .await;
    assert_eq!(
        snapshot.summary.status,
        RunStatus::Completed,
        "{:?}",
        snapshot.error
    );
    assert_eq!(
        snapshot.output,
        Some(json!({ "build": "built", "review": "reviewed: Review the build." }))
    );
    assert_eq!(
        agent_session(&snapshot, "review").as_deref(),
        Some("session-0")
    );
    let state = fixture.sessions.recorded();
    assert_eq!(state.created, vec!["session-0".to_owned()]);
    assert_eq!(state.turns.len(), 1);
    let (_, _, prompt) = state.turns.values().next().expect("a turn");
    assert!(prompt.contains("\"stdout\": \"built\""), "{prompt}");
}

/// A secret-free model selection, as a launching client records it.
fn recipe(model: &str) -> Box<bcode_session_models::SubmissionExecutionDescriptor> {
    Box::new(bcode_session_models::SubmissionExecutionDescriptor {
        version: 2,
        provider: "bcode.openai-compatible".into(),
        model: model.into(),
        reasoning: None,
        model_profile: Some("astra".into()),
        auth_profile: Some("openai".into()),
        config_identity: "0".repeat(64),
        account_reference: None,
        startup_selection: None,
        recovery_recipe: None,
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_turns_act_with_the_selection_the_run_was_started_with() {
    let fixture = Fixture::new();
    fixture.definition("review", REVIEW);
    fixture.sessions.finish.store(true, Ordering::SeqCst);
    let host = fixture.host("daemon-a");
    let client = client(&host);
    let with_selection = fixture
        .start("review")
        .with_execution_recipe(&recipe("gpt-6.3-astra"));
    let started = client.start(&with_selection).await.expect("start");
    let snapshot = watch_until(&client, &started.run_id, |snapshot| {
        snapshot.summary.status.is_terminal()
    })
    .await;
    assert_eq!(
        snapshot.summary.status,
        RunStatus::Completed,
        "{:?}",
        snapshot.error
    );
    let without = client.start(&fixture.start("review")).await.expect("start");
    watch_until(&client, &without.run_id, |snapshot| {
        snapshot.summary.status.is_terminal()
    })
    .await;
    let recipes = fixture.sessions.recorded().recipes;
    let of = |run: &RunId| {
        recipes
            .iter()
            .find(|(key, _)| key.starts_with(&format!("workflow/{run}/")))
            .map(|(_, recipe)| recipe.clone())
            .expect("the run admitted a turn")
    };
    assert_eq!(of(&started.run_id), Some(recipe("gpt-6.3-astra")));
    assert_eq!(
        of(&without.run_id),
        None,
        "without a selection the daemon's applies"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_step_reattaches_to_its_session_after_the_daemon_restarts() {
    let fixture = Fixture::new();
    fixture.definition("review", REVIEW);
    let parent = bcode_session_models::SessionId::new().to_string();
    let first = fixture.host("daemon-a");
    let run = client(&first)
        .start(&StartRunRequest {
            session: Some(parent.clone()),
            ..fixture.start("review")
        })
        .await
        .expect("start")
        .run_id;
    let running = watch_until(&client(&first), &run, |snapshot| {
        agent_session(snapshot, "review").is_some()
    })
    .await;
    let child = agent_session(&running, "review").expect("child session");
    first.stop();

    fixture.sessions.finish.store(true, Ordering::SeqCst);
    let second = fixture.host("daemon-b");
    let done = watch_until(&client(&second), &run, |snapshot| {
        snapshot.summary.status.is_terminal()
    })
    .await;
    assert_eq!(
        done.summary.status,
        RunStatus::Completed,
        "{:?}",
        done.error
    );
    assert_eq!(agent_session(&done, "review"), Some(child.clone()));
    let state = fixture.sessions.recorded();
    let children: BTreeSet<_> = state
        .spawns
        .iter()
        .map(|(_, child)| child.clone())
        .collect();
    assert_eq!(children, BTreeSet::from([child]), "one child session");
    assert!(state.spawns.iter().all(|(owner, _)| *owner == parent));
    assert_eq!(state.turns.len(), 1, "one admitted turn");
    assert_eq!(state.created, Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_gate_shows_its_question_and_takes_an_answer_after_the_daemon_restarts() {
    let fixture = Fixture::new();
    fixture.definition(
        "ask",
        r#"
name = "ask"
output_from = "steps.question.output.answer"

[[steps]]
key = "question"
kind = "wait"
signal = "clarification"
prompt = "'Which ' + input.thing + ' should it use?'"
schema = { type = "object", required = ["answer"], properties = { answer = { type = "string" } } }
"#,
    );
    let first = fixture.host("daemon-a");
    let run = client(&first)
        .start(&StartRunRequest {
            input: json!({ "thing": "database" }),
            ..fixture.start("ask")
        })
        .await
        .expect("start")
        .run_id;
    let waiting = watch_until(&client(&first), &run, |snapshot| !snapshot.gates.is_empty()).await;
    let gate = &waiting.gates[0];
    assert_eq!(
        gate.prompt.as_deref(),
        Some("Which database should it use?")
    );
    assert_eq!(waiting.summary.open_gates, 1);
    first.stop();

    let second = fixture.host("daemon-b");
    let client = client(&second);
    let reopened = watch_until(&client, &run, |snapshot| !snapshot.gates.is_empty()).await;
    assert_eq!(
        reopened.gates, waiting.gates,
        "the gate survives the restart"
    );
    let delivered = client
        .signal(&SignalRequest {
            target: SignalTarget {
                run: run.clone(),
                task: TaskTarget::Task(gate.task),
                key: gate.key.clone(),
            },
            value: json!({ "answer": "SQLite" }),
        })
        .await
        .expect("signal");
    assert_eq!(delivered.delivery, SignalDelivery::Delivered);
    let done = watch_until(&client, &run, |snapshot| {
        snapshot.summary.status.is_terminal()
    })
    .await;
    assert_eq!(done.output, Some(json!("SQLite")), "{:?}", done.error);
    assert_eq!(done.summary.open_gates, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_agent_turn_is_resumed_in_the_same_session() {
    let fixture = Fixture::new();
    fixture.definition("review", REVIEW);
    fixture
        .sessions
        .lose_first_turn
        .store(true, Ordering::SeqCst);
    fixture.sessions.finish.store(true, Ordering::SeqCst);
    let host = fixture.host("daemon-a");
    let client = client(&host);
    let run = client
        .start(&fixture.start("review"))
        .await
        .expect("start")
        .run_id;
    let done = watch_until(&client, &run, |snapshot| {
        snapshot.summary.status.is_terminal()
    })
    .await;
    assert_eq!(
        done.summary.status,
        RunStatus::Completed,
        "{:?}",
        done.error
    );
    let state = fixture.sessions.recorded();
    assert_eq!(state.created.len(), 1, "one session");
    let turns: Vec<_> = state.turns.values().cloned().collect();
    assert_eq!(turns.len(), 2, "the lost turn and its continuation");
    assert!(
        turns
            .iter()
            .all(|(session, _, _)| *session == state.created[0])
    );
    assert!(turns[1].2.contains("interrupted"), "{turns:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spawned_agent_routes_its_prompts_to_the_launching_session_on_every_turn() {
    let parent = bcode_session_models::SessionId::new().to_string();
    let fixture = Fixture::new();
    fixture
        .sessions
        .lose_first_turn
        .store(true, Ordering::SeqCst);
    fixture.sessions.finish.store(true, Ordering::SeqCst);
    let (_host, _run, done) = review_until(&fixture, Some(parent.clone()), REVIEW, |s| {
        s.summary.status.is_terminal()
    })
    .await;
    assert_eq!(
        done.summary.status,
        RunStatus::Completed,
        "{:?}",
        done.error
    );
    let state = fixture.sessions.recorded();
    assert_eq!(state.spawns.len(), 1, "one child of the launching session");
    assert_eq!(state.spawns[0].0, parent);
    assert_eq!(state.routes.len(), 2, "the lost turn and its continuation");
    assert!(
        state
            .routes
            .values()
            .all(|route| route.as_deref() == Some(parent.as_str())),
        "{:?}",
        state.routes
    );

    // Without a launching session there is nowhere to route to.
    let fixture = Fixture::new();
    fixture.sessions.finish.store(true, Ordering::SeqCst);
    let (_host, _run, done) =
        review_until(&fixture, None, REVIEW, |s| s.summary.status.is_terminal()).await;
    assert_eq!(done.summary.status, RunStatus::Completed);
    let state = fixture.sessions.recorded();
    assert_eq!(state.created.len(), 1);
    assert!(
        state.routes.values().all(Option::is_none),
        "{:?}",
        state.routes
    );

    // Forks and the shared session are not routed.
    for definition in [FORKED_REVIEW, SHARED_REVIEW] {
        let fixture = Fixture::new();
        fixture.sessions.finish.store(true, Ordering::SeqCst);
        let (_host, _run, done) = review_until(&fixture, Some(parent.clone()), definition, |s| {
            s.summary.status.is_terminal()
        })
        .await;
        assert_eq!(done.summary.status, RunStatus::Completed, "{definition}");
        let state = fixture.sessions.recorded();
        assert!(!state.routes.is_empty());
        assert!(
            state.routes.values().all(Option::is_none),
            "{:?}",
            state.routes
        );
    }
}

#[test]
fn a_child_memoed_before_routing_existed_is_resumed_without_a_route() {
    let record: bcode_workflow::models::TaskRecord = serde_json::from_value(json!({
        "run_id": "run-1",
        "id": 2,
        "kind": bcode_workflow::steps::AGENT_KIND,
        "version": 1,
        "input": {},
        "state": serde_json::to_value(bcode_workflow::models::TaskState::pending(Value::Null))
            .expect("state"),
        "created_at": 0,
        "revision": 1,
        "memos": {
            "session@0": { "id": "child", "parent": "launcher" },
            "turn@0": "t-0",
        },
    }))
    .expect("record");
    let session = crate::agent::memoed_session(&record).expect("memoed");
    assert_eq!(session.interaction_destination, None);
}

/// A run of `definition` (named `review`) under a fresh daemon, from `session` when given,
/// watched until `done` holds.
async fn review_until(
    fixture: &Fixture,
    session: Option<String>,
    definition: &str,
    done: impl Fn(&RunSnapshot) -> bool,
) -> (Arc<WorkflowHost>, RunId, RunSnapshot) {
    fixture.definition("review", definition);
    let host = fixture.host("daemon-a");
    let run = client(&host)
        .start(&StartRunRequest {
            session,
            ..fixture.start("review")
        })
        .await
        .expect("start")
        .run_id;
    let snapshot = watch_until(&client(&host), &run, done).await;
    (host, run, snapshot)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_in_a_session_this_daemon_does_not_schedule_is_never_continued() {
    let fixture = Fixture::new();
    fixture
        .sessions
        .lose_first_turn
        .store(true, Ordering::SeqCst);
    fixture.sessions.unscheduled.store(true, Ordering::SeqCst);
    fixture.sessions.finish.store(true, Ordering::SeqCst);
    let (host, run, _) = review_until(&fixture, None, REVIEW, |snapshot| {
        agent_session(snapshot, "review").is_some()
    })
    .await;
    // Long past the idle limit: another daemon may be running the turn, so the step waits.
    tokio::time::sleep(Duration::from_millis(7_000)).await;
    assert_eq!(
        fixture.sessions.recorded().turns.len(),
        1,
        "no continuation"
    );
    assert_eq!(fixture.sessions.recorded().cancelled, []);

    // Once another live daemon is known to own it, the step still only waits.
    fixture.sessions.elsewhere.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    let snapshot = client(&host).inspect(&run).await.expect("inspect");
    assert_eq!(
        snapshot.summary.status,
        RunStatus::Active,
        "{:?}",
        snapshot.error
    );
    assert_eq!(fixture.sessions.recorded().turns.len(), 1);

    // When this daemon schedules it and sees it idle, the lost turn is continued.
    fixture.sessions.elsewhere.store(false, Ordering::SeqCst);
    fixture.sessions.unscheduled.store(false, Ordering::SeqCst);
    let done = watch_until(&client(&host), &run, |snapshot| {
        snapshot.summary.status.is_terminal()
    })
    .await;
    assert_eq!(
        done.summary.status,
        RunStatus::Completed,
        "{:?}",
        done.error
    );
    assert_eq!(fixture.sessions.recorded().turns.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn interrupted_turns_resume_and_failed_turns_fail_by_class() {
    let cases = [
        (
            "error",
            format!(
                "{}: model turn turn-0",
                bcode_session_models::INTERRUPTED_TURN_MESSAGE
            ),
            None,
        ),
        (
            "error",
            "invalid request: bad schema".to_owned(),
            Some((
                "agent_failed",
                bcode_workflow::models::FailureClass::Terminal,
            )),
        ),
        (
            "provider_unavailable",
            "model provider unavailable".to_owned(),
            Some((
                "agent_provider_unavailable",
                bcode_workflow::models::FailureClass::Transient,
            )),
        ),
    ];
    for (reason, message, failure) in cases {
        let fixture = Fixture::new();
        *fixture
            .sessions
            .first_turn_fails
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((reason.to_owned(), message));
        fixture.sessions.finish.store(true, Ordering::SeqCst);
        let (_host, _run, done) = review_until(&fixture, None, REVIEW, |snapshot| {
            snapshot.summary.status.is_terminal()
        })
        .await;
        let turns = fixture.sessions.recorded().turns.len();
        match failure {
            None => {
                assert_eq!(
                    done.summary.status,
                    RunStatus::Completed,
                    "{:?}",
                    done.error
                );
                assert_eq!(turns, 2, "the interrupted turn was continued");
            }
            Some((code, class)) => {
                assert_eq!(done.summary.status, RunStatus::Failed);
                let error = step_error(&done, "review");
                assert_eq!((error.code.as_str(), error.class), (code, class));
                assert_eq!(turns, 1, "a failed turn is not repeated in the session");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_passing_problem_is_tried_again_without_a_second_child() {
    let parent = bcode_session_models::SessionId::new().to_string();
    // A busy account, then a lost answer to the spawn that did happen.
    let fixture = Fixture::new();
    fixture.sessions.finish.store(true, Ordering::SeqCst);
    fixture.sessions.fail_next(2, "session_spawn_account_busy");
    fixture.sessions.lost_answers.store(1, Ordering::SeqCst);
    let (_host, _run, done) = review_until(&fixture, Some(parent.clone()), REVIEW, |s| {
        s.summary.status.is_terminal()
    })
    .await;
    assert_eq!(
        done.summary.status,
        RunStatus::Completed,
        "{:?}",
        done.error
    );
    let state = fixture.sessions.recorded();
    assert_eq!(state.spawns.len(), 4);
    assert!(
        state.spawns.iter().all(|spawn| *spawn == state.spawns[0]),
        "every try names the same child: {:?}",
        state.spawns
    );
    assert_eq!(state.turns.len(), 1);

    // Neither a submission nor the poll of a running turn ends the step.
    let fixture = Fixture::new();
    fixture
        .sessions
        .fail_next(1, "session_transport_unavailable");
    let (host, run, _) = review_until(&fixture, None, REVIEW, |snapshot| {
        agent_session(snapshot, "review").is_some()
    })
    .await;
    fixture
        .sessions
        .fail_next(2, "session_transport_unavailable");
    fixture.sessions.finish.store(true, Ordering::SeqCst);
    let done = watch_until(&client(&host), &run, |s| s.summary.status.is_terminal()).await;
    assert_eq!(
        done.summary.status,
        RunStatus::Completed,
        "{:?}",
        done.error
    );
    let state = fixture.sessions.recorded();
    assert_eq!((state.created.len(), state.turns.len()), (1, 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_attempt_after_the_last_retry_keeps_the_child_and_its_turn() {
    let parent = bcode_session_models::SessionId::new().to_string();
    let fixture = Fixture::new();
    fixture.sessions.finish.store(true, Ordering::SeqCst);
    // The first attempt tries 13 times; the second loses one more answer.
    fixture.sessions.lost_answers.store(14, Ordering::SeqCst);
    let definition = format!("{REVIEW}retry = {{ max_attempts = 2 }}\n");
    let (host, run, _) = review_until(&fixture, Some(parent), &definition, |snapshot| {
        agent_session(snapshot, "review").is_some()
    })
    .await;
    // The retries of one attempt wait some 45 seconds in all.
    let done = watch_within(&client(&host), &run, Duration::from_secs(120), |snapshot| {
        snapshot.summary.status.is_terminal()
    })
    .await;
    assert_eq!(
        done.summary.status,
        RunStatus::Completed,
        "{:?}",
        done.error
    );
    let task = step_task(&done, "review");
    assert_eq!(task.record.attempt, 1, "the first attempt ran out of tries");
    let failed: Vec<u32> = task
        .failures
        .iter()
        .map(|failure| failure.attempt)
        .collect();
    assert_eq!(failed, [0], "the view shows the attempt that failed");
    let state = fixture.sessions.recorded();
    assert_eq!(state.spawns.len(), 15);
    assert!(
        state.spawns.iter().all(|spawn| *spawn == state.spawns[0]),
        "every try names the same child: {:?}",
        state.spawns
    );
    assert_eq!(state.turns.len(), 1, "one turn: {:?}", state.turns);
}

/// The task executing `step`.
fn step_task<'a>(snapshot: &'a RunSnapshot, step: &str) -> &'a TaskDetail {
    snapshot
        .tasks
        .iter()
        .find(|task| {
            task.record
                .step_key
                .as_ref()
                .is_some_and(|key| key.as_str() == step)
        })
        .expect("the step's task")
}

/// How the task executing `step` failed.
fn step_error(snapshot: &RunSnapshot, step: &str) -> bcode_workflow::models::TaskError {
    let task = step_task(snapshot, step);
    match task.record.terminal_outcome() {
        Some(
            bcode_workflow::models::TaskOutcome::Failed { error }
            | bcode_workflow::models::TaskOutcome::Faulted { error },
        ) => error.clone(),
        other => panic!("{step} did not fail: {other:?}"),
    }
}

const FORKED_REVIEW: &str = r#"
name = "review"

[[steps]]
key = "review"
kind = "agent"
prompt = "Review the change."
context = "fork"
"#;

const SHARED_REVIEW: &str = r#"
name = "review"

[[steps]]
key = "review"
kind = "agent"
prompt = "Review the change."
context = "shared"
"#;

#[tokio::test(flavor = "multi_thread")]
async fn fork_and_shared_agents_run_in_a_fork_or_the_calling_session() {
    let parent = bcode_session_models::SessionId::new().to_string();

    let fixture = Fixture::new();
    fixture.sessions.finish.store(true, Ordering::SeqCst);
    let (_host, _run, done) = review_until(&fixture, Some(parent.clone()), FORKED_REVIEW, |s| {
        s.summary.status.is_terminal()
    })
    .await;
    assert_eq!(
        done.summary.status,
        RunStatus::Completed,
        "{:?}",
        done.error
    );
    let state = fixture.sessions.recorded();
    assert_eq!(state.forks.len(), 1, "one fork");
    assert_eq!(state.forks[0].0["parent"], parent);
    assert_eq!(agent_session(&done, "review").as_deref(), Some("fork-0"));
    assert!(
        state
            .turns
            .values()
            .all(|(session, _, _)| session == "fork-0")
    );

    let fixture = Fixture::new();
    let (host, run, running) = review_until(&fixture, Some(parent.clone()), SHARED_REVIEW, |s| {
        agent_session(s, "review").is_some()
    })
    .await;
    assert_eq!(agent_session(&running, "review"), Some(parent.clone()));
    assert_eq!(fixture.sessions.recorded().spawns, []);
    client(&host)
        .abort(&AbortRequest {
            target: AbortTarget::Run { run: run.clone() },
            reason: None,
        })
        .await
        .expect("abort");
    watch_until(&client(&host), &run, |s| s.summary.status.is_terminal()).await;
    assert_eq!(
        fixture.sessions.recorded().kept_queues,
        std::slice::from_ref(&parent),
        "aborting a shared step cancels its own turn only"
    );

    let fixture = Fixture::new();
    let (_host, _run, done) = review_until(&fixture, None, FORKED_REVIEW, |s| {
        s.summary.status.is_terminal()
    })
    .await;
    assert_eq!(
        step_error(&done, "review").code,
        "agent_context_requires_session"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ending_a_shared_step_early_cancels_exactly_the_turn_it_may_have_started() {
    let parent = bcode_session_models::SessionId::new().to_string();
    let timed = format!("{SHARED_REVIEW}timeout = \"1s\"\n");
    // Whether the submission arrived before its answer was lost, whether the step's time-out ends
    // it instead of an abort, and how many lookups come before the admission shows.
    for (admitted, times_out, misses) in [
        (true, false, 0),
        (true, true, 0),
        (true, false, 1),
        (false, false, 0),
    ] {
        let case = format!("admitted: {admitted}, times out: {times_out}, misses: {misses}");
        let fixture = Fixture::new();
        fixture.sessions.lost_answers.store(1_000, Ordering::SeqCst);
        fixture
            .sessions
            .refuse_submissions
            .store(!admitted, Ordering::SeqCst);
        fixture
            .sessions
            .late_admissions
            .store(misses, Ordering::SeqCst);
        let definition = if times_out { &timed } else { SHARED_REVIEW };
        let (host, run, waiting) =
            review_until(&fixture, Some(parent.clone()), definition, |snapshot| {
                agent_session(snapshot, "review").is_some()
            })
            .await;
        assert_eq!(agent_session(&waiting, "review"), Some(parent.clone()));
        // The memo is committed before the submission, so wait for a try to have failed.
        watch_until(&client(&host), &run, |snapshot| {
            step_task(snapshot, "review")
                .record
                .state
                .checkpoint()
                .is_some_and(|checkpoint| checkpoint.get("retry").is_some())
        })
        .await;
        if !times_out {
            client(&host)
                .abort(&AbortRequest {
                    target: AbortTarget::Run { run: run.clone() },
                    reason: None,
                })
                .await
                .expect("abort");
        }
        let done = watch_until(&client(&host), &run, |s| s.summary.status.is_terminal()).await;
        let expected = if times_out {
            RunStatus::Failed
        } else {
            RunStatus::Aborted
        };
        assert_eq!(done.summary.status, expected, "{case}");
        let state = fixture.sessions.recorded();
        if admitted {
            assert_eq!(state.turns.len(), 1, "{case}");
            assert_eq!(
                state.cancelled,
                [(parent.clone(), Some("turn-0".to_owned()))],
                "{case}"
            );
            assert_eq!(state.kept_queues, std::slice::from_ref(&parent), "{case}");
        } else {
            assert_eq!(state.turns.len(), 0, "{case}");
            assert_eq!(
                state.cancelled,
                [],
                "{case}: the running work is not its own"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn aborting_a_run_cancels_its_agent() {
    let fixture = Fixture::new();
    fixture.definition("review", REVIEW);
    let host = fixture.host("daemon-a");
    let client = client(&host);
    let run = client
        .start(&fixture.start("review"))
        .await
        .expect("start")
        .run_id;
    let running = watch_until(&client, &run, |snapshot| {
        agent_session(snapshot, "review").is_some()
    })
    .await;
    let session = agent_session(&running, "review").expect("session");
    client
        .abort(&AbortRequest {
            target: AbortTarget::Run { run: run.clone() },
            reason: Some("enough".into()),
        })
        .await
        .expect("abort");
    let done = watch_until(&client, &run, |snapshot| {
        snapshot.summary.status.is_terminal()
    })
    .await;
    assert_eq!(done.summary.status, RunStatus::Aborted);
    assert!(
        fixture
            .sessions
            .recorded()
            .cancelled
            .iter()
            .any(|(cancelled, _)| *cancelled == session)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn signal_triggers_start_one_run_per_event_through_the_command_line() {
    let fixture = Fixture::new();
    let workflows = fixture.config_dir().join("workflows");
    std::fs::create_dir_all(&workflows).expect("config workflows");
    std::fs::write(
        workflows.join("on-deploy.workflow.toml"),
        r#"
name = "on-deploy"
output_from = "input"

[[triggers]]
kind = "signal"
name = "deploy"

[[steps]]
key = "settle"
kind = "sleep"
duration = "1ms"
"#,
    )
    .expect("write");
    let host = fixture.host("daemon-a");
    let client = client(&host);
    let deadline = Instant::now() + Duration::from_secs(10);
    while client.trigger_status().await.expect("status").is_empty() {
        assert!(
            Instant::now() < deadline,
            "the binding was never registered"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let emit = EmitTriggerEventRequest {
        target: "deploy".into(),
        event_id: Some("release-1".into()),
        payload: json!({ "version": 1 }),
    };
    let first = client.emit_trigger_event(&emit).await.expect("emit");
    let TriggerEventOutcome::Admitted { run_id } = &first.emitted[0].outcome else {
        panic!("{first:?}");
    };
    let again = client.emit_trigger_event(&emit).await.expect("emit again");
    assert_eq!(
        again.emitted[0].outcome,
        TriggerEventOutcome::Existing {
            run_id: run_id.clone()
        }
    );
    let done = watch_until(&client, run_id, |snapshot| {
        snapshot.summary.status.is_terminal()
    })
    .await;
    assert_eq!(done.output, Some(json!({ "version": 1 })));

    let cli_host = Arc::new(ServiceHost::new(
        client.clone(),
        ServiceHostOptions::default(),
        tokio::runtime::Handle::current(),
    ));
    let mut out = Vec::new();
    let mut err = Vec::new();
    let outcome = bcode_workflow_ui_cli::execute(
        Some(bcode_workflow_ui_cli::WorkflowsCommand::Signal {
            name: "deploy".into(),
            target: None,
            signal: None,
            json: Some(r#"{"version":2}"#.into()),
            event_id: Some("release-2".into()),
        }),
        cli_host,
        &mut out,
        &mut err,
    )
    .await;
    let out = String::from_utf8(out).expect("utf-8");
    assert_eq!(
        outcome,
        bcode_workflow_ui_cli::Outcome::Completed,
        "{}",
        String::from_utf8_lossy(&err)
    );
    assert!(
        out.starts_with("event release-2\non-deploy#deploy started run-"),
        "{out}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_catalog_and_validation_read_the_workspace() {
    let fixture = Fixture::new();
    fixture.definition("review", REVIEW);
    fixture.definition("broken", "name = \"broken\"\nsteps = 3\n");
    let host = fixture.host("daemon-a");
    let client = client(&host);
    let catalog = client
        .catalog(&CatalogRequest {
            workspace: Some(fixture.workspace.to_string_lossy().into_owned()),
        })
        .await
        .expect("catalog");
    let names: BTreeSet<_> = catalog
        .snapshot
        .entries()
        .iter()
        .map(|entry| (entry.name.clone(), entry.readiness.is_runnable()))
        .collect();
    assert!(names.contains(&("review".to_owned(), true)), "{names:?}");
    assert!(names.contains(&("broken".to_owned(), false)), "{names:?}");

    let workflows = fixture.workspace.join(".bcode").join("workflows");
    let valid = client
        .validate(&ValidateRequest {
            path: workflows
                .join("review.workflow.toml")
                .to_string_lossy()
                .into_owned(),
        })
        .await
        .expect("validate");
    assert!(valid.diagnostics.is_empty(), "{:?}", valid.diagnostics);
    let invalid = client
        .validate(&ValidateRequest {
            path: workflows
                .join("broken.workflow.toml")
                .to_string_lossy()
                .into_owned(),
        })
        .await
        .expect("validate");
    assert!(bcode_workflow::models::has_errors(&invalid.diagnostics));

    let missing = client.start(&fixture.start("nope")).await.unwrap_err();
    assert!(missing.is_rejection(), "{missing:?}");
    let relative = client
        .catalog(&CatalogRequest {
            workspace: Some("relative".to_owned()),
        })
        .await
        .unwrap_err();
    assert!(relative.is_rejection(), "{relative:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_save_writes_only_definition_files_in_their_own_format() {
    let fixture = Fixture::new();
    fixture.definition("review", REVIEW);
    let host = fixture.host("daemon-a");
    let client = client(&host);
    let workflows = fixture.workspace.join(".bcode").join("workflows");
    let package = workflows.join("tools");
    std::fs::create_dir_all(&package).expect("package");
    let member = "name: lint\nsteps: []\n";
    let others = [
        ("ship.workflow.js", "export default async () => 1;\n"),
        ("ship.workflow.lua", "return function() return 1 end\n"),
        ("notes.md", "keep me\n"),
        ("settings.toml", "theme = \"dark\"\n"),
        (
            "tools/workflow-package.yaml",
            "name: tools\nversion: 1.0.0\n",
        ),
        ("tools/broken.yaml", "name: broken\nsteps: 3\n"),
    ];
    for (name, text) in others {
        std::fs::write(workflows.join(name), text).expect("write");
    }
    std::fs::write(package.join("lint.yaml"), member).expect("write");

    let save = |path: Option<PathBuf>, name: &str| {
        let workflow = bcode_workflow::models::Workflow::new(name, Vec::new());
        SaveDefinitionRequest {
            path: path.map(|path| path.to_string_lossy().into_owned()),
            workspace: Some(fixture.workspace.to_string_lossy().into_owned()),
            workflow: serde_json::to_value(workflow).expect("json"),
        }
    };
    for (name, text) in others {
        let path = workflows.join(name);
        let refused = client
            .save_definition(&save(Some(path.clone()), "ship"))
            .await
            .unwrap_err();
        assert!(refused.is_rejection(), "{name}: {refused:?}");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            text,
            "{name}"
        );
    }
    let missing = workflows.join("new.txt");
    client
        .save_definition(&save(Some(missing.clone()), "ship"))
        .await
        .unwrap_err();
    assert!(!missing.exists());

    // What the editor does not show is not lost, and the refusal says what it is.
    let unknown = "name = \"x\"\nsteps = []\ntimeuot = 3\n";
    for (name, text, reason) in [
        ("tools/typo.toml", unknown, "timeuot"),
        ("typo.workflow.toml", unknown, "timeuot"),
        ("half.workflow.toml", "name = ", "syntax"),
    ] {
        let path = workflows.join(name);
        std::fs::write(&path, text).expect("write");
        let refused = client
            .save_definition(&save(Some(path.clone()), "x"))
            .await
            .unwrap_err();
        assert!(refused.is_rejection(), "{name}: {refused:?}");
        assert!(refused.message.contains(reason), "{name}: {refused:?}");
        assert!(
            !refused.message.contains("not a workflow definition file"),
            "{name}: {refused:?}"
        );
        assert_eq!(std::fs::read_to_string(&path).expect("read"), text);
    }

    // A package member keeps its format, and a workflow without a file gets one of its own.
    client
        .save_definition(&save(Some(package.join("lint.yaml")), "linted"))
        .await
        .expect("save a member");
    let saved = std::fs::read_to_string(package.join("lint.yaml")).expect("read");
    let document = bcode_workflow::representation::parse(&saved, Format::Yaml).expect("YAML");
    assert_eq!(document.workflow.name, "linted");
    let created = client
        .save_definition(&save(None, "fresh"))
        .await
        .expect("create");
    assert_eq!(
        PathBuf::from(created.path),
        workflows.join("fresh.workflow.toml")
    );
    let taken = client.save_definition(&save(None, "review")).await;
    assert!(taken.unwrap_err().is_rejection());
    assert_eq!(
        std::fs::read_to_string(workflows.join("review.workflow.toml")).expect("read"),
        REVIEW
    );
    let leftovers: Vec<_> = [&workflows, &package]
        .into_iter()
        .flat_map(|directory| std::fs::read_dir(directory).expect("list"))
        .map(|entry| entry.expect("entry").file_name())
        .filter(|name| name.to_string_lossy().starts_with(".saving"))
        .collect();
    assert_eq!(leftovers, Vec::<std::ffi::OsString>::new());
}

#[cfg(feature = "js-runtime")]
#[tokio::test(flavor = "multi_thread")]
async fn a_saved_definition_goes_on_following_its_script_files() {
    use bcode_workflow::models::{Body, ScriptStep, Step, StepKind, Workflow};

    const DEFINITION: &str = r#"
name = "linked"

[[steps]]
key = "one"
kind = "script"
runtime = "js"
entry = "one.js"

[[steps]]
key = "own"
kind = "script"
runtime = "js"
entry = "own.js"
source = "export default async () => 'inline';"

[[steps]]
key = "each"
kind = "map"
over = "[1, 2]"

[steps.body.step]
key = "inner"
kind = "script"
runtime = "js"
entry = "inner.js"
"#;
    const SCRIPT: &str = "export const outline = [{ key: 'a', kind: 'agent' }];\n\
                          export default async () => 'before';\n";
    fn script(step: &Step) -> &ScriptStep {
        match &step.kind {
            StepKind::Script(script) => script,
            StepKind::Map(map) => match &map.body {
                Body::Step(inner) => script(inner),
                Body::Block(block) => script(&block.steps[0]),
            },
            other => panic!("not a script: {other:?}"),
        }
    }

    let fixture = Fixture::new();
    fixture.definition("linked", DEFINITION);
    let workflows = fixture.workspace.join(".bcode").join("workflows");
    for name in ["one.js", "inner.js"] {
        std::fs::write(workflows.join(name), SCRIPT).expect("write");
    }
    let host = fixture.host("daemon-a");
    let client = client(&host);
    let request = CatalogRequest {
        workspace: Some(fixture.workspace.to_string_lossy().into_owned()),
    };
    let discovered = async || -> Workflow {
        let answer = client.catalog(&request).await.expect("catalog");
        let entry = answer.snapshot.entries();
        let entry = entry
            .iter()
            .find(|entry| entry.name == "linked")
            .expect("an entry");
        assert_eq!(entry.diagnostics, []);
        entry.workflow().expect("a definition")
    };
    let path = workflows.join("linked.workflow.toml");
    let save = async |path: Option<&PathBuf>, workflow: &Workflow| {
        let saved = client
            .save_definition(&SaveDefinitionRequest {
                path: path.map(|path| path.to_string_lossy().into_owned()),
                workspace: request.workspace.clone(),
                workflow: serde_json::to_value(workflow).expect("json"),
            })
            .await
            .expect("save");
        let text = std::fs::read_to_string(saved.path).expect("read");
        bcode_workflow::representation::parse(&text, Format::Toml)
            .expect("TOML")
            .workflow
    };

    // The editor gets the scripts' text, and a step it renamed is still the script's.
    let mut edited = discovered().await;
    assert_eq!(script(&edited.steps[0]).source.as_deref(), Some(SCRIPT));
    assert!(script(&edited.steps[0]).outline.is_some());
    edited.steps[0].key = "renamed".into();
    let saved = save(Some(&path), &edited).await;
    for step in [&saved.steps[0], &saved.steps[2]] {
        assert_eq!(script(step).source, None);
        assert_eq!(script(step).outline, None);
    }
    let inline = Some("export default async () => 'inline';");
    assert_eq!(script(&saved.steps[1]).source.as_deref(), inline);
    assert_eq!(discovered().await, edited, "the save changed nothing else");

    // A later edit of a script file takes effect.
    let after = "export default async () => 'after';\n";
    for name in ["one.js", "inner.js"] {
        std::fs::write(workflows.join(name), after).expect("write");
    }
    let changed = discovered().await;
    assert_eq!(changed.steps[0].key, "renamed");
    for step in [&changed.steps[0], &changed.steps[2]] {
        assert_eq!(script(step).source.as_deref(), Some(after));
        assert_eq!(script(step).outline, None);
    }
    assert_eq!(script(&changed.steps[1]).source.as_deref(), inline);

    // A new file elsewhere has no script beside it, so it keeps the text.
    let mut copy = changed;
    copy.name = "copy".into();
    let created = save(None, &copy).await;
    assert_eq!(script(&created.steps[0]).source.as_deref(), Some(after));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_save_replaces_the_file_whole_and_keeps_its_link_and_permissions() {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = Fixture::new();
    fixture.definition("review", REVIEW);
    let host = fixture.host("daemon-a");
    let workflows = fixture.workspace.join(".bcode").join("workflows");
    let link = workflows.join("review.workflow.toml");
    let real = fixture.root.join("shared.workflow.toml");
    std::fs::rename(&link, &real).expect("move");
    std::os::unix::fs::symlink(&real, &link).expect("link");
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).expect("mode");
    let mut reader = std::fs::File::open(&real).expect("open");

    let client = client(&host);
    let save = |name: &str| SaveDefinitionRequest {
        path: Some(link.to_string_lossy().into_owned()),
        workspace: None,
        workflow: serde_json::to_value(bcode_workflow::models::Workflow::new(name, Vec::new()))
            .expect("json"),
    };
    client
        .save_definition(&save("changed"))
        .await
        .expect("save");

    assert!(link.is_symlink());
    assert!(
        std::fs::read_to_string(&real)
            .expect("read")
            .contains("changed")
    );
    let mode = std::fs::metadata(&real).expect("metadata").permissions();
    assert_eq!(mode.mode() & 0o777, 0o640);
    let mut before = String::new();
    std::io::Read::read_to_string(&mut reader, &mut before).expect("read");
    assert_eq!(before, REVIEW, "a reader never sees a file half written");

    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o440)).expect("mode");
    let kept = std::fs::read_to_string(&real).expect("read");
    assert!(client.save_definition(&save("protected")).await.is_err());
    assert_eq!(std::fs::read_to_string(&real).expect("read"), kept);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_failed_keeps_telling_why() {
    let fixture = Fixture::new();
    // The store's directory cannot be made: a file is in its place.
    std::fs::write(fixture.root.join("store"), "in the way").expect("write");
    let host = fixture.host("daemon-a");
    let reason = |failure: bcode_workflow_ui::HostError| failure.message;
    let request = CatalogRequest { workspace: None };
    let first = reason(client(&host).catalog(&request).await.unwrap_err());
    assert!(first.contains("did not start"), "{first}");
    host.stop();
    let after = reason(client(&host).catalog(&request).await.unwrap_err());
    assert_eq!(after, first, "the end of its thread hides nothing");
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_templates_are_cataloged_and_run_with_params() {
    let fixture = Fixture::new();
    let host = fixture.host("daemon-a");
    let client = client(&host);
    let catalog = client
        .catalog(&CatalogRequest {
            workspace: Some(fixture.workspace.to_string_lossy().into_owned()),
        })
        .await
        .expect("catalog");
    let entry = catalog
        .snapshot
        .entries()
        .iter()
        .find(|entry| entry.name == "pause")
        .expect("the template is cataloged");
    assert!(entry.readiness.is_runnable(), "{:?}", entry.diagnostics);
    assert_eq!(
        entry.template.as_ref().map(|source| source.plugin.as_str()),
        Some(TEMPLATE_PLUGIN)
    );
    let started = client
        .start(&StartRunRequest {
            params: json!({ "ms": 5 }),
            ..fixture.start("pause")
        })
        .await
        .expect("start");
    let snapshot = watch_until(&client, &started.run_id, |snapshot| {
        snapshot.summary.status == RunStatus::Completed
    })
    .await;
    assert_eq!(snapshot.output, Some(json!(5)));

    let disabled = Fixture::new();
    let host = disabled.host_with("daemon-b", &[TEMPLATE_PLUGIN], |_| {});
    let catalog = client_of(&host, &disabled).await;
    assert!(
        catalog.iter().all(|name| name != "pause"),
        "a disabled plugin contributes no template: {catalog:?}"
    );
}

async fn client_of(host: &Arc<WorkflowHost>, fixture: &Fixture) -> Vec<String> {
    client(host)
        .catalog(&CatalogRequest {
            workspace: Some(fixture.workspace.to_string_lossy().into_owned()),
        })
        .await
        .expect("catalog")
        .snapshot
        .entries()
        .iter()
        .map(|entry| entry.name.clone())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_needing_a_disabled_plugins_step_is_refused_with_a_diagnostic() {
    let fixture = Fixture::new();
    fixture.definition(
        "build",
        r#"
name = "build"

[[steps]]
key = "build"
kind = "shell.exec"
config = { command = "printf built" }
"#,
    );
    let host = fixture.host_with("daemon-a", &[SHELL_PLUGIN], |_| {});
    let refused = client(&host)
        .start(&fixture.start("build"))
        .await
        .expect_err("refused");
    let message = refused.to_string();
    assert!(
        message.contains("shell.exec") && message.contains("no enabled plugin"),
        "{message}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn aborting_a_run_kills_its_running_shell_command() {
    let fixture = Fixture::new();
    let marker = fixture.workspace.join("finished");
    fixture.definition(
        "slow",
        &format!(
            r#"
name = "slow"

[[steps]]
key = "build"
kind = "shell.exec"
config = {{ command = "sleep 20; touch {}" }}
"#,
            marker.display()
        ),
    );
    let host = fixture.host("daemon-a");
    let client = client(&host);
    let started = client.start(&fixture.start("slow")).await.expect("start");
    let running = watch_until(&client, &started.run_id, |snapshot| {
        snapshot.tasks.iter().any(|task| {
            task.record
                .step_key
                .as_ref()
                .is_some_and(|key| key.as_str() == "build")
        })
    })
    .await;
    assert_eq!(running.summary.status, RunStatus::Active);
    let key = |snapshot: &RunSnapshot| {
        snapshot
            .tasks
            .iter()
            .find(|task| {
                task.record
                    .step_key
                    .as_ref()
                    .is_some_and(|key| key.as_str() == "build")
            })
            .map(|task| {
                format!(
                    "{}/{}",
                    started.run_id,
                    bcode_workflow::models::task_label(task.record.id)
                )
            })
            .expect("build task")
    };
    let job = key(&running);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !bcode_shell_plugin::workflow_step::jobs().is_running(&job) {
        assert!(Instant::now() < deadline, "the command never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let aborted_at = Instant::now();
    client
        .abort(&AbortRequest {
            target: AbortTarget::Run {
                run: started.run_id.clone(),
            },
            reason: Some("stop".into()),
        })
        .await
        .expect("abort");
    let ended = watch_until(&client, &started.run_id, |snapshot| {
        snapshot.summary.status.is_terminal()
    })
    .await;
    assert_eq!(ended.summary.status, RunStatus::Aborted);
    assert!(
        aborted_at.elapsed() < Duration::from_secs(10),
        "the abort did not wait for the command"
    );
    assert!(!bcode_shell_plugin::workflow_step::jobs().is_running(&job));
}

#[cfg(feature = "js-runtime")]
#[tokio::test(flavor = "multi_thread")]
async fn disabling_a_runtime_plugin_reports_its_scripts_as_runtime_disabled() {
    let fixture = Fixture::new();
    std::fs::write(
        fixture
            .workspace
            .join(".bcode")
            .join("workflows")
            .join("hello.workflow.js"),
        "export default async function (wf, input) { return input; }\n",
    )
    .expect("write script");
    let catalog_with = |host: Arc<WorkflowHost>| {
        let workspace = fixture.workspace.clone();
        async move {
            client(&host)
                .catalog(&CatalogRequest {
                    workspace: Some(workspace.to_string_lossy().into_owned()),
                })
                .await
                .expect("catalog")
        }
    };
    let entry_codes = |catalog: &bcode_workflow_plugin_models::CatalogResponse| {
        catalog
            .snapshot
            .entries()
            .iter()
            .find(|entry| entry.name == "hello")
            .map(|entry| {
                entry
                    .diagnostics
                    .iter()
                    .map(|diagnostic| diagnostic.code.clone())
                    .collect::<Vec<_>>()
            })
    };

    let enabled = catalog_with(fixture.host("daemon-a")).await;
    let codes = entry_codes(&enabled).expect("the script is cataloged");
    assert!(
        !codes
            .iter()
            .any(|code| code == bcode_workflow::plugin::RUNTIME_DISABLED),
        "{codes:?}"
    );

    let disabled =
        catalog_with(fixture.host_with("daemon-b", &[bcode_workflow_js_plugin::PLUGIN_ID], |_| {}))
            .await;
    let codes = entry_codes(&disabled).expect("the script is still cataloged");
    assert!(
        codes
            .iter()
            .any(|code| code == bcode_workflow::plugin::RUNTIME_DISABLED),
        "{codes:?}"
    );
}

/// Send one webhook request to `addr` and return the status code.
async fn post_webhook(addr: std::net::SocketAddr, path: &str, token: &str, body: &str) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nAuthorization: Bearer \
         {token}\r\nX-Delivery-Id: delivery-1\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut response = String::new();
    stream.read_to_string(&mut response).await.expect("read");
    response
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .expect("status")
}

#[tokio::test(flavor = "multi_thread")]
async fn the_configured_webhook_listener_admits_runs_and_stops_with_the_host() {
    let fixture = Fixture::new();
    let workflows = fixture.config_dir().join("workflows");
    std::fs::create_dir_all(&workflows).expect("config workflows");
    std::fs::write(
        workflows.join("on-push.workflow.toml"),
        r#"
name = "on-push"
output_from = "input"

[[triggers]]
name = "push"
kind = "signal"
config = { webhook = true }
input = "event.body"

[[steps]]
key = "settle"
kind = "sleep"
duration = "1ms"
"#,
    )
    .expect("write");
    let host = fixture.host_with("daemon-a", &[], |config| {
        config.webhook.enabled = true;
        config.webhook.bind = "127.0.0.1:0".into();
        config.webhook.token = Some("secret".into());
    });
    let client = client(&host);
    let deadline = Instant::now() + Duration::from_secs(10);
    while client.trigger_status().await.expect("status").is_empty() {
        assert!(
            Instant::now() < deadline,
            "the binding was never registered"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let addr = host.webhook_addr().expect("the listener is running");
    assert!(addr.ip().is_loopback());

    assert_eq!(
        post_webhook(addr, "/webhooks/push", "wrong", "{}").await,
        401,
        "a request without the token is refused"
    );
    let status = post_webhook(addr, "/webhooks/push", "secret", r#"{"ref":"main"}"#).await;
    assert!((200..300).contains(&status), "{status}");
    let runs = client
        .list_runs(&bcode_workflow_plugin_models::ListRunsRequest::default())
        .await
        .expect("runs")
        .list
        .runs;
    assert_eq!(runs.len(), 1, "{runs:?}");
    let done = watch_until(&client, &runs[0].run_id, |snapshot| {
        snapshot.summary.status.is_terminal()
    })
    .await;
    assert_eq!(done.output, Some(json!({ "ref": "main" })));

    host.stop();
    assert_eq!(host.webhook_addr(), None);
    assert!(
        tokio::net::TcpStream::connect(addr).await.is_err(),
        "the listener stops with the host"
    );
}

mod completion;
#[cfg(feature = "tui")]
mod surface;
mod tools;

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_step_waiting_on_a_person_is_reported_until_the_wait_ends() {
    let fixture = Fixture::new();
    fixture.definition("review", REVIEW);
    *fixture.sessions.waiting_on.lock().unwrap() = Some(PersonWait::Permission);
    let host = fixture.host("daemon-a");
    let client = client(&host);
    let run = client
        .start(&fixture.start("review"))
        .await
        .expect("start")
        .run_id;
    let blocked = watch_until(&client, &run, |snapshot| {
        snapshot.summary.blocked_on_person == 1
    })
    .await;
    let task = blocked
        .tasks
        .iter()
        .find(|task| {
            task.record
                .step_key
                .as_ref()
                .is_some_and(|key| key.as_str() == "review")
        })
        .expect("the agent task");
    assert_eq!(task.waiting_on, Some(PersonWait::Permission));
    assert_eq!(
        task.record.status(),
        bcode_workflow::models::TaskStatus::Sleeping,
        "the task's status is unchanged: it polls as for any running turn"
    );
    assert_eq!(blocked.summary.status, RunStatus::Active);
    let listed = client
        .list_runs(&bcode_workflow_plugin_models::ListRunsRequest::default())
        .await
        .expect("list");
    assert_eq!(
        listed
            .list
            .runs
            .iter()
            .find(|summary| summary.run_id == run)
            .map(|summary| summary.blocked_on_person),
        Some(1),
        "the run list counts it"
    );

    // The wait ends: the annotation clears at the next poll, then the turn finishes.
    *fixture.sessions.waiting_on.lock().unwrap() = None;
    let cleared = watch_until(&client, &run, |snapshot| {
        snapshot.summary.blocked_on_person == 0
    })
    .await;
    assert!(cleared.tasks.iter().all(|task| task.waiting_on.is_none()));
    fixture.sessions.finish.store(true, Ordering::SeqCst);
    let done = watch_until(&client, &run, |snapshot| {
        snapshot.summary.status.is_terminal()
    })
    .await;
    assert_eq!(
        done.summary.status,
        RunStatus::Completed,
        "{:?}",
        done.error
    );
    assert_eq!(done.summary.blocked_on_person, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn pre_approved_tools_reach_every_agent_turn_of_their_run_across_a_restart() {
    let fixture = Fixture::new();
    fixture.definition("review", REVIEW);
    fixture
        .sessions
        .lose_first_turn
        .store(true, Ordering::SeqCst);
    let parent = bcode_session_models::SessionId::new().to_string();
    let granted = vec!["shell.run".to_owned(), "filesystem.write".to_owned()];
    let first = fixture.host("daemon-a");
    let run = client(&first)
        .start(&StartRunRequest {
            session: Some(parent.clone()),
            pre_approved_tools: granted.clone(),
            ..fixture.start("review")
        })
        .await
        .expect("start")
        .run_id;
    let running = watch_until(&client(&first), &run, |snapshot| {
        agent_session(snapshot, "review").is_some()
    })
    .await;
    assert_eq!(
        running.summary.pre_approved_tools, granted,
        "the run shows its pre-approvals"
    );
    first.stop();

    // The next daemon reads the pre-approval from the run's durable record: the continuation
    // turn it admits for the lost one carries exactly the same list.
    fixture.sessions.finish.store(true, Ordering::SeqCst);
    let second = fixture.host("daemon-b");
    let done = watch_until(&client(&second), &run, |snapshot| {
        snapshot.summary.status.is_terminal()
    })
    .await;
    assert_eq!(
        done.summary.status,
        RunStatus::Completed,
        "{:?}",
        done.error
    );
    assert_eq!(done.summary.pre_approved_tools, granted);
    let state = fixture.sessions.recorded();
    assert_eq!(
        state.pre_approved.len(),
        2,
        "the lost turn and its continuation"
    );
    assert!(
        state.pre_approved.values().all(|tools| *tools == granted),
        "{:?}",
        state.pre_approved
    );

    // Another run, launched without a pre-approval, gains nothing from the first.
    let other = client(&second)
        .start(&StartRunRequest {
            session: Some(parent),
            ..fixture.start("review")
        })
        .await
        .expect("start")
        .run_id;
    let done = watch_until(&client(&second), &other, |snapshot| {
        snapshot.summary.status.is_terminal()
    })
    .await;
    assert_eq!(done.summary.pre_approved_tools, Vec::<String>::new());
    let state = fixture.sessions.recorded();
    let other_turns: Vec<_> = state
        .pre_approved
        .iter()
        .filter(|(key, _)| key.contains(other.as_str()))
        .collect();
    assert_ne!(other_turns.len(), 0);
    assert!(
        other_turns.iter().all(|(_, tools)| tools.is_empty()),
        "{other_turns:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pre_approval_must_name_exact_tools() {
    let fixture = Fixture::new();
    fixture.definition("review", REVIEW);
    let host = fixture.host("daemon-a");
    for invalid in [vec!["shell.*".to_owned()], vec![String::new()]] {
        let refused = client(&host)
            .start(&StartRunRequest {
                pre_approved_tools: invalid,
                ..fixture.start("review")
            })
            .await;
        assert!(refused.is_err(), "{refused:?}");
    }
    let listed = client(&host)
        .list_runs(&bcode_workflow_plugin_models::ListRunsRequest::default())
        .await
        .expect("runs");
    assert_eq!(listed.list.runs.len(), 0, "nothing was admitted");
}

#[test]
fn a_run_recorded_before_pre_approvals_existed_has_none() {
    let record: bcode_workflow::models::RunRecord = serde_json::from_value(json!({
        "id": "run-1",
        "definition": { "name": "review", "hash": "abc" },
        "status": "active",
        "root_task": 1,
        "root_run": "run-1",
        "depth": 0,
        "policy": {},
        "head_seq": 3,
        "created_at": 0,
    }))
    .expect("an old run record decodes");
    assert_eq!(record.pre_approved_tools, Vec::<String>::new());
    let encoded = serde_json::to_value(&record).expect("encode");
    assert!(encoded.get("pre_approved_tools").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_approval_preview_names_each_agent_and_the_tools_it_will_ask_about() {
    let fixture = Fixture::new();
    fixture.definition(
        "pipeline",
        r#"
name = "pipeline"

[[steps]]
key = "plan"
kind = "agent"
prompt = "Plan."
profile = "plan"
tools = { allow = ["filesystem.read", "shell.run"] }

[[steps]]
key = "build"
kind = "agent"
needs = "plan"
prompt = "Build."

[[steps]]
key = "review"
kind = "agent"
needs = "build"
prompt = "Review."
"#,
    );
    let host = fixture.host("daemon-a");
    let preview: bcode_workflow_plugin_models::approvals::ApprovalPreview = client(&host)
        .preview_approvals(
            &bcode_workflow_plugin_models::approvals::PreviewApprovalsRequest {
                definition: "pipeline".to_owned(),
                workspace: Some(fixture.workspace.to_string_lossy().into_owned()),
            },
        )
        .await
        .expect("preview");
    assert_eq!(preview.agents.len(), 2, "{preview:?}");
    assert_eq!(preview.agents[0].steps, vec!["plan"]);
    assert_eq!(preview.agents[0].profile.as_deref(), Some("plan"));
    assert_eq!(
        preview.agents[0]
            .tools
            .iter()
            .map(|tool| tool.tool.as_str())
            .collect::<Vec<_>>(),
        vec!["shell.run"],
        "the step's allowlist narrows what it can ask about"
    );
    assert_eq!(preview.agents[1].steps, vec!["build", "review"]);
    assert_eq!(preview.tools(), vec!["filesystem.write", "shell.run"]);
    assert!(!preview.dynamic_agents);
    assert!(preview.notes.is_empty(), "{:?}", preview.notes);
    // Previewing admits and stores nothing.
    let stored = host
        .engine()
        .expect("engine")
        .reader()
        .latest_definition("pipeline")
        .await
        .expect("read");
    assert_eq!(stored, None);
    let listed = client(&host)
        .list_runs(&bcode_workflow_plugin_models::ListRunsRequest::default())
        .await
        .expect("runs");
    assert_eq!(listed.list.runs.len(), 0);
}
