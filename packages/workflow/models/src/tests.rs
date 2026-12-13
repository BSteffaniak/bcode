use serde_json::{Value, json};

use super::*;

fn round_trip<T>(value: &T) -> T
where
    T: serde::Serialize + serde::de::DeserializeOwned,
{
    let text = serde_json::to_string(value).expect("serialize");
    serde_json::from_str(&text).expect("deserialize")
}

fn sample_workflow() -> Workflow {
    let mut workflow = Workflow::new(
        "review",
        vec![
            Step::new(
                "plan".into(),
                StepKind::Plugin(PluginStep {
                    plugin: "shell".into(),
                    op: "exec".into(),
                    version: 1,
                    config: json!({"command": "ls"}),
                }),
            )
            .with_input("input.path"),
            Step::new(
                "workers".into(),
                StepKind::Map(MapStep {
                    over: Expr::new("steps.plan.output.files"),
                    body: Body::Block(Block {
                        steps: vec![Step::new(
                            "inspect".into(),
                            StepKind::Agent(AgentStep {
                                prompt: "inspect".into(),
                                profile: None,
                                model: Some("fast".into()),
                                tools: Some(ToolPolicy {
                                    allow: vec!["read".into()],
                                    deny: Vec::new(),
                                }),
                                context: AgentContext::Fork,
                                response: AgentResponse::Contribute {
                                    field: "notes".into(),
                                },
                            }),
                        )],
                        output_from: Some(Expr::new("steps.inspect.output")),
                    }),
                    join: JoinPolicy::FailFast,
                    concurrency: Some(4),
                }),
            )
            .with_needs(["plan"]),
            Step::new(
                "gate".into(),
                StepKind::Wait(WaitStep {
                    signal: "approval".into(),
                    signal_key: None,
                    schema: Some(Schema(json!({"type": "object"}))),
                    on_timeout: TimeoutBehavior::Complete,
                }),
            )
            .with_timeout_ms(60_000)
            .with_needs(["workers"]),
            Step::new(
                "again".into(),
                StepKind::Loop(LoopStep {
                    body: Body::Step(Box::new(Step::new(
                        "child".into(),
                        StepKind::Call(CallStep {
                            workflow: "review".into(),
                            hash: None,
                            params: Some(Expr::new("params")),
                        }),
                    ))),
                    until: Some(Expr::new("output.done")),
                    max: Some(3),
                    on_exhausted: Exhaustion::Emit,
                }),
            )
            .with_when("input.recurse")
            .with_effect(EffectClass::Reconcilable),
            Step::new(
                "nap".into(),
                StepKind::Sleep(SleepStep {
                    duration_ms: Some(5),
                    until: None,
                }),
            ),
            Step::new(
                "script".into(),
                StepKind::Script(ScriptStep {
                    runtime: "js".into(),
                    entry: "main.ts".into(),
                }),
            ),
        ],
    );
    workflow.policy.limits.max_depth = Some(4);
    workflow.policy.pool = Some("ci".into());
    workflow.triggers.push(TriggerBinding {
        kind: "cron".into(),
        config: json!({"schedule": "0 * * * *"}),
        input: None,
    });
    workflow
}

#[test]
fn workflow_round_trips_and_uses_flat_tagged_steps() {
    let workflow = sample_workflow();
    assert_eq!(round_trip(&workflow), workflow);
    let value = serde_json::to_value(&workflow).expect("value");
    let first = &value["steps"][0];
    assert_eq!(first["kind"], "plugin");
    assert_eq!(first["plugin"], "shell");
    assert_eq!(first["input"], "input.path");
    assert!(first.get("needs").is_none(), "empty fields are omitted");
    assert_eq!(
        value["steps"][1]["body"]["block"]["steps"][0]["kind"],
        "agent"
    );
    assert_eq!(value["steps"][1]["join"], "fail_fast");
}

#[test]
fn minimal_step_parses_with_defaults() {
    let step: Step = serde_json::from_value(json!({
        "key": "s",
        "kind": "sleep",
        "duration_ms": 10
    }))
    .expect("parse");
    assert_eq!(step.key, "s");
    assert_eq!(step.needs, Vec::<String>::new());
    assert_eq!(
        step.kind,
        StepKind::Sleep(SleepStep {
            duration_ms: Some(10),
            until: None
        })
    );
}

#[test]
fn task_states_round_trip_with_status_tags() {
    let states = [
        TaskState::pending(json!({"phase": "start"})),
        TaskState::Running {
            checkpoint: json!(1),
            wake: Some(WakeReason::Signal {
                key: SignalKey::new("approval", "k"),
            }),
        },
        TaskState::Waiting {
            checkpoint: Value::Null,
            on: vec![TaskId(2), TaskId(3)],
            policy: JoinPolicy::Any,
        },
        TaskState::Sleeping {
            checkpoint: Value::Null,
            until: None,
            signals: vec![SignalKey::new("s", "k")],
        },
        TaskState::Completing {
            outcome: TaskOutcome::Failed {
                error: TaskError::transient("io", "flaky").with_detail(json!({"n": 1})),
            },
        },
        TaskState::Terminal {
            outcome: TaskOutcome::Orphaned {
                reason: "missing_task".into(),
            },
        },
    ];
    for state in states {
        let value = serde_json::to_value(&state).expect("value");
        assert_eq!(value["status"], state.status().as_str());
        assert_eq!(round_trip(&state), state);
    }
}

#[test]
fn commit_records_round_trip() {
    let commit = Commit {
        run_id: RunId::new("r1"),
        seq: 4,
        at: Timestamp(10),
        author: CommitAuthor::Owner {
            owner: OwnerId::new("daemon-a"),
            epoch: 2,
        },
        records: vec![
            CommitRecord::PlanEdited(PlanEdit {
                target: None,
                ops: vec![
                    PlanOp::RemoveStep { key: "x".into() },
                    PlanOp::SetNeeds {
                        key: "y".into(),
                        needs: vec!["z".into()],
                    },
                ],
            }),
            CommitRecord::AbortRequested {
                task: Some(TaskId(3)),
                reason: Some("user".into()),
            },
            CommitRecord::RunStatus {
                status: RunStatus::Completed,
            },
            CommitRecord::SessionDetached,
        ],
    };
    assert_eq!(round_trip(&commit), commit);
}

#[test]
fn retry_backoff_grows_and_caps() {
    let policy = RetryPolicy {
        max_attempts: 5,
        initial_backoff_ms: 100,
        max_backoff_ms: Some(350),
        multiplier_percent: 200,
    };
    assert_eq!(policy.backoff_ms(1), 100);
    assert_eq!(policy.backoff_ms(2), 200);
    assert_eq!(policy.backoff_ms(3), 350);
    assert_eq!(policy.backoff_ms(9), 350);
}

#[test]
fn lease_availability_follows_release_and_expiry() {
    let lease = LeaseState {
        owner: OwnerId::new("a"),
        epoch: 1,
        heartbeat_at: Timestamp(100),
        ttl_ms: 50,
        released: false,
    };
    assert!(!lease.is_available(Timestamp(149)));
    assert!(lease.is_available(Timestamp(150)));
    let released = LeaseState {
        released: true,
        ..lease
    };
    assert!(released.is_available(Timestamp(0)));
}
