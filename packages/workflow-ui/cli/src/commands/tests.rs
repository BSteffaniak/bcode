use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bcode_workflow_ui::models::{
    Catalog, CatalogEntry, DefinitionRef, Diagnostic, DiscoveryRoot, GraphNode, NodeStatus,
    Readiness, RootKind, RunGraph, RunId, RunStatus, SignalDelivery, SignalKey, StepKey, TaskId,
    TaskTree, Timestamp, TriggerEventOutcome, TriggerEventSummary, TriggerHealth, TriggerStatus,
    Workflow, outline,
};
use bcode_workflow_ui::ui_models::{
    AbortTarget, CatalogSnapshot, FeedState, PersonRequest, PersonRequestKind, PersonWait,
    RetryTarget, RunList, RunSnapshot, RunSummary, SignalTarget, StartRun, TaskDetail, TaskTarget,
};
use bcode_workflow_ui::{
    ComponentTheme, Feed, FeedEvent, HostError, HostFuture, HostTask, WorkflowUiHost,
};
use clap::Parser;
use serde_json::{Value, json};

use crate::{Outcome, WorkflowCliHost, WorkflowsArgs, WorkflowsCommand, execute};

fn snapshot(run: &str, status: RunStatus, step: NodeStatus) -> RunSnapshot {
    let run_id = RunId::from(run);
    RunSnapshot {
        summary: RunSummary {
            run_id: run_id.clone(),
            definition: DefinitionRef::new("ship", "abc"),
            status,
            created_at: Timestamp(0),
            ended_at: None,
            open_gates: 0,
            failed_tasks: 0,
            blocked_on_person: 0,
            session: None,
            parent: None,
            working_directory: None,
            pre_approved_tools: Vec::new(),
        },
        graph: RunGraph {
            run_id: run_id.clone(),
            seq: 1,
            nodes: vec![GraphNode {
                step_key: StepKey::from("build"),
                label: "build".into(),
                kind: "sleep".into(),
                status: step,
                task: Some(TaskId(2)),
                cluster: None,
                restarts: 0,
                attempt: 0,
                abort_requested: false,
            }],
            edges: Vec::new(),
            clusters: Vec::new(),
        },
        tree: TaskTree {
            run_id,
            seq: 1,
            root: None,
        },
        tasks: Vec::new(),
        gates: Vec::new(),
        outputs: Vec::new(),
        definition: None,
        input: Value::Null,
        output: None,
        error: None,
    }
}

#[derive(Default)]
struct Calls {
    started: Vec<StartRun>,
    signals: Vec<(SignalTarget, Value)>,
    aborts: Vec<AbortTarget>,
    emitted: Vec<(String, Option<String>, Value)>,
}

struct FakeHost {
    /// Snapshots each run's feed sends, in order.
    runs: Vec<(String, Vec<RunSnapshot>)>,
    /// The next feed of any run, instead of `runs`.
    feed: Mutex<Option<Feed<RunSnapshot>>>,
    /// The bindings `triggers` lists.
    triggers: Mutex<Option<Vec<TriggerStatus>>>,
    calls: Mutex<Calls>,
}

impl FakeHost {
    fn new(runs: Vec<(String, Vec<RunSnapshot>)>) -> Arc<Self> {
        Arc::new(Self {
            runs,
            feed: Mutex::new(None),
            triggers: Mutex::new(None),
            calls: Mutex::new(Calls::default()),
        })
    }
}

fn feed<T: Send + 'static>(events: Vec<FeedEvent<T>>) -> Feed<T> {
    let (sender, feed) = Feed::channel(events.len().max(1));
    for event in events {
        let _ = sender.try_send(event);
    }
    feed
}

impl WorkflowUiHost for FakeHost {
    fn theme(&self) -> ComponentTheme {
        ComponentTheme::default()
    }

    fn subscribe_catalog(&self) -> Result<Feed<CatalogSnapshot>, HostError> {
        let definition = Workflow::new("ship", Vec::new());
        let entry = CatalogEntry {
            name: definition.name.clone(),
            path: Some("/w/workflows/ship.workflow.toml".to_owned()),
            format: None,
            language: None,
            tier: 1,
            package: None,
            template: None,
            hash: None,
            readiness: Readiness::Ready,
            diagnostics: Vec::new(),
            outline: Some(outline(&definition)),
            definition: bcode_workflow_ui::models::definition_json(&definition),
        };
        let snapshot = CatalogSnapshot::new(Catalog {
            entries: vec![entry],
            ..Catalog::default()
        })
        .with_roots(vec![DiscoveryRoot {
            path: "/w/workflows".to_owned(),
            kind: RootKind::Workspace,
            tier: 1,
        }]);
        Ok(feed(vec![FeedEvent::Snapshot(snapshot)]))
    }

    fn subscribe_runs(&self) -> Result<Feed<RunList>, HostError> {
        Ok(feed(vec![FeedEvent::Snapshot(RunList::default())]))
    }

    fn subscribe_run(&self, run: RunId) -> Result<Feed<RunSnapshot>, HostError> {
        let scripted = self.feed.lock().unwrap().take();
        if let Some(feed) = scripted {
            return Ok(feed);
        }
        let snapshots = self
            .runs
            .iter()
            .find(|(id, _)| id == run.as_str())
            .map(|(_, snapshots)| snapshots.clone())
            .ok_or_else(|| HostError::rejected(format!("no run {run}")))?;
        Ok(feed(
            snapshots.into_iter().map(FeedEvent::Snapshot).collect(),
        ))
    }

    fn start_run(&self, request: StartRun) -> HostFuture<RunId> {
        let rejected = request.definition == "missing";
        self.calls.lock().unwrap().started.push(request);
        Box::pin(async move {
            if rejected {
                Err(HostError::rejected("no definition named missing"))
            } else {
                Ok(RunId::from("r1"))
            }
        })
    }

    fn abort(&self, target: AbortTarget, _reason: Option<String>) -> HostFuture<()> {
        self.calls.lock().unwrap().aborts.push(target);
        Box::pin(async { Ok(()) })
    }

    fn signal(&self, target: SignalTarget, value: Value) -> HostFuture<SignalDelivery> {
        self.calls.lock().unwrap().signals.push((target, value));
        Box::pin(async { Ok(SignalDelivery::Delivered) })
    }

    fn retry(&self, _target: RetryTarget) -> HostFuture<RunId> {
        Box::pin(async { Err(HostError::failed("unsupported")) })
    }

    fn detach(&self, _run: RunId) -> HostFuture<()> {
        Box::pin(async { Ok(()) })
    }

    fn open_session(&self, _session_id: String) -> HostFuture<()> {
        Box::pin(async { Ok(()) })
    }

    fn person_requests(&self, session_id: String) -> HostFuture<Vec<PersonRequest>> {
        Box::pin(async move {
            Ok(vec![PersonRequest {
                id: "perm:p-1".into(),
                source_id: "p-1".into(),
                kind: PersonRequestKind::Permission,
                session_id,
                summary: "workflow.spawn: review".into(),
                can_remember: true,
                commands: vec![
                    "bcode inbox approve perm:p-1".into(),
                    "bcode inbox approve perm:p-1 --remember".into(),
                    "bcode inbox deny perm:p-1".into(),
                    "bcode inbox open perm:p-1".into(),
                ],
            }])
        })
    }

    fn save_definition(&self, _path: Option<PathBuf>, _workflow: Workflow) -> HostFuture<PathBuf> {
        Box::pin(async { Err(HostError::failed("unsupported")) })
    }

    fn copy_to_clipboard(&self, _text: &str) -> Result<(), HostError> {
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

impl WorkflowCliHost for FakeHost {
    fn trigger_status(&self) -> HostFuture<Vec<TriggerStatus>> {
        let triggers = self.triggers.lock().unwrap().clone();
        Box::pin(async { triggers.ok_or_else(|| HostError::failed("this host has no triggers")) })
    }

    fn preview_approvals(
        &self,
        _definition: String,
    ) -> HostFuture<bcode_workflow_ui::ui_models::approvals::ApprovalPreview> {
        use bcode_workflow_ui::ui_models::approvals::{
            AgentApprovals, ApprovalLikelihood, ApprovalPreview, ApprovalTool,
        };
        Box::pin(async {
            Ok(ApprovalPreview {
                agents: vec![AgentApprovals {
                    steps: vec!["build".into()],
                    profile: None,
                    tool_allowlist: None,
                    tools: vec![
                        ApprovalTool {
                            tool: "filesystem.write".into(),
                            likelihood: ApprovalLikelihood::Asks,
                            reason: "asks before file writes no rule allows".into(),
                        },
                        ApprovalTool {
                            tool: "shell.run".into(),
                            likelihood: ApprovalLikelihood::Asks,
                            reason: "asks before shell commands no rule allows".into(),
                        },
                    ],
                }],
                dynamic_agents: false,
                notes: Vec::new(),
            })
        })
    }

    fn emit_signal(
        &self,
        target: String,
        event_id: Option<String>,
        payload: Value,
    ) -> HostFuture<crate::EmittedSignal> {
        self.calls
            .lock()
            .unwrap()
            .emitted
            .push((target.clone(), event_id.clone(), payload));
        Box::pin(async move {
            Ok(crate::EmittedSignal {
                event_id: event_id.unwrap_or_else(|| "generated".into()),
                emitted: vec![crate::EmittedBinding {
                    binding: bcode_workflow_ui::models::BindingId::new(
                        &format!("on-{target}"),
                        &target,
                    )
                    .to_string(),
                    outcome: if target == "refused" {
                        bcode_workflow_ui::models::TriggerEventOutcome::Rejected {
                            reason: "bad input".into(),
                        }
                    } else {
                        bcode_workflow_ui::models::TriggerEventOutcome::Admitted {
                            run_id: RunId::from("r42"),
                        }
                    },
                }],
            })
        })
    }

    fn validate(&self, path: PathBuf) -> HostFuture<Vec<Diagnostic>> {
        Box::pin(async move {
            if path.ends_with("broken.toml") {
                Ok(vec![
                    Diagnostic::error("unknown_step_kind", "unknown step kind")
                        .at_step("build")
                        .on_field("kind"),
                ])
            } else {
                Ok(Vec::new())
            }
        })
    }
}

fn parse(args: &[&str]) -> WorkflowsCommand {
    let mut command_line = vec!["bcode-workflows"];
    command_line.extend_from_slice(args);
    WorkflowsArgs::try_parse_from(command_line)
        .expect("arguments parse")
        .command
        .expect("a subcommand")
}

async fn exec(host: &Arc<FakeHost>, args: &[&str]) -> (Outcome, String, String) {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let outcome = Box::pin(execute(Some(parse(args)), host.clone(), &mut out, &mut err)).await;
    (
        outcome,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

#[tokio::test]
async fn headless_wait_exits_with_the_runs_outcome() {
    for (status, outcome) in [
        (RunStatus::Completed, Outcome::Completed),
        (RunStatus::Failed, Outcome::Failed),
        (RunStatus::Faulted, Outcome::Failed),
        (RunStatus::Aborted, Outcome::Aborted),
    ] {
        let host = FakeHost::new(vec![(
            "r1".into(),
            vec![
                snapshot("r1", RunStatus::Active, NodeStatus::Running),
                snapshot("r1", status, NodeStatus::Completed),
            ],
        )]);
        let (got, out, err) = exec(
            &host,
            &[
                "run",
                "ship",
                "--input",
                "{\"n\": 1}",
                "--wait",
                "--headless",
                "--json",
            ],
        )
        .await;
        assert_eq!(got, outcome, "{status:?}");
        assert_eq!(got.code(), outcome.code());
        assert!(err.is_empty(), "headless prints no progress: {err}");
        let printed: Value = serde_json::from_str(&out).expect("JSON snapshot");
        assert_eq!(printed["summary"]["status"], json!(status.as_str()));
        let calls = host.calls.lock().unwrap();
        assert_eq!(calls.started[0].definition, "ship");
        assert_eq!(calls.started[0].input, json!({"n": 1}));
    }
}

#[tokio::test]
async fn usage_and_infrastructure_failures_have_their_own_codes() {
    let host = FakeHost::new(Vec::new());
    let (outcome, _, err) = exec(&host, &["run", "ship", "--input", "{oops"]).await;
    assert_eq!(outcome.code(), 3);
    assert!(err.contains("not JSON"), "{err}");

    let (outcome, _, _) = exec(&host, &["run", "missing", "--wait"]).await;
    assert_eq!(outcome, Outcome::Usage);

    // The run's feed closes without the run ending.
    let host = FakeHost::new(vec![(
        "r1".into(),
        vec![snapshot("r1", RunStatus::Active, NodeStatus::Running)],
    )]);
    let (outcome, _, err) = exec(&host, &["run", "ship", "--wait"]).await;
    assert_eq!(outcome.code(), 4, "{err}");
    assert!(err.contains("r1 started"));
    assert!(err.contains("build running"));
}

#[tokio::test]
async fn an_event_every_binding_refuses_fails_the_command() {
    let host = FakeHost::new(Vec::new());
    let (outcome, out, err) = exec(&host, &["signal", "refused"]).await;
    assert_eq!(outcome, Outcome::Usage);
    assert!(out.contains("rejected: bad input"), "{out}");
    assert!(err.contains("refused it"), "{err}");
}

#[tokio::test]
async fn a_signal_name_alone_emits_a_named_event() {
    let host = FakeHost::new(Vec::new());
    let (outcome, out, err) = exec(&host, &["signal", "deploy", "--json", "{\"v\": 1}"]).await;
    assert_eq!(outcome, Outcome::Completed, "{err}");
    assert_eq!(out, "event generated\non-deploy#deploy started r42\n");
    let (outcome, _, _) = exec(&host, &["signal", "deploy", "--event-id", "e1"]).await;
    assert_eq!(outcome, Outcome::Completed);
    let (outcome, _, err) = exec(&host, &["signal", "r9", "approve"]).await;
    assert_eq!(outcome, Outcome::Usage, "{err}");
    let (outcome, _, err) = exec(
        &host,
        &["signal", "r9", "approve", "approval", "--event-id", "e1"],
    )
    .await;
    assert_eq!(outcome, Outcome::Usage, "{err}");
    assert_eq!(
        host.calls.lock().unwrap().emitted,
        vec![
            ("deploy".to_owned(), None, json!({"v": 1})),
            ("deploy".to_owned(), Some("e1".to_owned()), Value::Null),
        ]
    );
}

fn disconnected(reason: &str) -> FeedEvent<RunSnapshot> {
    FeedEvent::State(FeedState::Disconnected {
        reason: reason.into(),
    })
}

#[tokio::test(start_paused = true)]
async fn following_a_run_survives_a_passing_disconnect() {
    for args in [&["watch", "r1"][..], &["run", "ship", "--wait"][..]] {
        let host = FakeHost::new(Vec::new());
        let (sender, feed) = Feed::channel(8);
        *host.feed.lock().unwrap() = Some(feed);
        let running = snapshot("r1", RunStatus::Active, NodeStatus::Running);
        let done = snapshot("r1", RunStatus::Completed, NodeStatus::Completed);
        let sending = tokio::spawn(async move {
            for (pause, event) in [
                (0, FeedEvent::Snapshot(running.clone())),
                (1, disconnected("the daemon went away")),
                (50, disconnected("connection refused")),
                (5, FeedEvent::State(FeedState::Resynchronizing)),
                (0, FeedEvent::Snapshot(running)),
                // The patience starts over once a snapshot arrived.
                (1, disconnected("the daemon went away")),
                (50, FeedEvent::Snapshot(done)),
            ] {
                tokio::time::sleep(Duration::from_secs(pause)).await;
                sender.send(event).await.unwrap();
            }
        });
        let (outcome, _, err) = exec(&host, args).await;
        assert_eq!(outcome, Outcome::Completed, "{args:?}: {err}");
        assert_eq!(
            err.matches("run r1: disconnected (connection refused); reconnecting")
                .count(),
            1,
            "{err}"
        );
        sending.await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn following_a_run_gives_up_on_a_connection_that_stays_away() {
    let host = FakeHost::new(Vec::new());
    let (sender, feed) = Feed::channel(1);
    *host.feed.lock().unwrap() = Some(feed);
    let sending = tokio::spawn(async move {
        while sender
            .send(disconnected("connection refused"))
            .await
            .is_ok()
        {
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });
    let started = tokio::time::Instant::now();
    let (outcome, _, err) = exec(&host, &["watch", "r1"]).await;
    assert_eq!(outcome, Outcome::Infrastructure);
    assert!(
        err.ends_with("run r1: disconnected (connection refused)\n"),
        "{err}"
    );
    assert_eq!(started.elapsed().as_secs(), 60);
    sending.await.unwrap();

    // A feed that ends for good is not waited for.
    let (sender, feed) = Feed::channel(1);
    *host.feed.lock().unwrap() = Some(feed);
    sender.try_send(disconnected("no run r1")).unwrap();
    drop(sender);
    let started = tokio::time::Instant::now();
    let (outcome, _, err) = exec(&host, &["watch", "r1"]).await;
    assert_eq!(outcome, Outcome::Infrastructure);
    assert!(
        err.contains("no run r1") && !err.contains("reconnecting"),
        "{err}"
    );
    assert_eq!(started.elapsed().as_secs(), 0);
}

#[tokio::test]
async fn triggers_say_why_they_wait_and_what_they_dropped() {
    let host = FakeHost::new(Vec::new());
    let status = |binding: &str, health, last_event| TriggerStatus {
        binding: binding.into(),
        kind: "watch".into(),
        health,
        lease: None,
        cursor: None,
        last_event,
        restarts: 0,
        diagnostics: Vec::new(),
    };
    *host.triggers.lock().unwrap() = Some(vec![
        status(
            "ship#waits",
            TriggerHealth::Backoff {
                attempt: 2,
                retry_at: Timestamp(5),
                error: "event e7 cannot start a run now".into(),
            },
            None,
        ),
        status(
            "ship#wrong",
            TriggerHealth::Failed {
                error: "no such stream".into(),
            },
            None,
        ),
        status(
            "ship#dropped",
            TriggerHealth::Running,
            Some(TriggerEventSummary {
                event_id: "e8".into(),
                at: Timestamp(4),
                outcome: TriggerEventOutcome::Rejected {
                    reason: "the run input is invalid".into(),
                },
            }),
        ),
    ]);
    let (outcome, out, err) = exec(&host, &["triggers"]).await;
    assert_eq!(outcome, Outcome::Completed, "{err}");
    let lines: Vec<&str> = out.lines().map(str::trim).collect();
    assert_eq!(
        lines,
        [
            "backoff    ship#waits",
            "event e7 cannot start a run now",
            "failed     ship#wrong",
            "no such stream",
            "running    ship#dropped",
            "dropped event e8: the run input is invalid",
        ]
    );
}

#[tokio::test]
async fn hosts_without_triggers_report_an_infrastructure_failure() {
    let host = FakeHost::new(Vec::new());
    let (outcome, _, err) = exec(&host, &["triggers"]).await;
    assert_eq!(outcome, Outcome::Infrastructure, "{err}");
}

#[tokio::test]
async fn signals_and_aborts_reach_the_host_with_exact_targets() {
    let host = FakeHost::new(Vec::new());
    let (outcome, out, _) = exec(
        &host,
        &[
            "signal",
            "r9",
            "approve",
            "approval",
            "--json",
            "{\"approved\": true}",
        ],
    )
    .await;
    assert_eq!(outcome, Outcome::Completed);
    assert_eq!(out.trim(), "delivered");
    let (outcome, _, _) = exec(
        &host,
        &["signal", "r9", "t7", "input/answer", "--json", "42"],
    )
    .await;
    assert_eq!(outcome, Outcome::Completed);
    let (outcome, _, err) = exec(&host, &["signal", "r9", "t7", "input", "--json", "1"]).await;
    assert_eq!(outcome, Outcome::Usage, "{err}");
    let (outcome, _, _) = exec(&host, &["abort", "r9", "--task", "t3"]).await;
    assert_eq!(outcome, Outcome::Completed);
    let (outcome, _, _) = exec(&host, &["abort", "r9"]).await;
    assert_eq!(outcome, Outcome::Completed);

    let calls = host.calls.lock().unwrap();
    assert_eq!(
        calls.signals,
        vec![
            (
                SignalTarget {
                    run: RunId::from("r9"),
                    task: TaskTarget::Step(StepKey::from("approve")),
                    key: SignalKey::new("approval", "approve"),
                },
                json!({"approved": true}),
            ),
            (
                SignalTarget {
                    run: RunId::new("r9"),
                    task: TaskTarget::Task(TaskId(7)),
                    key: SignalKey::new("input", "answer"),
                },
                json!(42),
            ),
        ]
    );
    assert_eq!(
        calls.aborts,
        vec![
            AbortTarget::Task {
                run: RunId::new("r9"),
                task: TaskId(3),
            },
            AbortTarget::Run {
                run: RunId::from("r9"),
            },
        ]
    );
}

#[tokio::test]
async fn list_inspect_watch_and_validate_print_what_the_host_has() {
    let host = FakeHost::new(vec![(
        "r2".into(),
        vec![
            snapshot("r2", RunStatus::Active, NodeStatus::Running),
            snapshot("r2", RunStatus::Completed, NodeStatus::Completed),
        ],
    )]);
    let (outcome, out, _) = exec(&host, &["list"]).await;
    assert_eq!(outcome, Outcome::Completed);
    assert!(out.contains("ready") && out.contains("ship"), "{out}");

    let (_, out, _) = exec(&host, &["inspect", "r2"]).await;
    assert!(out.starts_with("run r2  ship@abc  active"), "{out}");

    let (outcome, out, _) = exec(&host, &["watch", "r2", "--json"]).await;
    assert_eq!(outcome, Outcome::Completed);
    assert_eq!(out.lines().count(), 2, "one snapshot per line: {out}");

    let (outcome, out, _) = exec(&host, &["validate", "flows/broken.toml"]).await;
    assert_eq!(outcome, Outcome::Usage);
    assert!(
        out.contains("error [unknown_step_kind] step build, field kind: unknown step kind"),
        "{out}"
    );
    let (outcome, out, _) = exec(&host, &["validate", "flows/ok.toml"]).await;
    assert_eq!(outcome, Outcome::Completed);
    assert!(out.contains("valid"));
}

#[test]
fn the_ui_is_the_default_command() {
    let args = WorkflowsArgs::try_parse_from(["bcode-workflows"]).unwrap();
    assert!(args.command.is_none());
    assert!(matches!(
        parse(&["ui"]),
        WorkflowsCommand::Ui { target: None }
    ));
    assert!(matches!(
        parse(&["ui", "review"]),
        WorkflowsCommand::Ui { target: Some(target) } if target == "review"
    ));
}

/// A run whose agent step `build` (task 2, in session `s-1`) waits on a person for `wait`.
fn blocked_snapshot(wait: Option<PersonWait>) -> RunSnapshot {
    let mut snapshot = snapshot("r1", RunStatus::Active, NodeStatus::Sleeping);
    let record = serde_json::from_value(json!({
        "run_id": "r1",
        "id": 2,
        "kind": "agent",
        "version": 1,
        "step_key": "build",
        "input": null,
        "state": { "status": "sleeping", "checkpoint": {} },
        "created_at": 0,
        "revision": 1,
    }))
    .expect("a task record");
    let mut task = TaskDetail::new(record);
    task.child_session = Some("s-1".into());
    task.waiting_on = wait;
    snapshot.tasks = vec![task];
    snapshot.summary.blocked_on_person = u32::from(wait.is_some());
    snapshot
}

#[tokio::test]
async fn watch_says_when_a_step_is_blocked_on_a_person_and_how_to_resolve_it() {
    let host = FakeHost::new(vec![(
        "r1".into(),
        vec![
            blocked_snapshot(None),
            blocked_snapshot(Some(PersonWait::Permission)),
            blocked_snapshot(Some(PersonWait::Permission)),
            blocked_snapshot(None),
            snapshot("r1", RunStatus::Completed, NodeStatus::Completed),
        ],
    )]);
    let (outcome, _, err) = exec(&host, &["watch", "r1"]).await;
    assert_eq!(outcome, Outcome::Completed);
    assert_eq!(
        err.matches("⚠ build needs approval: workflow.spawn: review")
            .count(),
        1,
        "reported once while it lasts: {err}"
    );
    assert!(err.contains("$ bcode inbox approve perm:p-1\n"), "{err}");
    assert!(
        err.contains("$ bcode inbox approve perm:p-1 --remember"),
        "{err}"
    );
    assert!(err.contains("$ bcode inbox deny perm:p-1"), "{err}");
    let blocked_at = err.find("needs approval").unwrap();
    let continued_at = err
        .find("build continues: nothing waits on a person any more")
        .expect("the unblock is reported");
    assert!(blocked_at < continued_at, "{err}");
}

#[tokio::test]
async fn a_run_pre_approves_only_what_the_person_chose() {
    // Without a choice, the preview is shown with the flags and nothing is pre-approved.
    let host = FakeHost::new(Vec::new());
    let (outcome, out, err) = exec(&host, &["run", "ship"]).await;
    assert_eq!(outcome, Outcome::Completed);
    assert_eq!(out.trim(), "r1");
    assert!(err.contains("will likely ask before using"), "{err}");
    assert!(err.contains("shell.run (asks"), "{err}");
    assert!(err.contains("--pre-approve-listed"), "{err}");
    assert_eq!(
        host.calls.lock().unwrap().started[0].pre_approved_tools,
        Vec::<String>::new()
    );

    // The listed tools, when asked for.
    let host = FakeHost::new(Vec::new());
    let (_, _, err) = exec(&host, &["run", "ship", "--pre-approve-listed"]).await;
    assert!(
        err.contains("pre-approved for this run: filesystem.write, shell.run"),
        "{err}"
    );
    assert_eq!(
        host.calls.lock().unwrap().started[0].pre_approved_tools,
        vec!["filesystem.write", "shell.run"]
    );

    // Exactly the named tools, whatever the preview lists.
    let host = FakeHost::new(Vec::new());
    exec(
        &host,
        &[
            "run",
            "ship",
            "--pre-approve",
            "shell.run",
            "--pre-approve",
            "web.fetch,shell.run",
        ],
    )
    .await;
    assert_eq!(
        host.calls.lock().unwrap().started[0].pre_approved_tools,
        vec!["shell.run", "web.fetch"]
    );
    assert!(
        WorkflowsArgs::try_parse_from([
            "bcode-workflows",
            "run",
            "ship",
            "--pre-approve",
            "shell.run",
            "--pre-approve-listed",
        ])
        .is_err(),
        "the two choices conflict"
    );
}
