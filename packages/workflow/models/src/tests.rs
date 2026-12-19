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
                    prompt: None,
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
                StepKind::Script(ScriptStep::new("js", "main.ts")),
            ),
        ],
    );
    workflow.policy.limits.max_depth = Some(4);
    workflow.policy.pool = Some("ci".into());
    workflow
        .triggers
        .push(TriggerBinding::new("cron", json!({"schedule": "0 * * * *"})).named("hourly"));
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
        run_id: RunId::from("r1"),
        seq: 4,
        at: Timestamp(10),
        author: CommitAuthor::Owner {
            owner: OwnerId::from("daemon-a"),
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
        owner: OwnerId::from("a"),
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

#[test]
fn diagnostic_places_join_location_step_and_field() {
    let bare = Diagnostic::error("unknown_need", "needs an undeclared step");
    assert_eq!(bare.place(), None);
    let placed = bare
        .clone()
        .with_location(SourceLocation::new(3, 5))
        .at_step("review/inspect")
        .on_field("needs");
    assert_eq!(
        placed.place().as_deref(),
        Some("3:5, step review/inspect, field needs")
    );
    assert_eq!(
        bare.on_field("needs").place().as_deref(),
        Some("field needs")
    );
}

#[test]
fn readiness_names_match_serialization() {
    for readiness in [
        Readiness::Ready,
        Readiness::Invalid,
        Readiness::Ambiguous,
        Readiness::Shadowed,
    ] {
        assert_eq!(
            serde_json::to_value(readiness).unwrap(),
            Value::String(readiness.as_str().to_owned())
        );
        assert_eq!(readiness.is_runnable(), readiness == Readiness::Ready);
    }
}

#[test]
fn plugin_contracts_round_trip_and_tolerate_unknown_fields() {
    use crate::contract::{
        CONTRACT_VERSION, RuntimeDescription, StepKindDescriptor, StepKindsDescription,
        StepRunRequest, StepRunResponse, TriggerKindDescriptor, TriggerKindsDescription,
        TriggerPollRequest, TriggerPollResponse,
    };

    let steps = StepKindsDescription {
        contract_version: CONTRACT_VERSION,
        kinds: vec![StepKindDescriptor {
            namespace: "shell".into(),
            op: "exec".into(),
            version: 2,
            effect: EffectClass::Unsafe,
            description: Some("run a command".into()),
            input: Some(json!({"type": "object"})),
            config: None,
            output: None,
        }],
    };
    assert_eq!(round_trip(&steps), steps);
    assert_eq!(steps.kinds[0].kind(), "shell.exec");

    let request = StepRunRequest {
        kind: "shell.exec".into(),
        version: 2,
        run_id: "r".into(),
        task_id: "t".into(),
        step_key: Some("build".into()),
        idempotency_key: "r/t".into(),
        input: json!({"command": "true"}),
        config: Value::Null,
        resume: Some(json!({"pid": 7})),
        working_directory: Some("/work".into()),
    };
    assert_eq!(round_trip(&request), request);
    let older: StepRunRequest = serde_json::from_value(json!({
        "kind": "shell.exec", "version": 1, "run_id": "r", "task_id": "t",
        "idempotency_key": "r/t",
    }))
    .unwrap();
    assert_eq!(older.working_directory, None, "the field is additive");
    for response in [
        StepRunResponse::Completed { output: json!(1) },
        StepRunResponse::Failed {
            class: FailureClass::Transient,
            code: "busy".into(),
            message: "try later".into(),
            detail: Some(json!({"exit_code": 75})),
        },
        StepRunResponse::Pending {
            handle: json!("h"),
            poll_after_ms: 5,
        },
    ] {
        assert_eq!(round_trip(&response), response);
    }
    assert_eq!(
        serde_json::from_value::<StepRunResponse>(
            json!({"status": "pending", "handle": 1, "future": true})
        )
        .unwrap(),
        StepRunResponse::Pending {
            handle: json!(1),
            poll_after_ms: 1_000
        }
    );

    let triggers = TriggerKindsDescription {
        contract_version: CONTRACT_VERSION,
        kinds: vec![TriggerKindDescriptor {
            kind: "git.commit".into(),
            version: 1,
            description: None,
            config: Some(json!({"type": "object"})),
        }],
    };
    assert_eq!(round_trip(&triggers), triggers);
    let poll: TriggerPollRequest = serde_json::from_value(json!({
        "kind": "git.commit", "binding": "w#b", "future": 1
    }))
    .unwrap();
    assert_eq!((poll.cursor, poll.wait_ms, poll.max_events), (None, 0, 64));
    let answer = TriggerPollResponse {
        events: vec![TriggerEvent::new("e", json!({"sha": "a"}), json!({}))],
        cursor: Some(json!({"sha": "b"})),
        retry_after_ms: Some(10),
        finished: false,
    };
    assert_eq!(round_trip(&answer), answer);
    assert_eq!(
        serde_json::from_value::<TriggerPollResponse>(json!({})).unwrap(),
        TriggerPollResponse::default()
    );

    let runtime: RuntimeDescription =
        serde_json::from_value(json!({"language": "lua", "extensions": ["lua"]})).unwrap();
    assert_eq!(runtime.contract_version, CONTRACT_VERSION);
    assert_eq!(round_trip(&runtime), runtime);
}

#[test]
fn step_abort_requests_round_trip() {
    use crate::contract::StepAbortRequest;

    let abort = StepAbortRequest {
        kind: "shell.exec".into(),
        version: 2,
        run_id: "r".into(),
        task_id: "t".into(),
        step_key: None,
        idempotency_key: "r/t".into(),
        handle: Some(json!({"job": "r/t"})),
        reason: Some("stop".into()),
    };
    assert_eq!(round_trip(&abort), abort);
}

/// Records the engine stored before the model was generated from BPDL left empty lists, maps
/// and `false` flags out; they still read, and an equal record writes the same fields back.
#[test]
fn records_stored_before_the_generated_model_still_read() {
    let stored = json!({
        "run_id": "run-1",
        "seq": 4,
        "at": 1_700_000_000_000_u64,
        "author": { "type": "owner", "owner": "daemon-a", "epoch": 2 },
        "records": [
            {
                "type": "task",
                "run_id": "run-1",
                "id": 3,
                "kind": "bcode.block",
                "version": 1,
                "owner": 1,
                "step_key": "plan",
                "input": null,
                "state": {
                    "status": "waiting",
                    "checkpoint": { "phase": 1 },
                    "on": [4, 5],
                    "policy": "fail_fast"
                },
                "effect": "idempotent",
                "retry": { "max_attempts": 3, "initial_backoff_ms": 10, "multiplier_percent": 200 },
                "created_at": 5,
                "started_at": 6,
                "revision": 2
            },
            {
                "type": "plan_edited",
                "target": 3,
                "ops": [{ "op": "remove_step", "key": "lint" }]
            },
            { "type": "run_status", "status": "active" },
            { "type": "session_detached" }
        ]
    });
    let commit: Commit = serde_json::from_value(stored).expect("a stored commit reads");
    let CommitRecord::Task(task) = &commit.records[0] else {
        panic!("a task record: {commit:?}");
    };
    assert_eq!(task.id, TaskId(3));
    assert_eq!(task.owner, Some(TaskId(1)));
    assert!(task.upstream.is_empty() && task.memos.is_empty());
    assert!(!task.timed_out && !task.abort_requested && !task.aborting);
    assert_eq!(task.status(), TaskStatus::Waiting);
    assert_eq!(task.deadline(), None);
    assert_eq!(
        commit.records[1],
        CommitRecord::PlanEdited(PlanEdit {
            target: Some(TaskId(3)),
            ops: vec![PlanOp::RemoveStep {
                key: "lint".to_owned()
            }],
        })
    );
    assert_eq!(round_trip(&commit), commit);
}

#[test]
fn identities_travel_as_their_plain_values() {
    let output = OutputRecord {
        definition: DefinitionRef::new("review", "abc"),
        step_key: StepKey::new("plan"),
        partition_key: Some(PartitionKey::new("p1")),
        content_hash: "h".to_owned(),
        code_version: None,
        upstream: Vec::new(),
        run_id: RunId::new("run-1"),
        task_id: TaskId(7),
        value: json!({ "ok": true }),
        at: Timestamp(1_700_000_000_000),
    };
    let value = serde_json::to_value(&output).expect("value");
    assert_eq!(value["step_key"], json!("plan"));
    assert_eq!(value["partition_key"], json!("p1"));
    assert_eq!(value["run_id"], json!("run-1"));
    assert_eq!(value["task_id"], json!(7));
    assert_eq!(value["at"], json!(1_700_000_000_000_u64));
    assert_eq!(
        serde_json::from_value::<OutputRecord>(value).expect("reads"),
        output
    );
    assert_eq!(
        serde_json::to_value(OwnerId::new("daemon-a")).expect("value"),
        json!("daemon-a")
    );
    assert_eq!(
        serde_json::to_value(DocumentId::new("note")).expect("value"),
        json!("note")
    );
    assert_eq!(task_label(TaskId(3)), "t3");
    assert_eq!(Timestamp(5).plus_millis(10).since(Timestamp(5)), 10);
}
