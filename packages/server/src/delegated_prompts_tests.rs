//! A delegating session answering and steering its children through the host operation.

use super::*;
use crate::delegated_prompts::CoordinatorView;
use crate::delegation_queue_tests::HeldFakeTurns;
use bcode_agent_profile::{ToolPolicyAuthorizationMetadata, ToolPolicyOperation};
use bcode_session_models::delegation::{
    NativeAdmissionResponse, NativeDelegateRequest, NativeDelegationLimits,
    SessionDelegationPermissions,
};
use bcode_session_models::native_delegation_bpdl::native_delegation as contract;
use bcode_session_models::{SubmissionTarget, TurnPermissionMode, TurnToolPolicy};

struct Fixture {
    _root: tempfile::TempDir,
    state: Arc<ServerState>,
    parent: SessionId,
    child: SessionId,
    turn: Arc<TurnCancelState>,
}

impl Fixture {
    /// A parent whose running turn has `execution`, and a delegated child under `permissions`.
    async fn new(
        permissions: SessionDelegationPermissions,
        execution: TurnExecutionOptions,
    ) -> Self {
        Self::new_in(std::env::current_dir().unwrap(), permissions, execution).await
    }

    /// As [`Self::new`], with the sessions in `directory`.
    async fn new_in(
        directory: PathBuf,
        permissions: SessionDelegationPermissions,
        execution: TurnExecutionOptions,
    ) -> Self {
        let root = tempfile::tempdir().expect("session root");
        let sessions = SessionManager::persistent(root.path()).expect("persistent sessions");
        let state = Arc::new(crate::tests::test_server_state_with_fake_provider(sessions));
        let parent = state
            .sessions
            .create_session(Some("parent".into()), directory)
            .await
            .unwrap()
            .id;
        let fixture = Self {
            _root: root,
            state,
            parent,
            child: SessionId::new(),
            turn: Arc::new(TurnCancelState::default()),
        };
        if execution.permission_mode == TurnPermissionMode::Bypass {
            permission_mode::set(&fixture.state, parent, TurnPermissionMode::Bypass).await;
        }
        fixture.run_parent_turn(execution).await;
        fixture.delegate(permissions).await;
        fixture
    }

    async fn delegate(&self, permissions: SessionDelegationPermissions) {
        let request = NativeDelegateRequest {
            child_id: self.child,
            title: Some("child task".into()),
            prompt: "echo-all delegated work".into(),
            agent: None,
            model: None,
            working_directory: None,
            worktree: false,
            create_worktree: None,
            permissions,
            cancel_with_turn: false,
            notify_parent: false,
            limits: NativeDelegationLimits::default(),
        };
        let native_delegation::by_name::Answer::Responded { payload } = self
            .call(
                contract::OP_DELEGATE.as_str(),
                serde_json::to_value(request).unwrap(),
            )
            .await
        else {
            panic!("the child was not delegated");
        };
        let _: NativeAdmissionResponse = serde_json::from_value(payload).unwrap();
        self.settle_child().await;
    }

    /// Wait until the child's first turn ended: a turn that ends denies the requests still open
    /// in its session, which must not reach those a test opens.
    async fn settle_child(&self) {
        let finished = async {
            loop {
                let events = self
                    .state
                    .sessions
                    .session_history(self.child)
                    .await
                    .unwrap();
                if events
                    .iter()
                    .any(|event| matches!(event.kind, SessionEventKind::ModelTurnFinished { .. }))
                    && !self.state.session_has_active_turn(self.child).await
                {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(60), finished)
            .await
            .expect("the child's first turn ends");
    }

    async fn run_parent_turn(&self, execution: TurnExecutionOptions) {
        let (followup_commands, _) = tokio::sync::mpsc::channel(1);
        let (steering_commands, _) = tokio::sync::mpsc::channel(1);
        let (cancel_commands, _) = tokio::sync::mpsc::channel(1);
        self.state.session_runtimes.lock().await.insert(
            self.parent,
            SessionRuntimeHandle {
                followup_commands,
                steering_commands,
                cancel_commands,
                queued_followups: Arc::new(activity_changes::ActivityCounter::new(0)),
                queued_steering: Arc::new(activity_changes::ActivityCounter::new(0)),
                phase: Arc::new(activity_changes::ActivityMutex::new(
                    SessionRuntimePhase::ProviderActive,
                )),
                current_turn: Arc::new(tokio::sync::Mutex::new(Some(RuntimeCurrentTurn {
                    interaction_route: None,
                    kind: RuntimeOperationKind::ModelTurn,
                    client_id: ClientId::new(),
                    turn_id: "parent-turn".into(),
                    cancel_state: Arc::clone(&self.turn),
                    model: None,
                    agent_profile: Some("build".into()),
                    execution: Some(execution),
                    selection: None,
                    admitted_account: None,
                }))),
            },
        );
    }

    async fn call(
        &self,
        operation: &str,
        payload: serde_json::Value,
    ) -> native_delegation::by_name::Answer {
        Box::pin(native_delegation::by_name::invocation(
            &self.state,
            native_delegation::Caller::new(self.parent, "bcode.harness", "call-1", &self.turn),
            operation,
            payload,
        ))
        .await
    }

    /// The failure code of answering with `answer`, or `None` when it was accepted.
    async fn respond(&self, answer: serde_json::Value) -> Option<String> {
        let mut request = answer;
        request["session_id"] = serde_json::json!(self.child);
        match self.call(contract::OP_RESPOND.as_str(), request).await {
            native_delegation::by_name::Answer::Responded { .. } => None,
            native_delegation::by_name::Answer::Failed { code, .. } => Some(code),
            other => panic!("unexpected resolution: {other:?}"),
        }
    }

    /// The child waits for permission for a call; without an agent policy plugin, a call that
    /// requires permission is one its session has to ask about, any other is allowed.
    async fn ask(&self, id: &str, requires_permission: bool) -> PendingPermission {
        self.ask_in(id, requires_permission, None).await
    }

    /// As [`Self::ask`], for a tool of this permission category.
    async fn ask_in(
        &self,
        id: &str,
        requires_permission: bool,
        category: Option<&str>,
    ) -> PendingPermission {
        let pending = PendingPermission {
            summary: PermissionSummary {
                native_request: None,
                interaction_route: None,
                permission_id: id.to_owned(),
                session_id: self.child,
                tool_call_id: format!("call-{id}"),
                tool_name: "example.tool".to_owned(),
                arguments_json: "{}".to_owned(),
                batch: None,
                agent_id: "build".to_owned(),
                policy_source: None,
                policy_reason: None,
                can_remember_policy: false,
                resources: Vec::new(),
                remember_options: Vec::new(),
                owner: None,
            },
            decision: Arc::new(Mutex::new(None)),
            notify: Arc::new(Notify::new()),
            skill_decision_key: None,
            coordinator: CoordinatorView::new(Some(ToolPolicyAuthorizationMetadata {
                requires_permission,
                aliases: Vec::new(),
                compatibility_aliases: Vec::new(),
                capabilities: Vec::new(),
                permission_category: category.map(str::to_owned),
                operation: ToolPolicyOperation::Write {
                    paths: vec!["notes.txt".to_owned()],
                    category: "write".to_owned(),
                },
                summary: None,
            })),
        };
        self.state
            .pending_permissions
            .lock()
            .await
            .insert(id.to_owned(), pending.clone());
        pending
    }
}

fn mode(permission_mode: TurnPermissionMode) -> TurnExecutionOptions {
    TurnExecutionOptions {
        permission_mode,
        ..TurnExecutionOptions::default()
    }
}

fn approve(id: &str) -> serde_json::Value {
    serde_json::json!({"request_id": id, "approve": true})
}

const USER: Option<&str> = Some("native_delegation_user_answers");

#[tokio::test]
async fn a_coordinator_approves_what_it_could_run_without_asking() {
    let fixture = Fixture::new(
        SessionDelegationPermissions::Inherit,
        mode(TurnPermissionMode::Enforce),
    )
    .await;
    let allowed = fixture.ask("allowed", false).await;
    let asks = fixture.ask("asks", true).await;
    assert_eq!(fixture.respond(approve("allowed")).await, None);
    assert_eq!(*allowed.decision.lock().await, Some(true));
    // It would have to ask the user itself, so the request stays with the user.
    assert_eq!(fixture.respond(approve("asks")).await.as_deref(), USER);
    assert_eq!(*asks.decision.lock().await, None);
    assert!(
        fixture
            .state
            .pending_permissions
            .lock()
            .await
            .contains_key("asks")
    );
    // An answered request cannot be answered again.
    assert_eq!(
        fixture.respond(approve("allowed")).await.as_deref(),
        Some("native_delegation_not_pending")
    );
}

#[tokio::test]
async fn a_coordinator_approves_only_what_its_repository_skill_allows() {
    let repository = tempfile::tempdir().unwrap();
    let skill = repository.path().join(".bcode/skills/listed");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nallowed-tools:\n  - category:notes\n---\nInstructions",
    )
    .unwrap();
    let fixture = Fixture::new_in(
        repository.path().to_path_buf(),
        SessionDelegationPermissions::Inherit,
        mode(TurnPermissionMode::Enforce),
    )
    .await;
    session_operations::activate_skill(&fixture.state, fixture.parent, SkillId::new("listed"))
        .await
        .unwrap();

    let listed = fixture.ask_in("listed", false, Some("notes")).await;
    assert_eq!(fixture.respond(approve("listed")).await, None);
    assert_eq!(*listed.decision.lock().await, Some(true));
    let other = fixture.ask_in("other", false, Some("other")).await;
    assert_eq!(fixture.respond(approve("other")).await.as_deref(), USER);
    assert_eq!(*other.decision.lock().await, None);

    // Without its definition, nothing is allowed.
    std::fs::remove_dir_all(&skill).unwrap();
    let unknown = fixture.ask_in("unknown", false, Some("notes")).await;
    assert_eq!(fixture.respond(approve("unknown")).await.as_deref(), USER);
    assert_eq!(*unknown.decision.lock().await, None);
}

#[tokio::test]
async fn a_coordinator_in_bypass_approves_anything_until_it_is_stepped_out() {
    let fixture = Fixture::new(
        SessionDelegationPermissions::AgentProfile,
        mode(TurnPermissionMode::Bypass),
    )
    .await;
    let first = fixture.ask("first", true).await;
    assert_eq!(fixture.respond(approve("first")).await, None);
    assert_eq!(*first.decision.lock().await, Some(true));
    let second = fixture.ask("second", true).await;
    permission_mode::set(&fixture.state, fixture.parent, TurnPermissionMode::Enforce).await;
    assert_eq!(fixture.respond(approve("second")).await.as_deref(), USER);
    assert_eq!(*second.decision.lock().await, None);
}

#[tokio::test]
async fn a_read_only_coordinator_cannot_approve_changes_even_in_bypass() {
    let fixture = Fixture::new(
        SessionDelegationPermissions::Inherit,
        mode(TurnPermissionMode::Bypass),
    )
    .await;
    fixture
        .run_parent_turn(TurnExecutionOptions {
            tools: TurnToolPolicy::ReadOnly,
            ..mode(TurnPermissionMode::Bypass)
        })
        .await;
    let write = fixture.ask("write", true).await;
    assert_eq!(fixture.respond(approve("write")).await.as_deref(), USER);
    assert_eq!(*write.decision.lock().await, None);
}

#[tokio::test]
async fn children_that_must_ask_the_user_are_not_answered_by_their_coordinator() {
    let fixture = Fixture::new(
        SessionDelegationPermissions::AlwaysAsk,
        mode(TurnPermissionMode::Bypass),
    )
    .await;
    let pending = fixture.ask("p", false).await;
    assert_eq!(fixture.respond(approve("p")).await.as_deref(), USER);
    let decline = serde_json::json!({"request_id": "p", "approve": false});
    assert_eq!(fixture.respond(decline).await.as_deref(), USER);
    assert_eq!(*pending.decision.lock().await, None);
}

#[tokio::test]
async fn a_declined_child_learns_that_the_coordinator_declined_and_why() {
    let fixture = Fixture::new(
        SessionDelegationPermissions::Inherit,
        mode(TurnPermissionMode::Enforce),
    )
    .await;
    // Declining widens nothing, so it needs no authority over the call.
    let pending = fixture.ask("p", true).await;
    let decline =
        serde_json::json!({"request_id": "p", "approve": false, "reason": "use the staging copy"});
    assert_eq!(fixture.respond(decline).await, None);
    assert_eq!(*pending.decision.lock().await, Some(false));
    let refusal = pending.coordinator.refusal().expect("recorded refusal");
    let told = interaction_operations::PermissionDenial::DeclinedByCoordinator(refusal)
        .describe("example.tool", None);
    assert!(told.starts_with("permission denied: "), "{told}");
    assert!(told.contains("not the user"), "{told}");
    assert!(told.contains("use the staging copy"), "{told}");
}

#[tokio::test]
async fn a_coordinator_answers_only_its_own_childs_requests() {
    let fixture = Fixture::new(
        SessionDelegationPermissions::Inherit,
        mode(TurnPermissionMode::Bypass),
    )
    .await;
    let mut pending = fixture.ask("p", true).await;
    pending.summary.session_id = fixture.parent;
    fixture
        .state
        .pending_permissions
        .lock()
        .await
        .insert("p".to_owned(), pending.clone());
    assert_eq!(
        fixture.respond(approve("p")).await.as_deref(),
        Some("native_delegation_not_pending")
    );
    assert_eq!(*pending.decision.lock().await, None);
}

#[tokio::test]
async fn a_coordinator_answers_a_childs_question() {
    let fixture = Fixture::new(
        SessionDelegationPermissions::Inherit,
        mode(TurnPermissionMode::Enforce),
    )
    .await;
    let resolution = Arc::new(Mutex::new(None));
    fixture.state.pending_tool_exchanges.lock().await.insert(
        "q".to_owned(),
        PendingToolExchange {
            durable: false,
            summary: bcode_session_models::PendingToolExchangeSummary {
                native_request: None,
                session_id: fixture.child,
                interaction_route: None,
                request: ToolExchangeRequest {
                    invocation_id: "call-q".to_owned(),
                    exchange_id: "q".to_owned(),
                    producer_id: "example".to_owned(),
                    schema: "example.question".to_owned(),
                    schema_version: 1,
                    payload: serde_json::json!({"question": "Which port?"}),
                    response_policy: bcode_tool::ToolExchangeResponsePolicy::Required,
                },
                background: false,
            },
            resolution: Arc::clone(&resolution),
            notify: Arc::new(Notify::new()),
            background: None,
        },
    );
    let answer = serde_json::json!({"request_id": "q", "response_json": r#"{"port":8080}"#});
    assert_eq!(fixture.respond(answer.clone()).await, None);
    assert_eq!(
        *resolution.lock().await,
        Some(ToolExchangeResolution::Responded {
            payload: serde_json::json!({"port": 8080})
        })
    );
    assert_eq!(
        fixture.respond(answer).await.as_deref(),
        Some("native_delegation_not_pending")
    );
}

#[tokio::test]
async fn a_message_for_a_working_child_joins_its_running_turn() {
    let fixture = Fixture::new(
        SessionDelegationPermissions::Inherit,
        mode(TurnPermissionMode::Enforce),
    )
    .await;
    let held = HeldFakeTurns::hold(&fixture.state, fixture.child).await;
    let send = |key: &str, steer: bool| {
        serde_json::json!({
            "session_id": fixture.child,
            "prompt": "echo-all more work",
            "idempotency_key": key,
            "steer": steer,
        })
    };
    // The child is given a turn that stays running, then a message for it.
    for (key, steer) in [("turn", false), ("guidance", true)] {
        let resolution = fixture
            .call(contract::OP_CONTINUE_CHILD.as_str(), send(key, steer))
            .await;
        assert!(
            matches!(
                resolution,
                native_delegation::by_name::Answer::Responded { .. }
            ),
            "{key}: {resolution:?}"
        );
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            while !fixture.state.session_has_active_turn(fixture.child).await {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the child runs");
    }
    let submission = fixture
        .state
        .sessions
        .submission(
            fixture.child,
            session_notifications::submission_id(native_delegation::TURN_PRODUCER, "guidance"),
        )
        .await
        .unwrap()
        .expect("the message was accepted")
        .submission;
    assert!(matches!(
        submission.target,
        SubmissionTarget::Steering { .. }
    ));
    assert!(submission.text.contains("not from the user"));
    held.release();
    drop(fixture);
}

#[tokio::test]
async fn tools_that_only_wait_answer_early_for_the_messages_that_concern_them() {
    // Every message ends a wait for a job; only directions end a wait for children.
    for (producer, directions, queued) in [
        (None, true, false),
        (Some(native_delegation::TURN_PRODUCER), true, false),
        (Some("bcode.shell"), false, false),
        (None, true, true),
    ] {
        // The parent's turn stays live and consumes nothing.
        let fixture = Fixture::new(
            SessionDelegationPermissions::Inherit,
            mode(TurnPermissionMode::Enforce),
        )
        .await;
        let (state, session_id) = (&fixture.state, fixture.parent);
        assert!(!open_work::input_waiting(state, session_id).await);
        state
            .sessions
            .accept_submission(
                session_id,
                bcode_session_models::PromptSubmission {
                    id: bcode_session_models::SubmissionId("message".into()),
                    client_id: ClientId::new(),
                    text: "a message".into(),
                    admission: bcode_session_models::TurnAdmissionMetadata {
                        origin: producer.map(|producer| bcode_session_models::TurnOrigin {
                            producer: producer.into(),
                            correlation_id: None,
                            display_label: None,
                        }),
                        ..bcode_session_models::TurnAdmissionMetadata::default()
                    },
                    requested_placement: if queued {
                        bcode_session_models::SubmissionPlacement::FollowUp
                    } else {
                        bcode_session_models::SubmissionPlacement::Steer
                    },
                    target: if queued {
                        SubmissionTarget::OwnTurn {
                            turn_id: bcode_session_models::TurnId("next-turn".into()),
                        }
                    } else {
                        SubmissionTarget::Steering {
                            turn_id: bcode_session_models::TurnId("parent-turn".into()),
                        }
                    },
                    execution_descriptor: None,
                    redirected_from: None,
                    steering_refusal: None,
                    work: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            open_work::directions_waiting(state, session_id).await,
            directions,
            "{producer:?}"
        );
        assert!(
            open_work::input_waiting(state, session_id).await,
            "{producer:?}"
        );
        drop(fixture);
    }
}

#[tokio::test]
async fn a_coordinator_cannot_pass_bypass_past_an_enforcing_ancestor() {
    let mut fixture = Fixture::new(
        SessionDelegationPermissions::Inherit,
        mode(TurnPermissionMode::Enforce),
    )
    .await;
    fixture.parent = fixture.child;
    fixture.child = SessionId::new();
    fixture.turn = Arc::new(TurnCancelState::default());
    permission_mode::set(&fixture.state, fixture.parent, TurnPermissionMode::Bypass).await;
    fixture
        .run_parent_turn(mode(TurnPermissionMode::Bypass))
        .await;
    fixture
        .delegate(SessionDelegationPermissions::Inherit)
        .await;
    assert_eq!(
        permission_mode::current(&fixture.state, fixture.child),
        TurnPermissionMode::Enforce
    );
    let pending = fixture.ask("grandchild", true).await;
    assert_eq!(
        fixture.respond(approve("grandchild")).await.as_deref(),
        USER
    );
    assert_eq!(*pending.decision.lock().await, None);
}

#[tokio::test]
async fn a_child_without_an_agent_plugin_asks_unless_its_parent_refuses() {
    let fixture = Fixture::new(
        SessionDelegationPermissions::Inherit,
        mode(TurnPermissionMode::Enforce),
    )
    .await;
    let facts = &ToolPolicyAuthorizationMetadata {
        requires_permission: true,
        aliases: vec![],
        compatibility_aliases: vec![],
        capabilities: vec![],
        permission_category: None,
        operation: ToolPolicyOperation::Mutating,
        summary: None,
    };
    let call = bcode_model::ToolCall {
        id: "write".into(),
        name: "example.tool".into(),
        arguments: serde_json::json!({}),
    };
    for (refuse, expected) in [(false, AgentDecision::Ask), (true, AgentDecision::Deny)] {
        let mut config = bcode_config::BcodeConfig::default();
        config
            .agent
            .entry("build".into())
            .or_default()
            .permission
            .refuse_instead_of_asking = Some(refuse);
        fixture
            .state
            .session_configs
            .lock()
            .await
            .insert(fixture.parent, config);
        let answer = evaluate_agent_tool_policy_with_metadata(
            &fixture.state,
            fixture.child,
            "build",
            &call,
            facts,
            None,
        )
        .await;
        assert_eq!(answer.decision, expected);
    }
    drop(fixture);
}

#[tokio::test]
async fn a_filtered_read_cannot_prompt_for_an_ancestor() {
    use bcode_plugin_sdk::{NestedCall, ServiceOutcome};
    use bcode_tool::admission::read_admission::{
        ReadSelection,
        client::{SelectEndpoint, SelectRequest},
    };
    let fixture = Fixture::new(
        SessionDelegationPermissions::Inherit,
        mode(TurnPermissionMode::AlwaysAsk),
    )
    .await;
    let cancel = TurnCancelState::default();
    cancel
        .process_admission_agents
        .lock()
        .unwrap()
        .insert("read".into(), "build".into());
    let call = bcode_model::ToolCall {
        id: "read".into(),
        name: "filesystem.grep".into(),
        arguments: serde_json::json!({}),
    };
    let request = NestedCall::new::<SelectEndpoint>(&SelectRequest {
        paths: vec!["/work/file".into()],
    })
    .unwrap();
    let facts = ToolPolicyAuthorizationMetadata {
        requires_permission: true,
        aliases: vec![],
        compatibility_aliases: vec![],
        capabilities: vec![],
        permission_category: None,
        operation: ToolPolicyOperation::Read { paths: vec![] },
        summary: None,
    };
    assert_eq!(
        admit_plugin_reads(
            &fixture.state,
            fixture.child,
            &call,
            &facts,
            &request,
            &cancel
        )
        .await,
        ServiceOutcome::answer::<SelectEndpoint>(&ReadSelection {
            readable: vec![false]
        })
    );
}
