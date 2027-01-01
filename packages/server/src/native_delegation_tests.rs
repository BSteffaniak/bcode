//! Native delegation behavior through the host operation, without an external daemon.

use super::*;
use bcode_session_models::delegation::{
    NativeAdmissionResponse, NativeChildStatus, NativeContextResponse, NativeDelegateRequest,
    NativeDelegationLimits, NativeSummariesResponse, NativeWaitUntil, SessionDelegationPermissions,
};
use bcode_session_models::native_delegation_bpdl::native_delegation as native_delegation_contract;

use bcode_session_models::{SessionChildCreateRequest, SessionSpawnRequest, TurnPermissionMode};

use crate::delegation_queue_tests::HeldFakeTurns;

const PLUGIN: &str = "bcode.harness";

struct Fixture {
    root: tempfile::TempDir,
    state: Arc<ServerState>,
    parent: SessionSummary,
    cancel_state: TurnCancelState,
}

impl Fixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().expect("session root");
        let sessions = SessionManager::persistent(root.path()).expect("persistent sessions");
        let state = Arc::new(crate::tests::test_server_state_with_fake_provider(sessions));
        // Keep worktree creation independent of the test machine's free disk space;
        // disk-space tests override this reading explicitly.
        state.disk_space.set_fixed(Some(16 * 1024 * 1024 * 1024));
        let parent = state
            .sessions
            .create_session(Some("parent".into()), std::env::current_dir().unwrap())
            .await
            .unwrap();
        Self {
            root,
            state,
            parent,
            cancel_state: TurnCancelState::default(),
        }
    }

    async fn call(
        &self,
        session_id: SessionId,
        operation: &str,
        payload: serde_json::Value,
    ) -> native_delegation::by_name::Answer {
        native_delegation::by_name::invocation(
            &self.state,
            native_delegation::Caller {
                session_id,
                plugin_id: PLUGIN,
                invocation_id: "call-1",
                cancel_state: &self.cancel_state,
            },
            operation,
            payload,
        )
        .await
    }

    async fn ok<T: serde::de::DeserializeOwned>(
        &self,
        session_id: SessionId,
        operation: &str,
        payload: serde_json::Value,
    ) -> T {
        match self.call(session_id, operation, payload).await {
            native_delegation::by_name::Answer::Responded { payload } => {
                serde_json::from_value(payload).unwrap()
            }
            other => panic!("{operation} failed: {other:?}"),
        }
    }

    async fn failure_code(
        &self,
        session_id: SessionId,
        operation: &str,
        payload: serde_json::Value,
    ) -> String {
        match self.call(session_id, operation, payload).await {
            native_delegation::by_name::Answer::Failed { code, .. } => code,
            other => panic!("{operation} unexpectedly succeeded: {other:?}"),
        }
    }
}

fn delegate_request(child_id: SessionId) -> NativeDelegateRequest {
    NativeDelegateRequest {
        child_id,
        title: Some("child task".into()),
        prompt: "echo-all delegated work".into(),
        agent: None,
        model: None,
        working_directory: None,
        worktree: false,
        create_worktree: None,
        permissions: SessionDelegationPermissions::AlwaysAsk,
        cancel_with_turn: true,
        notify_parent: true,
        limits: NativeDelegationLimits::default(),
    }
}

#[tokio::test]
async fn delegated_children_run_in_this_daemon_and_report_typed_results() {
    let fixture = Fixture::new().await;
    let child_id = SessionId::new();
    let request = serde_json::to_value(delegate_request(child_id)).unwrap();
    let admitted: NativeAdmissionResponse = fixture
        .ok(
            fixture.parent.id,
            native_delegation_contract::OP_DELEGATE.as_str(),
            request.clone(),
        )
        .await;
    assert_eq!(admitted.child.session_id, child_id);
    assert!(!admitted.reused);

    // The child is an ordinary child whose creation retains the delegation intent.
    let summary = fixture
        .state
        .sessions
        .session_summary_non_owning(child_id)
        .await
        .unwrap();
    assert_eq!(summary.parent_id, Some(fixture.parent.id));
    let (parent, intent) = native_delegation::delegation_intent(&fixture.state, child_id)
        .await
        .unwrap()
        .expect("retained intent");
    assert_eq!(parent, fixture.parent.id);
    assert_eq!(intent.producer_plugin_id, PLUGIN);
    assert_eq!(intent.invocation_id, "call-1");
    assert_eq!(intent.permissions, SessionDelegationPermissions::AlwaysAsk);
    assert!(intent.cancel_with_turn);

    let waited: NativeSummariesResponse = fixture
        .ok(
            fixture.parent.id,
            native_delegation_contract::OP_WAIT.as_str(),
            serde_json::json!({
                "session_ids": [child_id],
                "until": NativeWaitUntil::All,
                "timeout_ms": 30_000,
            }),
        )
        .await;
    assert!(!waited.timed_out, "{waited:?}");
    let child = &waited.children[0];
    assert_ne!(child.status, NativeChildStatus::Running);
    assert!(
        child
            .latest_result
            .as_deref()
            .is_some_and(|text| text.contains("delegated work")),
        "{child:?}"
    );

    // An identical retry reconciles with the existing child instead of creating another.
    let retried: NativeAdmissionResponse = fixture
        .ok(
            fixture.parent.id,
            native_delegation_contract::OP_DELEGATE.as_str(),
            request,
        )
        .await;
    assert!(retried.reused);
    assert_eq!(retried.child.session_id, child_id);

    // Reusing the identity with different options fails closed.
    let mut conflicting = delegate_request(child_id);
    conflicting.permissions = SessionDelegationPermissions::Inherit;
    assert_eq!(
        fixture
            .failure_code(
                fixture.parent.id,
                native_delegation_contract::OP_DELEGATE.as_str(),
                serde_json::to_value(conflicting).unwrap(),
            )
            .await,
        "native_delegation_conflict"
    );

    let context: NativeContextResponse = fixture
        .ok(
            fixture.parent.id,
            native_delegation_contract::OP_CONTEXT.as_str(),
            serde_json::json!({}),
        )
        .await;
    assert_eq!(context.depth, 0);
    assert!(
        context
            .children
            .iter()
            .any(|child| child.session_id == child_id)
    );
    assert!(context.agents.iter().any(|agent| agent.default));
    drop(fixture);
}

#[tokio::test]
async fn only_the_delegating_parent_controls_delegated_children() {
    let fixture = Fixture::new().await;
    // A plain child of the parent is not a delegated child.
    let plain = crate::session_operations::create_child(
        &fixture.state,
        SessionChildCreateRequest {
            child_id: SessionId::new(),
            parent_id: fixture.parent.id,
            name: None,
            working_directory: std::env::current_dir().unwrap(),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        fixture
            .failure_code(
                fixture.parent.id,
                native_delegation_contract::OP_RESULT.as_str(),
                serde_json::json!({"session_ids": [plain.id]}),
            )
            .await,
        "native_delegation_not_delegated_child"
    );

    let child_id = SessionId::new();
    let _: NativeAdmissionResponse = fixture
        .ok(
            fixture.parent.id,
            native_delegation_contract::OP_DELEGATE.as_str(),
            serde_json::to_value(delegate_request(child_id)).unwrap(),
        )
        .await;
    // Another session cannot observe or control it.
    let stranger = fixture
        .state
        .sessions
        .create_session(None, std::env::current_dir().unwrap())
        .await
        .unwrap();
    assert_eq!(
        fixture
            .failure_code(
                stranger.id,
                native_delegation_contract::OP_RESULT.as_str(),
                serde_json::json!({"session_ids": [child_id]}),
            )
            .await,
        "native_delegation_not_delegated_child"
    );

    // Interactions route to the parent only for delegated children.
    let routed = TurnExecutionOptions {
        interaction_route: Some(bcode_session_models::ExecutionInteractionRoute {
            version: 1,
            destination_session_id: fixture.parent.id,
        }),
        ..TurnExecutionOptions::default()
    };
    assert!(
        validate_interaction_route(&fixture.state, child_id, &routed)
            .await
            .is_ok()
    );
    assert!(
        validate_interaction_route(&fixture.state, plain.id, &routed)
            .await
            .is_err()
    );
    drop(fixture);
}

#[tokio::test]
async fn a_cancelled_turn_delegates_nothing() {
    let fixture = Fixture::new().await;
    let (ended, request) = (
        TurnCancelState::default(),
        delegate_request(SessionId::new()),
    );
    let child_id = request.child_id;
    ended.cancel().await;
    let answer = native_delegation::by_name::invocation(
        &fixture.state,
        native_delegation::Caller::new(fixture.parent.id, PLUGIN, "call-1", &ended),
        native_delegation_contract::OP_DELEGATE.as_str(),
        serde_json::to_value(request).unwrap(),
    )
    .await;
    assert_eq!(answer, native_delegation::by_name::Answer::Cancelled);
    let child = fixture.state.sessions.session_summary_non_owning(child_id);
    assert!(child.await.is_err());
    drop(fixture);
}

#[tokio::test]
async fn clients_cannot_assert_a_delegation_intent() {
    let fixture = Fixture::new().await;
    let child_id = SessionId::new();
    let result = crate::session_spawning::spawn(
        &fixture.state,
        ClientId::new(),
        SessionSpawnRequest {
            version: 1,
            creation: SessionChildCreateRequest {
                child_id,
                parent_id: fixture.parent.id,
                name: None,
                working_directory: std::env::current_dir().unwrap(),
            },
            worktree_directory: None,
            input: "forged".into(),
            admission: bcode_session_models::TurnAdmissionMetadata::default(),
            auth_profile: None,
            managed: None,
            delegation: Some(Box::new(
                bcode_session_models::delegation::SessionDelegationIntent {
                    version: 1,
                    producer_plugin_id: PLUGIN.into(),
                    invocation_id: "forged".into(),
                    delegating_turn_id: None,
                    permissions: SessionDelegationPermissions::Inherit,
                    cancel_with_turn: false,
                    notify_parent: true,
                },
            )),
        },
    )
    .await;
    assert_eq!(
        result.failure.unwrap().code,
        "session_spawn_delegation_unauthorized"
    );
    assert!(
        fixture
            .state
            .sessions
            .session_summary_non_owning(child_id)
            .await
            .is_err()
    );
    drop(fixture);
}

#[tokio::test]
async fn configured_depth_limits_nested_delegation() {
    let fixture = Fixture::new().await;
    let nested = crate::session_operations::create_child(
        &fixture.state,
        SessionChildCreateRequest {
            child_id: SessionId::new(),
            parent_id: fixture.parent.id,
            name: None,
            working_directory: std::env::current_dir().unwrap(),
        },
    )
    .await
    .unwrap();
    let mut request = delegate_request(SessionId::new());
    request.limits.max_depth = Some(1);
    // The nested session is at depth one, so its child would be at depth two.
    assert_eq!(
        fixture
            .failure_code(
                nested.id,
                native_delegation_contract::OP_DELEGATE.as_str(),
                serde_json::to_value(&request).unwrap(),
            )
            .await,
        "native_delegation_depth_exceeded"
    );
    // Without a configured depth, nesting is unlimited.
    request.limits.max_depth = None;
    let _: NativeAdmissionResponse = fixture
        .ok(
            nested.id,
            native_delegation_contract::OP_DELEGATE.as_str(),
            serde_json::to_value(&request).unwrap(),
        )
        .await;
    drop(fixture);
}

#[tokio::test]
async fn inherited_bypass_narrows_with_the_parent() {
    let fixture = Fixture::new().await;
    let state = &fixture.state;
    let parent = fixture.parent.id;
    let child = SessionId::new();
    permission_mode::set(state, parent, TurnPermissionMode::Bypass).await;
    state
        .delegated_inherit_children
        .lock()
        .unwrap()
        .entry(parent)
        .or_default()
        .insert(child);
    permission_mode::set(state, child, TurnPermissionMode::Bypass).await;
    assert_eq!(
        permission_mode::current(state, child),
        TurnPermissionMode::Bypass
    );
    permission_mode::set(state, parent, TurnPermissionMode::Enforce).await;
    assert_eq!(
        permission_mode::current(state, child),
        TurnPermissionMode::Enforce
    );
    drop(fixture);
}

#[tokio::test]
async fn interrupting_a_delegating_turn_interrupts_only_its_cancel_with_turn_children() {
    let fixture = Fixture::new().await;
    let state = Arc::clone(&fixture.state);
    let child = SessionId::new();
    let (followup_commands, _followups) = mpsc::channel(1);
    let (steering_commands, _steering) = mpsc::channel(1);
    let (cancel_commands, mut cancels) = mpsc::channel(1);
    state.session_runtimes.lock().await.insert(
        child,
        SessionRuntimeHandle {
            followup_commands,
            steering_commands,
            cancel_commands,
            queued_followups: Arc::new(ActivityCounter::new(0)),
            queued_steering: Arc::new(ActivityCounter::new(0)),
            phase: Arc::new(ActivityMutex::new(SessionRuntimePhase::default())),
            current_turn: Arc::new(Mutex::new(Some(RuntimeCurrentTurn {
                interaction_route: None,
                kind: RuntimeOperationKind::ModelTurn,
                client_id: ClientId::new(),
                turn_id: "child-turn".into(),
                cancel_state: Arc::new(TurnCancelState::default()),
                model: None,
                agent_profile: None,
                execution: None,
                selection: None,
                admitted_account: None,
            }))),
        },
    );
    state
        .delegated_turn_dependents
        .lock()
        .unwrap()
        .entry((fixture.parent.id, "parent-turn".into()))
        .or_default()
        .insert(child);
    let receiver = tokio::spawn(async move {
        let command = cancels.recv().await.expect("child cancellation");
        assert_eq!(command.expected_turn_id.as_deref(), Some("child-turn"));
        assert!(command.clear_queue);
        let _ = command.response.send(true);
    });
    // A different turn of the parent leaves the child alone.
    native_delegation::cancel_turn_dependents(&state, fixture.parent.id, "other-turn").await;
    native_delegation::cancel_turn_dependents(&state, fixture.parent.id, "parent-turn").await;
    tokio::time::timeout(Duration::from_secs(5), receiver)
        .await
        .expect("child interrupted")
        .unwrap();
    drop(state);
    drop(fixture);
}

#[tokio::test]
async fn detached_parents_delegate_with_their_own_model_and_auth_profile() {
    let fixture = Fixture::new().await;
    // The parent runs on an explicit selection and credential profile, with no client attached.
    fixture.state.session_model_selections.lock().await.insert(
        fixture.parent.id,
        SessionModelSelection {
            provider_plugin_id: Some("bcode.fake-provider".to_owned()),
            model_id: Some("fake-echo".to_owned()),
            provider_context: bcode_model::ProviderRequestContext {
                auth_profile: Some("parent-profile".to_owned()),
                ..bcode_model::ProviderRequestContext::default()
            },
            ..SessionModelSelection::default()
        },
    );

    let runtime = crate::delegation_runtime_context(&fixture.state, fixture.parent.id)
        .await
        .expect("a detached parent still supplies its own selection");
    assert_eq!(
        runtime.selected_provider_plugin_id.as_deref(),
        Some("bcode.fake-provider")
    );
    assert_eq!(runtime.selected_model_id.as_deref(), Some("fake-echo"));
    assert_eq!(
        runtime.provider_context.auth_profile.as_deref(),
        Some("parent-profile")
    );

    // Children run on that selection, including with an explicit model on the same provider.
    let inherited = SessionId::new();
    let mut explicit_model = delegate_request(SessionId::new());
    explicit_model.model = Some("fake-echo".to_owned());
    let explicit_id = explicit_model.child_id;
    for request in [delegate_request(inherited), explicit_model] {
        let _: NativeAdmissionResponse = fixture
            .ok(
                fixture.parent.id,
                native_delegation_contract::OP_DELEGATE.as_str(),
                serde_json::to_value(request).unwrap(),
            )
            .await;
    }
    let waited: NativeSummariesResponse = fixture
        .ok(
            fixture.parent.id,
            native_delegation_contract::OP_WAIT.as_str(),
            serde_json::json!({
                "session_ids": [inherited, explicit_id],
                "until": NativeWaitUntil::All,
                "timeout_ms": 30_000,
            }),
        )
        .await;
    assert!(!waited.timed_out, "{waited:?}");
    for child in &waited.children {
        assert_eq!(child.status, NativeChildStatus::Settled, "{child:?}");
    }
    drop(fixture);
}

#[tokio::test]
async fn detached_account_does_not_delegate_using_daemon_credentials() {
    let fixture = Fixture::new().await;
    fixture.state.session_model_selections.lock().await.insert(
        fixture.parent.id,
        SessionModelSelection {
            provider_plugin_id: Some("bcode.fake-provider".into()),
            model_id: Some("fake-echo".into()),
            provider_context: bcode_model::ProviderRequestContext {
                account_reference: Some("work".into()),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let child = SessionId::new();
    assert_eq!(
        fixture
            .failure_code(
                fixture.parent.id,
                native_delegation_contract::OP_DELEGATE.as_str(),
                serde_json::to_value(delegate_request(child)).unwrap()
            )
            .await,
        "native_delegation_account_unavailable"
    );
    assert!(
        fixture
            .state
            .sessions
            .session_summary_non_owning(child)
            .await
            .is_err()
    );
    let revision = fixture
        .state
        .sessions
        .session_model_revision(fixture.parent.id)
        .await
        .unwrap();
    let state = &fixture.state;
    let parent = fixture.parent.id;
    let authorize = |revision, launch: Option<bcode_config::ConfigLaunchContext>| async move {
        state
            .session_authorized_account_configs
            .lock()
            .await
            .insert(
                parent,
                crate::provider_accounts::AuthorizedAccountCaller {
                    revision,
                    config: bcode_config::BcodeConfig::default(),
                    launch,
                },
            );
    };
    // A configuration verified for an earlier selection never authorizes the current one.
    authorize(
        revision + 1,
        Some(bcode_config::ConfigLaunchContext::default()),
    )
    .await;
    assert_eq!(
        fixture
            .failure_code(
                fixture.parent.id,
                native_delegation_contract::OP_DELEGATE.as_str(),
                serde_json::to_value(delegate_request(SessionId::new())).unwrap()
            )
            .await,
        "native_delegation_account_unavailable"
    );
    // Without the verifying caller's launch provenance the child could not pin the account on
    // its own turns, so it is refused before any child is created.
    authorize(revision, None).await;
    assert_eq!(
        fixture
            .failure_code(
                fixture.parent.id,
                native_delegation_contract::OP_DELEGATE.as_str(),
                serde_json::to_value(delegate_request(SessionId::new())).unwrap()
            )
            .await,
        "native_delegation_account_unavailable"
    );
    // The configuration the parent's turn verified for this selection carries the account to
    // the child, which revalidates it there (this fixture's configuration has no such account).
    authorize(revision, Some(bcode_config::ConfigLaunchContext::default())).await;
    assert_ne!(
        fixture
            .failure_code(
                fixture.parent.id,
                native_delegation_contract::OP_DELEGATE.as_str(),
                serde_json::to_value(delegate_request(SessionId::new())).unwrap()
            )
            .await,
        "native_delegation_account_unavailable"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_parallel_delegations_all_spawn_their_children() {
    const PARALLEL: usize = 24;
    let fixture = Arc::new(Fixture::new().await);
    let mut tasks = tokio::task::JoinSet::new();
    for index in 0..PARALLEL {
        let fixture = Arc::clone(&fixture);
        tasks.spawn(async move {
            let invocation_id = format!("call-parallel-{index}");
            let request = delegate_request(SessionId::new());
            let child_id = request.child_id;
            let resolution = native_delegation::by_name::invocation(
                &fixture.state,
                native_delegation::Caller {
                    session_id: fixture.parent.id,
                    plugin_id: PLUGIN,
                    invocation_id: &invocation_id,
                    cancel_state: &fixture.cancel_state,
                },
                native_delegation_contract::OP_DELEGATE.as_str(),
                serde_json::to_value(request).unwrap(),
            )
            .await;
            (child_id, resolution)
        });
    }
    let mut children = BTreeSet::new();
    while let Some(joined) = tasks.join_next().await {
        let (child_id, resolution) = joined.unwrap();
        match resolution {
            native_delegation::by_name::Answer::Responded { payload } => {
                let admitted: NativeAdmissionResponse = serde_json::from_value(payload).unwrap();
                assert_eq!(admitted.child.session_id, child_id);
                assert!(!admitted.reused);
                children.insert(child_id);
            }
            other => panic!("parallel delegation {child_id} failed: {other:?}"),
        }
    }
    assert_eq!(children.len(), PARALLEL);
}

async fn delegate_with_invocation_id(
    fixture: &Fixture,
    parent_id: SessionId,
    invocation_id: &str,
    request: NativeDelegateRequest,
) -> native_delegation::by_name::Answer {
    native_delegation::by_name::invocation(
        &fixture.state,
        native_delegation::Caller {
            session_id: parent_id,
            plugin_id: PLUGIN,
            invocation_id,
            cancel_state: &fixture.cancel_state,
        },
        native_delegation_contract::OP_DELEGATE.as_str(),
        serde_json::to_value(request).unwrap(),
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_delegations_respect_max_active_children() {
    const PARALLEL: usize = 12;
    const MAX_ACTIVE: u32 = 3;

    let fixture = Arc::new(Fixture::new().await);
    // Admitted children stay active until released below.
    let held = HeldFakeTurns::hold(&fixture.state, fixture.parent.id).await;

    let barrier = Arc::new(tokio::sync::Barrier::new(PARALLEL));
    let mut tasks = tokio::task::JoinSet::new();
    for index in 0..PARALLEL {
        let fixture = Arc::clone(&fixture);
        let barrier = Arc::clone(&barrier);
        tasks.spawn(async move {
            let invocation_id = format!("call-limit-{index}");
            let mut request = delegate_request(SessionId::new());
            request.limits.max_active_children = MAX_ACTIVE;
            let child_id = request.child_id;
            barrier.wait().await;
            let resolution =
                delegate_with_invocation_id(&fixture, fixture.parent.id, &invocation_id, request)
                    .await;
            (child_id, resolution)
        });
    }

    let mut admitted = BTreeSet::new();
    let mut exhausted = 0_usize;
    while let Some(joined) = tasks.join_next().await {
        let (child_id, resolution) = joined.unwrap();
        match resolution {
            native_delegation::by_name::Answer::Responded { payload } => {
                let response: NativeAdmissionResponse = serde_json::from_value(payload).unwrap();
                assert_eq!(response.child.session_id, child_id);
                assert!(!response.reused);
                assert!(admitted.insert(child_id));
            }
            native_delegation::by_name::Answer::Failed { code, .. } => {
                assert_eq!(code, "native_delegation_active_children_exhausted");
                exhausted += 1;
            }
            other => panic!("unexpected delegation resolution for {child_id}: {other:?}"),
        }
    }

    assert_eq!(admitted.len(), usize::try_from(MAX_ACTIVE).unwrap());
    assert_eq!(exhausted, PARALLEL - usize::try_from(MAX_ACTIVE).unwrap());
    assert!(fixture.state.delegation_reservations.is_empty());
    assert!(
        !fixture
            .state
            .delegation_reservations
            .has_parent_lock(fixture.parent.id)
    );

    let persisted = fixture
        .state
        .sessions
        .query_child_sessions(bcode_session_models::SessionChildQuery {
            parent_id: fixture.parent.id,
            after: None,
            limit: 64,
        })
        .await
        .unwrap();
    assert_eq!(
        persisted.children.len(),
        usize::try_from(MAX_ACTIVE).unwrap()
    );

    // Once the admitted children settle, slots free up and another delegation succeeds.
    held.release();
    let settled: NativeSummariesResponse = fixture
        .ok(
            fixture.parent.id,
            native_delegation_contract::OP_WAIT.as_str(),
            serde_json::json!({
                "session_ids": admitted.iter().copied().collect::<Vec<_>>(),
                "until": NativeWaitUntil::All,
                "timeout_ms": 30_000,
            }),
        )
        .await;
    assert!(!settled.timed_out, "{settled:?}");

    let mut next_request = delegate_request(SessionId::new());
    next_request.limits.max_active_children = MAX_ACTIVE;
    let next_id = next_request.child_id;
    let next: NativeAdmissionResponse = fixture
        .ok(
            fixture.parent.id,
            native_delegation_contract::OP_DELEGATE.as_str(),
            serde_json::to_value(next_request).unwrap(),
        )
        .await;
    assert_eq!(next.child.session_id, next_id);
    assert!(fixture.state.delegation_reservations.is_empty());
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_and_cancelled_delegations_release_reserved_slots() {
    let fixture = Arc::new(Fixture::new().await);

    // 1. Spawn failure after reservation releases the slot.
    let mut bad_dir_request = delegate_request(SessionId::new());
    bad_dir_request.limits.max_active_children = 1;
    bad_dir_request.working_directory = Some(fixture.root.path().join("does-not-exist"));
    assert_eq!(
        fixture
            .failure_code(
                fixture.parent.id,
                native_delegation_contract::OP_DELEGATE.as_str(),
                serde_json::to_value(bad_dir_request).unwrap(),
            )
            .await,
        "native_delegation_spawn_failed"
    );
    assert!(fixture.state.delegation_reservations.is_empty());

    // 2. Post-reservation preparation failure (unknown agent) releases the slot.
    let mut unknown_agent = delegate_request(SessionId::new());
    unknown_agent.limits.max_active_children = 1;
    unknown_agent.agent = Some("nonexistent-delegation-agent".into());
    assert_eq!(
        fixture
            .failure_code(
                fixture.parent.id,
                native_delegation_contract::OP_DELEGATE.as_str(),
                serde_json::to_value(unknown_agent).unwrap(),
            )
            .await,
        "native_delegation_unknown_agent"
    );
    assert!(fixture.state.delegation_reservations.is_empty());

    // 3. Holding an in-flight reservation blocks new children until dropped (cancellation/unwind).
    let reserved_child = SessionId::new();
    let guard = fixture
        .state
        .delegation_reservations
        .reserve_for_test(fixture.parent.id, reserved_child);
    let mut blocked = delegate_request(SessionId::new());
    blocked.limits.max_active_children = 1;
    assert_eq!(
        fixture
            .failure_code(
                fixture.parent.id,
                native_delegation_contract::OP_DELEGATE.as_str(),
                serde_json::to_value(&blocked).unwrap(),
            )
            .await,
        "native_delegation_active_children_exhausted"
    );
    drop(guard);
    assert!(fixture.state.delegation_reservations.is_empty());

    // 4. Aborting a delegation task while waiting on the parent lock cleans up without leaking.
    let parent_lock = fixture
        .state
        .delegation_reservations
        .parent_lock_for_test(fixture.parent.id);
    let locked = parent_lock.lock().await;
    let fixture_for_abort = Arc::clone(&fixture);
    let aborted_task = tokio::spawn(async move {
        let mut req = delegate_request(SessionId::new());
        req.limits.max_active_children = 1;
        fixture_for_abort
            .call(
                fixture_for_abort.parent.id,
                native_delegation_contract::OP_DELEGATE.as_str(),
                serde_json::to_value(req).unwrap(),
            )
            .await
    });
    tokio::task::yield_now().await;
    aborted_task.abort();
    let _ = aborted_task.await;
    drop(locked);
    drop(parent_lock);
    assert!(fixture.state.delegation_reservations.is_empty());
    assert!(
        !fixture
            .state
            .delegation_reservations
            .has_parent_lock(fixture.parent.id)
    );

    // After all failures and cancellations, a subsequent delegation with max_active_children = 1 succeeds.
    let admitted: NativeAdmissionResponse = fixture
        .ok(
            fixture.parent.id,
            native_delegation_contract::OP_DELEGATE.as_str(),
            serde_json::to_value(blocked).unwrap(),
        )
        .await;
    assert!(!admitted.reused);
    assert!(fixture.state.delegation_reservations.is_empty());
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retrying_existing_child_reconciles_without_double_counting() {
    let fixture = Arc::new(Fixture::new().await);
    // Admitted children stay active for the whole test.
    let held = HeldFakeTurns::hold(&fixture.state, fixture.parent.id).await;

    // 1. Persisted active child reconciles on retry under max_active_children = 1, while distinct
    // children are rejected.
    let child_id = SessionId::new();
    let mut first = delegate_request(child_id);
    first.limits.max_active_children = 1;
    let first_payload = serde_json::to_value(&first).unwrap();
    let admitted: NativeAdmissionResponse = fixture
        .ok(
            fixture.parent.id,
            native_delegation_contract::OP_DELEGATE.as_str(),
            first_payload.clone(),
        )
        .await;
    assert_eq!(admitted.child.session_id, child_id);
    assert!(!admitted.reused);

    let mut other = delegate_request(SessionId::new());
    other.limits.max_active_children = 1;
    assert_eq!(
        fixture
            .failure_code(
                fixture.parent.id,
                native_delegation_contract::OP_DELEGATE.as_str(),
                serde_json::to_value(&other).unwrap(),
            )
            .await,
        "native_delegation_active_children_exhausted"
    );

    let retried: NativeAdmissionResponse = fixture
        .ok(
            fixture.parent.id,
            native_delegation_contract::OP_DELEGATE.as_str(),
            first_payload,
        )
        .await;
    assert_eq!(retried.child.session_id, child_id);
    assert!(retried.reused);

    // 2. When a child is both persisted active and reserved in flight, union counting counts it
    // once (not twice), so a second child is admitted under max_active_children = 2.
    let overlapping_guard = fixture
        .state
        .delegation_reservations
        .reserve_for_test(fixture.parent.id, child_id);
    let mut second = delegate_request(SessionId::new());
    second.limits.max_active_children = 2;
    let second_id = second.child_id;
    let second_admitted: NativeAdmissionResponse = fixture
        .ok(
            fixture.parent.id,
            native_delegation_contract::OP_DELEGATE.as_str(),
            serde_json::to_value(second).unwrap(),
        )
        .await;
    assert_eq!(second_admitted.child.session_id, second_id);
    drop(overlapping_guard);

    // 3. Concurrent identical retries for the same fresh child_id under max_active_children = 1
    // both reconcile without double-counting the child against itself.
    let fresh_parent = fixture
        .state
        .sessions
        .create_session(
            Some("retry-parent".into()),
            std::env::current_dir().unwrap(),
        )
        .await
        .unwrap();
    held.also(&fixture.state, fresh_parent.id).await;

    let shared_child_id = SessionId::new();
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..2 {
        let fixture = Arc::clone(&fixture);
        let barrier = Arc::clone(&barrier);
        tasks.spawn(async move {
            let mut request = delegate_request(shared_child_id);
            request.limits.max_active_children = 1;
            barrier.wait().await;
            fixture
                .call(
                    fresh_parent.id,
                    native_delegation_contract::OP_DELEGATE.as_str(),
                    serde_json::to_value(request).unwrap(),
                )
                .await
        });
    }
    let mut responses = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        match joined.unwrap() {
            native_delegation::by_name::Answer::Responded { payload } => {
                let response: NativeAdmissionResponse = serde_json::from_value(payload).unwrap();
                assert_eq!(response.child.session_id, shared_child_id);
                responses.push(response);
            }
            other => panic!("concurrent identical retry failed: {other:?}"),
        }
    }
    assert_eq!(responses.len(), 2);
    assert!(fixture.state.delegation_reservations.is_empty());
    drop(fixture);
}

impl Fixture {
    async fn failure(
        &self,
        session_id: SessionId,
        operation: &str,
        payload: serde_json::Value,
    ) -> (String, String) {
        match self.call(session_id, operation, payload).await {
            native_delegation::by_name::Answer::Failed { code, message } => (code, message),
            other => panic!("{operation} unexpectedly succeeded: {other:?}"),
        }
    }
}

fn git(directory: &std::path::Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=bcode",
            "-c",
            "user.email=bcode@example.com",
        ])
        .args(args)
        .current_dir(directory)
        .status()
        .expect("git runs");
    assert!(status.success(), "git {args:?}");
}

fn repository() -> tempfile::TempDir {
    let repository = tempfile::tempdir().expect("repository");
    git(repository.path(), &["init", "-q", "-b", "main"]);
    std::fs::write(repository.path().join("README.md"), "repo\n").unwrap();
    git(repository.path(), &["add", "README.md"]);
    git(repository.path(), &["commit", "-q", "-m", "initial"]);
    repository
}

#[tokio::test]
async fn delegations_can_run_children_in_a_new_worktree() {
    let fixture = Fixture::new().await;
    let repository = repository();
    let parent = fixture
        .state
        .sessions
        .create_session(
            Some("repo parent".into()),
            repository.path().canonicalize().unwrap(),
        )
        .await
        .unwrap();
    let child_id = SessionId::new();
    let mut request = delegate_request(child_id);
    request.create_worktree = Some(bcode_session_models::delegation::NativeWorktreeCreation {
        name: "lane a".into(),
    });
    let payload = serde_json::to_value(&request).unwrap();
    let admitted: NativeAdmissionResponse = fixture
        .ok(
            parent.id,
            native_delegation_contract::OP_DELEGATE.as_str(),
            payload.clone(),
        )
        .await;
    let worktree = admitted.worktree.expect("created worktree");
    assert!(worktree.created);
    assert!(worktree.path.is_dir());
    assert_eq!(worktree.branch.as_deref(), Some("bcode/lane-a"));
    assert!(worktree.base_commit.is_some());
    let child = fixture
        .state
        .sessions
        .session_summary_non_owning(child_id)
        .await
        .unwrap();
    assert_eq!(child.working_directory, worktree.path);

    // An identical retry reuses the child and its worktree instead of creating another.
    let retried: NativeAdmissionResponse = fixture
        .ok(
            parent.id,
            native_delegation_contract::OP_DELEGATE.as_str(),
            payload,
        )
        .await;
    assert!(retried.reused);
    let reused = retried.worktree.expect("reported worktree");
    assert!(!reused.created);
    assert_eq!(reused.path, worktree.path);

    // Another child asking for the same name gets the next free worktree.
    let mut second = delegate_request(SessionId::new());
    second.create_worktree = request.create_worktree.clone();
    let admitted: NativeAdmissionResponse = fixture
        .ok(
            parent.id,
            native_delegation_contract::OP_DELEGATE.as_str(),
            serde_json::to_value(second).unwrap(),
        )
        .await;
    let other = admitted.worktree.expect("second worktree");
    assert_ne!(other.path, worktree.path);
    assert_eq!(other.branch.as_deref(), Some("bcode/lane-a-2"));
    // Delegation never removes worktrees.
    assert!(worktree.path.is_dir() && other.path.is_dir());
    drop(fixture);
}

#[cfg(unix)]
#[tokio::test]
async fn no_child_starts_in_a_worktree_whose_setup_failed() {
    let fixture = Fixture::new().await;
    let repository = repository();
    std::fs::write(
        repository.path().join("worktree.config.toml"),
        "postSetup = [\"exit 3\"]\n",
    )
    .unwrap();
    let parent = fixture
        .state
        .sessions
        .create_session(None, repository.path().canonicalize().unwrap())
        .await
        .unwrap();
    let child_id = SessionId::new();
    let mut request = delegate_request(child_id);
    request.create_worktree = Some(bcode_session_models::delegation::NativeWorktreeCreation {
        name: "lane".into(),
    });
    let (code, message) = fixture
        .failure(
            parent.id,
            native_delegation_contract::OP_DELEGATE.as_str(),
            serde_json::to_value(&request).unwrap(),
        )
        .await;
    assert_eq!(code, "native_delegation_worktree_failed");
    assert!(message.contains(".bcode/worktrees/lane"), "{message}");
    assert!(message.contains("`postSetup` command 1"), "{message}");
    assert!(!message.contains("exit 3"), "{message}");
    assert!(repository.path().join(".bcode/worktrees/lane").is_dir());
    assert!(
        fixture
            .state
            .sessions
            .session_summary_non_owning(child_id)
            .await
            .is_err(),
        "no child is created"
    );
    drop(fixture);
}

#[tokio::test]
async fn children_can_work_in_another_local_repository() {
    let fixture = Fixture::new().await;
    let home = repository();
    let other = repository();
    let parent = fixture
        .state
        .sessions
        .create_session(None, home.path().canonicalize().unwrap())
        .await
        .unwrap();
    let child_id = SessionId::new();
    let mut request = delegate_request(child_id);
    request.working_directory = Some(other.path().to_path_buf());
    request.worktree = true;
    let _: NativeAdmissionResponse = fixture
        .ok(
            parent.id,
            native_delegation_contract::OP_DELEGATE.as_str(),
            serde_json::to_value(&request).unwrap(),
        )
        .await;
    let child = fixture
        .state
        .sessions
        .session_summary_non_owning(child_id)
        .await
        .unwrap();
    assert_eq!(
        child.working_directory,
        other.path().canonicalize().unwrap()
    );

    // A directory that is not a checkout's top directory is refused with what to do.
    let nested = other.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    let plain = tempfile::tempdir().unwrap();
    for directory in [nested.as_path(), plain.path()] {
        let mut request = delegate_request(SessionId::new());
        request.working_directory = Some(directory.to_path_buf());
        request.worktree = true;
        let (code, message) = fixture
            .failure(
                parent.id,
                native_delegation_contract::OP_DELEGATE.as_str(),
                serde_json::to_value(request).unwrap(),
            )
            .await;
        assert_eq!(code, "native_delegation_spawn_failed");
        assert!(message.contains("top directory"), "{message}");
    }
    drop(fixture);
}

#[tokio::test]
async fn contexts_page_through_every_child_and_can_leave_results_out() {
    let fixture = Fixture::new().await;
    let mut expected = BTreeSet::new();
    for _ in 0..5 {
        let child = SessionId::new();
        let _: NativeAdmissionResponse = fixture
            .ok(
                fixture.parent.id,
                native_delegation_contract::OP_DELEGATE.as_str(),
                serde_json::to_value(delegate_request(child)).unwrap(),
            )
            .await;
        expected.insert(child);
    }
    let _: NativeSummariesResponse = fixture
        .ok(
            fixture.parent.id,
            native_delegation_contract::OP_WAIT.as_str(),
            serde_json::json!({
                "session_ids": expected,
                "until": NativeWaitUntil::All,
                "timeout_ms": 30_000,
            }),
        )
        .await;
    let mut seen = BTreeSet::new();
    let mut after: Option<SessionId> = None;
    for _ in 0..10 {
        let page: NativeContextResponse = fixture
            .ok(
                fixture.parent.id,
                native_delegation_contract::OP_CONTEXT.as_str(),
                serde_json::json!({
                    "children_after": after,
                    "children_limit": 2,
                    "compact": true,
                }),
            )
            .await;
        assert!(page.children.len() <= 2);
        for child in &page.children {
            assert!(seen.insert(child.session_id), "listed once");
            assert_eq!(child.latest_result, None);
            assert!(child.latest_result_truncated, "harness.result has the text");
            assert_eq!(child.status, NativeChildStatus::Settled);
            assert!(child.working_directory.is_some());
        }
        assert_eq!(page.children_truncated, page.children_after.is_some());
        after = page.children_after;
        if after.is_none() {
            break;
        }
    }
    assert_eq!(seen, expected);
    assert_eq!(
        fixture
            .failure_code(
                fixture.parent.id,
                native_delegation_contract::OP_CONTEXT.as_str(),
                serde_json::json!({"children_limit": 0}),
            )
            .await,
        "native_delegation_invalid_request"
    );
    drop(fixture);
}

const GIB: u64 = 1024 * 1024 * 1024;

#[tokio::test]
async fn new_worktrees_are_refused_below_the_free_space_floor() {
    let fixture = Fixture::new().await;
    let repository = repository();
    let parent = fixture
        .state
        .sessions
        .create_session(
            Some("repo parent".into()),
            repository.path().canonicalize().unwrap(),
        )
        .await
        .unwrap();
    let worktrees = repository.path().join(".bcode").join("worktrees");
    let lane = |name: &str| {
        let mut request = delegate_request(SessionId::new());
        request.create_worktree =
            Some(bcode_session_models::delegation::NativeWorktreeCreation { name: name.into() });
        request
    };

    // Below the default floor: refused before anything is created, saying what to do.
    fixture.state.disk_space.set_fixed(Some(GIB));
    let refused = lane("lane a");
    let (code, message) = fixture
        .failure(
            parent.id,
            native_delegation_contract::OP_DELEGATE.as_str(),
            serde_json::to_value(&refused).unwrap(),
        )
        .await;
    assert_eq!(code, crate::native_delegation::DISK_SPACE_LOW);
    assert!(message.contains("1.0 GiB free"), "{message}");
    assert!(message.contains("floor of 4.0 GiB"), "{message}");
    assert!(message.contains("Free space"), "{message}");
    assert!(!worktrees.exists(), "no worktree is created");
    assert!(
        fixture
            .state
            .sessions
            .session_summary_non_owning(refused.child_id)
            .await
            .is_err(),
        "no child is created"
    );
    // A lower configured floor, or none, admits the same reading.
    let mut lowered = lane("lane b");
    lowered.limits.min_free_disk_bytes = GIB / 2;
    let admitted: NativeAdmissionResponse = fixture
        .ok(
            parent.id,
            native_delegation_contract::OP_DELEGATE.as_str(),
            serde_json::to_value(&lowered).unwrap(),
        )
        .await;
    assert!(admitted.worktree.expect("worktree").created);
    let mut disabled = lane("lane c");
    disabled.limits.min_free_disk_bytes = 0;
    let _: NativeAdmissionResponse = fixture
        .ok(
            parent.id,
            native_delegation_contract::OP_DELEGATE.as_str(),
            serde_json::to_value(&disabled).unwrap(),
        )
        .await;

    // Above the floor, the refused request now succeeds unchanged.
    fixture.state.disk_space.set_fixed(Some(5 * GIB));
    let admitted: NativeAdmissionResponse = fixture
        .ok(
            parent.id,
            native_delegation_contract::OP_DELEGATE.as_str(),
            serde_json::to_value(&refused).unwrap(),
        )
        .await;
    assert!(admitted.worktree.expect("worktree").created);
    // Delegations without a new worktree never check space.
    fixture.state.disk_space.set_fixed(Some(0));
    let _: NativeAdmissionResponse = fixture
        .ok(
            parent.id,
            native_delegation_contract::OP_DELEGATE.as_str(),
            serde_json::to_value(delegate_request(SessionId::new())).unwrap(),
        )
        .await;
    drop(fixture);
}

#[tokio::test]
async fn context_reports_free_disk_space_against_the_worktree_floor() {
    let fixture = Fixture::new().await;
    let repository = repository();
    let parent = fixture
        .state
        .sessions
        .create_session(
            Some("repo parent".into()),
            repository.path().canonicalize().unwrap(),
        )
        .await
        .unwrap();
    let context_operation = native_delegation_contract::OP_CONTEXT;
    let context_with = |free: u64| {
        fixture.state.disk_space.set_fixed(Some(free));
        fixture.ok::<NativeContextResponse>(
            parent.id,
            context_operation.as_str(),
            serde_json::json!({"limits": {"max_active_children": 4}}),
        )
    };
    let disk = context_with(10 * GIB).await.disk.expect("disk space");
    assert_eq!(disk.workspace_available_bytes, Some(10 * GIB));
    assert_eq!(disk.min_free_bytes, 4 * GIB);
    // The worktree root (not created yet) is on the workspace's filesystem.
    assert_eq!(disk.worktree_root, None);
    assert!(!disk.worktree_creation_refused);
    let disk = context_with(GIB).await.disk.expect("disk space");
    assert_eq!(disk.workspace_available_bytes, Some(GIB));
    assert!(disk.worktree_creation_refused);
    drop(fixture);
}

#[tokio::test]
async fn refused_delegations_explain_why() {
    let fixture = Fixture::new().await;
    let outside = tempfile::tempdir().expect("non-repository");
    let parent = fixture
        .state
        .sessions
        .create_session(Some("plain".into()), outside.path().canonicalize().unwrap())
        .await
        .unwrap();
    let child_id = SessionId::new();
    let mut request = delegate_request(child_id);
    request.create_worktree = Some(bcode_session_models::delegation::NativeWorktreeCreation {
        name: "lane".into(),
    });
    let (code, message) = fixture
        .failure(
            parent.id,
            native_delegation_contract::OP_DELEGATE.as_str(),
            serde_json::to_value(&request).unwrap(),
        )
        .await;
    assert_eq!(code, "native_delegation_worktree_failed");
    assert!(message.contains("Git repository"), "{message}");
    assert!(
        fixture
            .state
            .sessions
            .session_summary_non_owning(child_id)
            .await
            .is_err()
    );

    fixture.state.session_model_selections.lock().await.insert(
        fixture.parent.id,
        SessionModelSelection {
            provider_plugin_id: Some("bcode.fake-provider".into()),
            model_id: Some("fake-echo".into()),
            provider_context: bcode_model::ProviderRequestContext {
                account_reference: Some("work".into()),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let (code, message) = fixture
        .failure(
            fixture.parent.id,
            native_delegation_contract::OP_DELEGATE.as_str(),
            serde_json::to_value(delegate_request(SessionId::new())).unwrap(),
        )
        .await;
    assert_eq!(code, "native_delegation_account_unavailable");
    assert!(message.contains("no caller configuration"), "{message}");
    assert!(!message.contains('\n'));
    drop(fixture);
}

#[tokio::test]
async fn context_reports_whether_and_how_much_this_session_can_delegate() {
    let fixture = Fixture::new().await;
    let context: NativeContextResponse = fixture
        .ok(
            fixture.parent.id,
            native_delegation_contract::OP_CONTEXT.as_str(),
            serde_json::json!({
                "limits": {"max_depth": 2, "max_active_children": 4},
                "delegate_tool": "harness.delegate",
            }),
        )
        .await;
    assert_eq!(context.remaining_depth, Some(2));
    assert_eq!(context.active_children, 0);
    assert_eq!(context.active_children_headroom, 4);
    assert_eq!(context.can_delegate, Some(true));

    let nested = crate::session_operations::create_child(
        &fixture.state,
        SessionChildCreateRequest {
            child_id: SessionId::new(),
            parent_id: fixture.parent.id,
            name: None,
            working_directory: std::env::current_dir().unwrap(),
        },
    )
    .await
    .unwrap();
    let deepest = crate::session_operations::create_child(
        &fixture.state,
        SessionChildCreateRequest {
            child_id: SessionId::new(),
            parent_id: nested.id,
            name: None,
            working_directory: std::env::current_dir().unwrap(),
        },
    )
    .await
    .unwrap();
    let context: NativeContextResponse = fixture
        .ok(
            deepest.id,
            native_delegation_contract::OP_CONTEXT.as_str(),
            serde_json::json!({
                "limits": {"max_depth": 2, "max_active_children": 4},
                "delegate_tool": "harness.delegate",
            }),
        )
        .await;
    assert_eq!(context.depth, 2);
    assert_eq!(context.remaining_depth, Some(0));
    assert_eq!(context.can_delegate, Some(false));

    // Without a named tool, delegation ability is not asserted.
    let context: NativeContextResponse = fixture
        .ok(
            fixture.parent.id,
            native_delegation_contract::OP_CONTEXT.as_str(),
            serde_json::json!({}),
        )
        .await;
    assert_eq!(context.can_delegate, None);
    assert_eq!(context.remaining_depth, None);
    drop(fixture);
}

#[tokio::test]
async fn only_delegated_children_answer_their_parent_agent() {
    use bcode_plugin_sdk::prompt_contribution::PromptAudience;
    let fixture = Fixture::new().await;
    let delegated = SessionId::new();
    let _: NativeAdmissionResponse = fixture
        .ok(
            fixture.parent.id,
            native_delegation_contract::OP_DELEGATE.as_str(),
            serde_json::to_value(delegate_request(delegated)).unwrap(),
        )
        .await;
    // An ordinary child is opened and read by people directly.
    let ordinary = crate::session_operations::create_child(
        &fixture.state,
        SessionChildCreateRequest {
            child_id: SessionId::new(),
            parent_id: fixture.parent.id,
            name: None,
            working_directory: std::env::current_dir().unwrap(),
        },
    )
    .await
    .unwrap();
    let audience = |id| crate::prompt_contributions::audience(&fixture.state, id);
    assert_eq!(audience(delegated).await, PromptAudience::ParentAgent);
    assert_eq!(audience(ordinary.id).await, PromptAudience::User);
    assert_eq!(audience(fixture.parent.id).await, PromptAudience::User);
    drop(fixture);
}

/// Leave what a daemon that died during a tool call leaves in `child_id`: a started turn whose
/// work is recorded as running, and no one running it.
async fn leave_turn_cut_off(state: &ServerState, child_id: SessionId, turn_id: &str) {
    let submission = bcode_session_models::SubmissionId("cut-off".into());
    let sessions = &state.sessions;
    sessions
        .accept_submission(
            child_id,
            bcode_session_models::PromptSubmission {
                id: submission.clone(),
                client_id: ClientId::new(),
                text: "watch the job".into(),
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
                requested_placement: bcode_session_models::SubmissionPlacement::FollowUp,
                target: bcode_session_models::SubmissionTarget::OwnTurn {
                    turn_id: bcode_session_models::TurnId(turn_id.into()),
                },
                execution_descriptor: None,
                redirected_from: None,
                steering_refusal: None,
                work: None,
            },
        )
        .await
        .unwrap();
    sessions
        .activate_submission(child_id, submission)
        .await
        .unwrap();
    let turn_work = WorkId::new("model_cut-off");
    for (work_id, kind, label, parent) in [
        (
            turn_work.clone(),
            RuntimeWorkKind::ModelTurn,
            format!("model turn {turn_id}"),
            None,
        ),
        (
            WorkId::new("tool_call_job_wait"),
            RuntimeWorkKind::Tool,
            "shell.job".to_owned(),
            Some(turn_work.clone()),
        ),
    ] {
        sessions
            .append_event(
                child_id,
                SessionEventKind::RuntimeWorkStarted {
                    work_id,
                    kind,
                    label,
                    tool_call_id: None,
                    plugin_id: None,
                    service_interface: None,
                    operation: None,
                    parent_work_id: parent,
                    started_at_ms: Some(current_unix_millis()),
                    cancellable: true,
                },
            )
            .await
            .unwrap();
    }
    sessions
        .append_model_turn_started(child_id, turn_id.into())
        .await
        .unwrap();
    state.session_runtimes.lock().await.remove(&child_id);
}

#[tokio::test]
async fn continuing_a_child_cut_off_by_a_stopped_daemon_settles_its_turn_and_runs() {
    let fixture = Fixture::new().await;
    let child_id = SessionId::new();
    let _: NativeAdmissionResponse = fixture
        .ok(
            fixture.parent.id,
            native_delegation_contract::OP_DELEGATE.as_str(),
            serde_json::to_value(delegate_request(child_id)).unwrap(),
        )
        .await;
    let wait = serde_json::json!({
        "session_ids": [child_id],
        "until": NativeWaitUntil::All,
        "timeout_ms": 30_000,
    });
    let _: NativeSummariesResponse = fixture
        .ok(
            fixture.parent.id,
            native_delegation_contract::OP_WAIT.as_str(),
            wait.clone(),
        )
        .await;

    let turn_id = "cut-off-turn";
    leave_turn_cut_off(&fixture.state, child_id, turn_id).await;

    let _: NativeAdmissionResponse = fixture
        .ok(
            fixture.parent.id,
            native_delegation_contract::OP_CONTINUE_CHILD.as_str(),
            serde_json::json!({
                "session_id": child_id,
                "prompt": "echo-all picked up again",
                "idempotency_key": "resume",
            }),
        )
        .await;
    let waited: NativeSummariesResponse = fixture
        .ok(
            fixture.parent.id,
            native_delegation_contract::OP_WAIT.as_str(),
            wait,
        )
        .await;
    assert!(!waited.timed_out, "{waited:?}");
    assert!(
        waited.children[0]
            .latest_result
            .as_deref()
            .is_some_and(|text| text.contains("picked up again")),
        "{:?}",
        waited.children[0]
    );
    let ended = fixture
        .state
        .sessions
        .session_turn_evidence(child_id, turn_id)
        .await
        .unwrap()
        .into_iter()
        .filter(|event| matches!(event.kind, SessionEventKind::ModelTurnFinished { .. }))
        .count();
    assert_eq!(ended, 1, "the cut-off turn is settled once");
    drop(fixture);
}
