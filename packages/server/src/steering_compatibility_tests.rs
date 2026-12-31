//! Behavioral coverage for steering a running turn from another client connection.

use crate::{
    ActivityCounter, ActivityMutex, Arc, ClientId, ClientRuntimeContext, Mutex,
    RuntimeCommandContext, SessionId, SessionManager, SessionRuntimeHandle, SessionRuntimePhase,
    TurnCancelState, TurnExecutionOptions, admission_model_selection, begin_current_turn,
    enqueue_prompt_submission,
};
use bcode_session_models::{
    SteeringRefusal, SubmissionId, SubmissionPlacement, SubmissionRecord, SubmissionTarget,
    TurnAdmissionMetadata, TurnPermissionMode,
};
use std::collections::BTreeMap;
use tokio::sync::mpsc;

const POOL: &str = "openai";

fn candidate(profile: &str) -> bcode_model::ProviderAuthCandidate {
    bcode_model::ProviderAuthCandidate {
        profile: Some(profile.into()),
        auth: bcode_model::ProviderAuthContext {
            profile: Some(profile.into()),
            scheme: Some("chatgpt".into()),
            ..Default::default()
        },
        env: BTreeMap::new(),
    }
}

/// A client launched against the shared auth pool, whose pool routing chose `selected` when it
/// connected, with its own wrapper environment.
fn pooled_client(selected: &str, reason: &str, env: &[(&str, &str)]) -> ClientRuntimeContext {
    let candidates = vec![candidate("account-a"), candidate("account-b")];
    let chosen = candidates
        .iter()
        .find(|candidate| candidate.profile.as_deref() == Some(selected))
        .cloned()
        .unwrap();
    let env = env
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    ClientRuntimeContext {
        provider_context: bcode_model::ProviderRequestContext {
            model_profile: Some("astra".into()),
            auth_profile: Some(selected.into()),
            auth_pool: Some(POOL.into()),
            auth_pool_selection_reason: Some(reason.into()),
            auth: Some(chosen.auth),
            auth_candidates: candidates,
            env: env.clone(),
            ..Default::default()
        },
        process_env: env,
        ..ClientRuntimeContext::default()
    }
}

fn interactive(execution: TurnExecutionOptions) -> TurnAdmissionMetadata {
    TurnAdmissionMetadata {
        execution,
        ..Default::default()
    }
}

fn bypass_build() -> TurnExecutionOptions {
    TurnExecutionOptions {
        agent_profile: Some("build".into()),
        permission_mode: TurnPermissionMode::Bypass,
        reasoning: Some(Box::default()),
        ..Default::default()
    }
}

struct Running {
    state: Arc<crate::ServerState>,
    session_id: SessionId,
    _workspace: tempfile::TempDir,
    /// The runtime's command receivers; a closed channel marks the runtime as gone.
    _receivers: Box<dyn std::any::Any + Send + Sync>,
}

/// Start a model turn admitted by `owner`, then freeze its account routing the way turn setup
/// does: pool routing picks `routed` and replaces the auth, environment and selection reason.
async fn running_turn(owner: ClientRuntimeContext, routed: &str) -> Running {
    Box::pin(running_turn_with(owner, routed, bypass_build())).await
}

async fn running_turn_with(
    owner: ClientRuntimeContext,
    routed: &str,
    execution: TurnExecutionOptions,
) -> Running {
    let workspace = tempfile::tempdir().unwrap();
    let sessions = SessionManager::persistent(workspace.path().join("sessions")).unwrap();
    let session = sessions
        .create_session(None, std::env::current_dir().unwrap())
        .await
        .unwrap();
    let state = Arc::new(crate::tests::test_server_state(sessions));
    let (followup_commands, followups) = mpsc::channel(8);
    let mut followups = crate::FollowupQueue::new(followups);
    let (steering_commands, mut steering) = mpsc::channel(8);
    let (cancel_commands, mut cancels) = mpsc::channel(8);
    let current = Arc::new(Mutex::new(None));
    let queued = Arc::new(ActivityCounter::new(0));
    state.session_runtimes.lock().await.insert(
        session.id,
        SessionRuntimeHandle {
            followup_commands,
            steering_commands,
            cancel_commands,
            queued_followups: Arc::clone(&queued),
            queued_steering: Arc::new(ActivityCounter::new(0)),
            phase: Arc::new(ActivityMutex::new(SessionRuntimePhase::ProviderActive)),
            current_turn: Arc::clone(&current),
        },
    );
    let owner_id = ClientId::new();
    state
        .client_runtime_contexts
        .lock()
        .await
        .insert(owner_id, owner.clone());
    let mut selection = Box::pin(admission_model_selection(
        &state,
        session.id,
        Some(owner),
        &execution,
    ))
    .await;
    let context = RuntimeCommandContext::new(
        &mut followups,
        &mut steering,
        &mut cancels,
        &queued,
        Arc::clone(&current),
    );
    begin_current_turn(
        &context,
        owner_id,
        "running".into(),
        Arc::new(TurnCancelState::default()),
        |_| execution.clone(),
    )
    .await;
    drop(context);
    let mut guard = current.lock().await;
    let turn = guard.as_mut().unwrap();
    turn.record_admitted_selection(&selection);
    let routed = candidate(routed);
    let provider = &mut selection.provider_context;
    provider.auth_profile.clone_from(&routed.profile);
    provider.auth = Some(routed.auth);
    provider.env = routed.env;
    provider.auth_pool_selection_reason = Some("strategy".into());
    provider.account_routing_frozen = true;
    selection.native_default = false;
    turn.selection = Some(selection);
    drop(guard);
    Running {
        state,
        session_id: session.id,
        _workspace: workspace,
        _receivers: Box::new((followups, steering, cancels)),
    }
}

impl Running {
    async fn steer_from(
        &self,
        client: ClientRuntimeContext,
        id: &str,
        execution: TurnExecutionOptions,
    ) -> SubmissionRecord {
        let client_id = ClientId::new();
        self.state
            .client_runtime_contexts
            .lock()
            .await
            .insert(client_id, client);
        Box::pin(enqueue_prompt_submission(
            &self.state,
            self.session_id,
            client_id,
            SubmissionId(id.into()),
            "whats the overall progress so far?".into(),
            SubmissionPlacement::Steer,
            false,
            interactive(execution),
        ))
        .await
        .unwrap();
        self.state
            .sessions
            .submission(self.session_id, SubmissionId(id.into()))
            .await
            .unwrap()
            .unwrap()
    }
}

fn steers(record: &SubmissionRecord) -> bool {
    matches!(record.submission.target, SubmissionTarget::Steering { .. })
}

#[tokio::test]
async fn reconnecting_client_with_equivalent_configuration_steers_the_running_turn() {
    let owner = pooled_client("account-a", "priming", &[]);
    let running = Box::pin(running_turn(owner, "account-b")).await;
    // Hours later another wrapper reconnects: routing state moved on, and its shell differs.
    let reconnected = pooled_client(
        "account-a",
        "strategy",
        &[("OPENAI_BASE_URL", "https://example.invalid/v1")],
    );
    let record = running
        .steer_from(reconnected, "progress", bypass_build())
        .await;
    drop(running);
    assert!(steers(&record), "{:?}", record.submission.target);
    assert_eq!(record.submission.steering_refusal, None);
    assert_eq!(
        bcode_session_view::pending_submission_label(&record.submission),
        "Steer · waiting for next step"
    );
}

/// Steering that asks for something the running turn does not honor runs after it, and its
/// label says so and why.
async fn assert_refused(
    running: &Running,
    client: ClientRuntimeContext,
    id: &str,
    execution: TurnExecutionOptions,
    reason: SteeringRefusal,
    label: &str,
) {
    let record = running.steer_from(client, id, execution).await;
    assert!(!steers(&record), "{id} must not steer");
    assert_eq!(record.submission.steering_refusal, Some(reason), "{id}");
    let live = reason != SteeringRefusal::NoRunningTurn;
    assert_eq!(
        crate::open_work::input_waiting(&running.state, running.session_id).await,
        live
    );
    assert_eq!(
        crate::open_work::directions_waiting(&running.state, running.session_id).await,
        live
    );
    assert_eq!(
        bcode_session_view::pending_submission_label(&record.submission),
        label
    );
}

#[tokio::test]
async fn steering_that_asks_for_another_model_or_account_runs_after_the_turn() {
    let owner = pooled_client("account-a", "priming", &[]);
    let running = Box::pin(running_turn(owner.clone(), "account-b")).await;
    assert_refused(
        &running,
        owner.clone(),
        "model",
        TurnExecutionOptions {
            model_id: Some("another-model".into()),
            ..bypass_build()
        },
        SteeringRefusal::DifferentModel,
        "Follow-up · after this turn, steering needs the same model",
    )
    .await;
    let mut other_pool = owner.clone();
    other_pool.provider_context.auth_pool = Some("work".into());
    assert_refused(
        &running,
        other_pool,
        "pool",
        bypass_build(),
        SteeringRefusal::DifferentAccount,
        "Follow-up · after this turn, steering needs the same account",
    )
    .await;
    let mut external = owner;
    external.provider_context.external_auth_binding = Some("connection".into());
    assert_refused(
        &running,
        external,
        "external",
        bypass_build(),
        SteeringRefusal::DifferentAccount,
        "Follow-up · after this turn, steering needs the same account",
    )
    .await;
}

#[tokio::test]
async fn steering_never_escalates_the_running_turn_permissions_or_agent() {
    let owner = pooled_client("account-a", "priming", &[]);
    let enforcing = TurnExecutionOptions {
        permission_mode: TurnPermissionMode::Enforce,
        ..bypass_build()
    };
    let running = Box::pin(running_turn_with(
        owner.clone(),
        "account-a",
        enforcing.clone(),
    ))
    .await;
    assert_refused(
        &running,
        owner.clone(),
        "bypass",
        bypass_build(),
        SteeringRefusal::DifferentPermissions,
        "Follow-up · after this turn, steering can't change permissions",
    )
    .await;
    assert_refused(
        &running,
        owner.clone(),
        "pre-approved",
        TurnExecutionOptions {
            pre_approved_tools: vec!["shell.exec".into()],
            ..enforcing.clone()
        },
        SteeringRefusal::DifferentPermissions,
        "Follow-up · after this turn, steering can't change permissions",
    )
    .await;
    assert_refused(
        &running,
        owner.clone(),
        "agent",
        TurnExecutionOptions {
            agent_profile: Some("plan".into()),
            ..enforcing.clone()
        },
        SteeringRefusal::DifferentAgent,
        "Follow-up · after this turn, steering needs the same agent",
    )
    .await;
    // The same policy still steers.
    let record = running.steer_from(owner, "same", enforcing).await;
    drop(running);
    assert!(steers(&record), "{:?}", record.submission.target);
}

#[tokio::test]
async fn steering_with_nothing_running_says_it_starts_a_turn() {
    let owner = pooled_client("account-a", "priming", &[]);
    let running = Box::pin(running_turn(owner.clone(), "account-a")).await;
    *running
        .state
        .session_runtimes
        .lock()
        .await
        .get(&running.session_id)
        .unwrap()
        .current_turn
        .lock()
        .await = None;
    assert_refused(
        &running,
        owner,
        "idle",
        bypass_build(),
        SteeringRefusal::NoRunningTurn,
        "Follow-up · nothing was running to steer",
    )
    .await;
}

#[tokio::test]
async fn admitting_client_steers_its_own_turn_after_routing_freezes() {
    // Routing picks the very account the client preselected; freezing still rewrites the
    // selection reason and replaces the shell environment with the candidate's.
    let owner = pooled_client("account-a", "priming", &[("AWS_REGION", "us-east-1")]);
    let running = Box::pin(running_turn(owner.clone(), "account-a")).await;
    let record = running.steer_from(owner, "own", bypass_build()).await;
    drop(running);
    assert!(steers(&record), "{:?}", record.submission.target);
}
