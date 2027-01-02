//! Canonical adapter contract tests. These fixtures never invoke native programs.
use bcode_harness_models::*;
use bcode_session_models::{
    SessionId,
    external_harness::{ExternalHarnessOwner, ExternalHarnessRequest, ExternalHarnessResponse},
};

fn request() -> HarnessRequest {
    let session_id = SessionId::new().to_string();
    HarnessRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: "open".into(),
        instance: HarnessInstance {
            instance_id: "instance".into(),
            plugin_id: "fixture".into(),
            executable: "/not/invoked".into(),
            config_namespace: "/fixture".into(),
            auth: HarnessAuthBinding {
                provider_id: "fixture".into(),
                profile: "native".into(),
                credential_namespace: "fixture".into(),
                custody: HarnessAuthCustody::NativeManaged,
            },
        },
        kind: HarnessRequestKind::Open {
            request: HarnessOpenRequest {
                context: None,
                open_id: "open".into(),
                session_id,
                generation: 1,
                working_directory: "/workspace".into(),
                resume: None,
                parent_assistance: None,
                bridged_tools: Vec::new(),
            },
        },
    }
}

#[test]
fn canonical_delivery_contract_retains_full_open_and_rejects_auth() {
    let mut input = request();
    let retained = ExternalHarnessRequest::from_request(&input).unwrap();
    assert_eq!(
        serde_json::to_value(retained.request().unwrap()).unwrap(),
        serde_json::to_value(&input).unwrap()
    );
    input.kind = HarnessRequestKind::AuthStatus { verify: false };
    assert!(ExternalHarnessRequest::from_request(&input).is_err());
    input.kind = HarnessRequestKind::Inspect;
    assert!(ExternalHarnessRequest::from_request(&input).is_err());
}

#[test]
fn recorded_result_preserves_correlation_without_native_redispatch() {
    let input = request();
    let HarnessRequestKind::Open { request: open } = &input.kind else {
        panic!("fixture")
    };
    let response = HarnessServiceResponse {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: input.request_id.clone(),
        operation: HarnessOperation::Open,
        kind: HarnessServiceResponseKind::Opened {
            response: HarnessSessionBinding {
                schema_version: HARNESS_SCHEMA_VERSION,
                session_id: open.session_id.clone(),
                instance_id: input.instance.instance_id.clone(),
                native_session_id: "native-observed".into(),
                native_version: "fixture-v1".into(),
                generation: 1,
            },
        },
    };
    let retained = ExternalHarnessResponse::from_response(&input, &response).unwrap();
    retained.response().unwrap().validate_for(&input).unwrap();
    assert_eq!(
        serde_json::to_value(retained.response().unwrap()).unwrap(),
        serde_json::to_value(response).unwrap()
    );
}

#[test]
fn generation_is_not_a_substitute_for_full_owner_identity() {
    let owner = ExternalHarnessOwner {
        session_id: SessionId::new(),
        generation: 1,
        artifact_id: "artifact".into(),
        daemon_id: "daemon-a".into(),
    };
    owner.validate().unwrap();
    let mut other = owner.clone();
    other.daemon_id = "daemon-b".into();
    assert_ne!(owner, other);
    other = owner.clone();
    other.artifact_id = "different-artifact".into();
    assert_ne!(owner, other);
}

#[tokio::test]
async fn prepared_confirmation_question_and_lifecycle_require_exact_live_cursor() {
    Box::pin(check_prepared_observation_cursor()).await;
}

pub fn accepted(owner: &ExternalHarnessOwner) -> HarnessServiceResponseKind {
    receipt(owner, HarnessDeliveryState::NativeAccepted)
}

pub fn receipt(
    owner: &ExternalHarnessOwner,
    state: HarnessDeliveryState,
) -> HarnessServiceResponseKind {
    HarnessServiceResponseKind::Receipt {
        response: HarnessReceipt {
            submission_id: "submit".into(),
            attempt_id: "attempt".into(),
            session_id: owner.session_id.to_string(),
            generation: owner.generation,
            state,
            native_request_id: None,
        },
    }
}

/// Deliver the message `submit`, with this outcome.
async fn record_prepared_submission(
    sessions: &bcode_session::SessionManager,
    owner: &ExternalHarnessOwner,
    instance: &HarnessInstance,
    prepared: &HarnessPreparedSession,
    outcome: HarnessServiceResponseKind,
) {
    let submission = HarnessRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: "submit".into(),
        instance: instance.clone(),
        kind: HarnessRequestKind::Submit {
            target: HarnessSessionTarget::Prepared {
                session: prepared.clone(),
            },
            submission: HarnessSubmission {
                submission_id: "submit".into(),
                attempt_id: "attempt".into(),
                session_id: owner.session_id.to_string(),
                generation: owner.generation,
                text: "fixture-only".into(),
                placement: HarnessPlacement::NextTurn,
            },
        },
    };
    sessions
        .claim_external_harness_request(owner, &submission)
        .await
        .unwrap();
    sessions
        .complete_external_harness_request(
            owner,
            &submission,
            &HarnessServiceResponse {
                schema_version: HARNESS_SCHEMA_VERSION,
                request_id: "submit".into(),
                operation: HarnessOperation::Submit,
                kind: outcome,
            },
        )
        .await
        .unwrap();
}

#[derive(Clone)]
struct AttachmentPollTransport {
    calls: std::sync::Arc<tokio::sync::Mutex<Vec<Option<String>>>>,
    owner: ExternalHarnessOwner,
}
impl super::ManagedHarnessTransport for AttachmentPollTransport {
    async fn invoke(
        &self,
        request: &HarnessRequest,
    ) -> Result<HarnessServiceResponse, super::ManagedHarnessError> {
        let HarnessRequestKind::Observe { request: query } = &request.kind else {
            panic!("only native Observe allowed")
        };
        query
            .target
            .validate_owner(&self.owner.session_id.to_string(), 1)
            .unwrap();
        let index = {
            let mut calls = self.calls.lock().await;
            let index = calls.len();
            assert_eq!(query.after, (index > 0).then(|| format!("poll-{index}")));
            calls.push(query.after.clone());
            index
        };
        Ok(HarnessServiceResponse {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: request.request_id.clone(),
            operation: HarnessOperation::Observe,
            kind: HarnessServiceResponseKind::Observations {
                response: HarnessObservationPage {
                    live: Vec::new(),
                    approval_inputs: Vec::new(),
                    native_calls: Vec::new(),
                    retention: None,
                    hydration_requests: Vec::new(),
                    inventory_page: None,
                    observations: if index == 0 {
                        Vec::new()
                    } else {
                        vec![HarnessObservation {
                            observation_id: format!("poll-output-{index}"),
                            session_id: self.owner.session_id.to_string(),
                            generation: 1,
                            native_correlations: Vec::new(),
                            completeness: HarnessCompleteness::Complete,
                            kind: HarnessObservationKind::Diagnostic {
                                code: "native_output".into(),
                                message: "UI receives native output".into(),
                            },
                        }]
                    },
                    next_after: Some(format!("poll-{}", index + 1)),
                    completeness: HarnessCompleteness::Complete,
                    status: HarnessExecutionStatus {
                        connectivity: HarnessConnectivity::Connected,
                        activity: HarnessActivity::Running,
                        attention: HarnessAttention::None,
                        continuation: HarnessContinuation::Available,
                        completeness: HarnessCompleteness::Complete,
                    },
                },
            },
        })
    }
}

#[tokio::test]
async fn attachment_poll_commits_empty_cursor_before_next_native_observe() {
    let (_root, sessions, durable, opening, _) = Box::pin(prepared_observation_fixture()).await;
    let mut state = std::sync::Arc::new(crate::tests::test_server_state(sessions.clone()));
    {
        let state = std::sync::Arc::get_mut(&mut state).unwrap();
        state
            .daemon_status
            .instance_id
            .clone_from(&durable.daemon_id);
        state
            .daemon_status
            .build_fingerprint
            .clone_from(&durable.artifact_id);
        state.daemon_status.artifact_id = Some(bcode_ipc::ArtifactId::current());
    }
    let store = super::CanonicalHarnessStore::new(&state);
    let owner = store.current_owner(durable.session_id).await.unwrap();
    drop(store);
    let calls = std::sync::Arc::default();
    let transport = AttachmentPollTransport {
        calls: std::sync::Arc::clone(&calls),
        owner: durable.clone(),
    };
    let runtime =
        super::ManagedHarnessRuntime::new(super::CanonicalHarnessStore::new(&state), transport);
    let app = super::ManagedHarnessApplication::with_owner(
        &state,
        bcode_session_models::ClientId::new(),
        &runtime,
        owner.clone(),
    );
    let query = bcode_plugin_sdk::managed_session::ManagedSessionPollRequest {
        session_id: durable.session_id.into(),
        instance_id: opening.instance.instance_id,
        generation: 1,
        limit: 16,
    };
    app.poll_observations(&query, 0).await.unwrap();
    assert_eq!(
        sessions
            .external_harness_state(&durable)
            .await
            .unwrap()
            .observation_after
            .as_deref(),
        Some("poll-1")
    );
    // Two overlapping attachment polls must select the cursor only after the observer guard.
    let (left, right) = tokio::join!(
        app.poll_observations(&query, 0),
        app.poll_observations(&query, 0)
    );
    left.unwrap();
    right.unwrap();
    assert_eq!(calls.lock().await.len(), 3);
    assert_eq!(
        sessions
            .external_harness_state(&durable)
            .await
            .unwrap()
            .observation_after
            .as_deref(),
        Some("poll-3")
    );
    // Whoever attaches does not wait for a page that somebody else holds.
    let guard = super::application::observation_guard(&owner).unwrap();
    let held = guard.lock().await;
    assert_eq!(app.poll_observations(&query, 0).await.unwrap(), 0);
    drop(held);
    assert_eq!(calls.lock().await.len(), 3);
    assert_attachment_poll_history(&sessions, durable.session_id).await;
    let wrong = bcode_plugin_sdk::managed_session::ManagedSessionPollRequest {
        generation: 2,
        ..query.clone()
    };
    assert!(app.poll_observations(&wrong, 0).await.is_err());
    let wrong = bcode_plugin_sdk::managed_session::ManagedSessionPollRequest {
        instance_id: "foreign".into(),
        ..query
    };
    assert!(app.poll_observations(&wrong, 0).await.is_err());
    assert_eq!(calls.lock().await.len(), 3);
    runtime.verify_owner(&owner).await.unwrap();
    drop(app);
    drop(runtime);
    drop(state);
}

async fn assert_attachment_poll_history(
    sessions: &bcode_session::SessionManager,
    session_id: SessionId,
) {
    // Indexed history aggregates committed native pages up to `limit`; the first empty
    // committed page is skipped but still advances the cursor.
    let page = sessions
        .external_harness_history(session_id, None, 16)
        .await
        .unwrap();
    let observations = page.observations;
    let next = page
        .next_after
        .expect("canonical history always has a continuation");
    let caught_up = sessions
        .external_harness_history(session_id, Some(next.clone()), 16)
        .await
        .unwrap();
    assert_eq!(
        caught_up.observations,
        [] as [bcode_harness_models::HarnessObservation; 0]
    );
    assert_eq!(caught_up.next_after.as_ref(), Some(&next));
    // One observation per read still resumes exactly across the committed pages.
    let mut after = None;
    let mut single = Vec::new();
    loop {
        let page = sessions
            .external_harness_history(session_id, after.clone(), 1)
            .await
            .unwrap();
        let next = page.next_after.expect("canonical history continuation");
        single.extend(page.observations);
        if after.as_ref() == Some(&next) {
            break;
        }
        after = Some(next);
    }
    assert_eq!(single, observations);
    assert_eq!(observations.len(), 2);
    for (event, expected_id) in observations.iter().zip(["poll-output-1", "poll-output-2"]) {
        assert_eq!(event.observation_id, expected_id);
        assert!(
            matches!(&event.kind, HarnessObservationKind::Diagnostic { message, .. }
            if message == "UI receives native output")
        );
    }
}

async fn prepared_observation_fixture() -> (
    tempfile::TempDir,
    bcode_session::SessionManager,
    ExternalHarnessOwner,
    HarnessRequest,
    HarnessPreparedSession,
) {
    Box::pin(submission_fixture(accepted)).await
}

/// A session whose agent was given one message, with this outcome.
pub async fn submission_fixture(
    outcome: impl FnOnce(&ExternalHarnessOwner) -> HarnessServiceResponseKind,
) -> (
    tempfile::TempDir,
    bcode_session::SessionManager,
    ExternalHarnessOwner,
    HarnessRequest,
    HarnessPreparedSession,
) {
    let root = tempfile::tempdir().unwrap();
    let sessions = daemon_sessions(root.path(), "daemon");
    let session = sessions
        .create_session(None, root.path().into())
        .await
        .unwrap();
    let owner = ExternalHarnessOwner {
        session_id: session.id,
        generation: 1,
        artifact_id: "artifact".into(),
        daemon_id: "daemon".into(),
    };
    let (opening, prepared) = Box::pin(give_message(
        &sessions,
        &owner,
        None,
        root.path(),
        outcome(&owner),
    ))
    .await;
    (root, sessions, owner, opening, prepared)
}

/// The sessions stored at `root`, as `daemon` opens them.
pub fn daemon_sessions(root: &std::path::Path, daemon: &str) -> bcode_session::SessionManager {
    bcode_session::SessionManager::persistent_with_metrics_and_lease_owner(
        root,
        bcode_metrics::MetricsRegistry::disabled(),
        bcode_session::lease::SessionLeaseOwnerContext {
            build_fingerprint: Some("artifact".into()),
            daemon_instance_id: Some(daemon.into()),
            ..bcode_session::lease::SessionLeaseOwnerContext::default()
        },
    )
    .unwrap()
}

/// Open a native agent for the session of `owner`, which is created below its `parent`, and give it one message, with this outcome.
pub async fn give_message(
    sessions: &bcode_session::SessionManager,
    owner: &ExternalHarnessOwner,
    parent: Option<SessionId>,
    working_directory: &std::path::Path,
    outcome: HarnessServiceResponseKind,
) -> (HarnessRequest, HarnessPreparedSession) {
    let mut opening = request();
    let HarnessRequestKind::Open { request: open } = &mut opening.kind else {
        panic!("fixture")
    };
    open.session_id = owner.session_id.to_string();
    open.working_directory = working_directory.to_str().unwrap().into();
    let capability = HarnessCapability {
        support: HarnessSupportLevel::Supported,
        constraints: vec![],
    };
    let capabilities = HarnessCapabilities {
        model_switch: bcode_harness_models::HarnessCapability::unsupported(),
        permission_mode: bcode_harness_models::HarnessCapability::unsupported(),
        resume: capability.clone(),
        steering: capability.clone(),
        approval: capability.clone(),
        questions: capability.clone(),
        assistance: capability.clone(),
        interrupt: capability.clone(),
        authoritative_settlement: capability.clone(),
        background_continuation: capability.clone(),
        authentication: capability,
    };
    Box::pin(sessions.prepare_external_harness_open(owner, &opening, capabilities, parent))
        .await
        .unwrap();
    sessions
        .claim_external_harness_request(owner, &opening)
        .await
        .unwrap();
    let prepared = HarnessPreparedSession {
        open_id: opening.request_id.clone(),
        session_id: owner.session_id.to_string(),
        instance_id: opening.instance.instance_id.clone(),
        generation: 1,
        native_version: "fixture-v1".into(),
        requested_native_session_id: None,
    };
    sessions
        .complete_external_harness_request(
            owner,
            &opening,
            &HarnessServiceResponse {
                schema_version: HARNESS_SCHEMA_VERSION,
                request_id: opening.request_id.clone(),
                operation: HarnessOperation::Open,
                kind: HarnessServiceResponseKind::Prepared {
                    response: prepared.clone(),
                },
            },
        )
        .await
        .unwrap();
    Box::pin(record_prepared_submission(
        sessions,
        owner,
        &opening.instance,
        &prepared,
        outcome,
    ))
    .await;
    (opening, prepared)
}

/// The first page of an agent that was given a message with [`give_message`].
pub fn first_page(
    owner: &ExternalHarnessOwner,
    prepared: &HarnessPreparedSession,
    kinds: Vec<HarnessObservationKind>,
) -> HarnessObservationPage {
    let binding = HarnessObservationKind::BindingConfirmed {
        open_id: prepared.open_id.clone(),
        binding: HarnessSessionBinding {
            schema_version: HARNESS_SCHEMA_VERSION,
            session_id: owner.session_id.to_string(),
            instance_id: prepared.instance_id.clone(),
            generation: 1,
            native_version: prepared.native_version.clone(),
            native_session_id: "native".into(),
        },
    };
    let kinds = std::iter::once(binding).chain(kinds).collect();
    HarnessObservationPage {
        retention: None,
        ..retained_page(owner, 1, kinds)
    }
}

async fn check_prepared_observation_cursor() {
    let (root, sessions, owner, opening, prepared) = Box::pin(prepared_observation_fixture()).await;
    let binding = HarnessSessionBinding {
        schema_version: HARNESS_SCHEMA_VERSION,
        session_id: owner.session_id.to_string(),
        instance_id: prepared.instance_id.clone(),
        generation: 1,
        native_version: prepared.native_version.clone(),
        native_session_id: "native".into(),
    };
    let first = confirmation_question_page(&owner, &prepared, &binding);
    sessions
        .commit_external_harness_page(&owner, None, &first, Vec::new())
        .await
        .unwrap();
    sessions
        .commit_external_harness_page(&owner, None, &first, Vec::new())
        .await
        .unwrap();
    let current = sessions.external_harness_state(&owner).await.unwrap();
    assert_eq!(
        current.target,
        Some(HarnessSessionTarget::Confirmed {
            session: binding.clone()
        })
    );
    acknowledge_answer_and_interrupt(&sessions, &owner, &opening.instance, binding).await;
    assert_settlement_cursor(&sessions, &owner, &first).await;
    sessions
        .release_idle_session_resources(owner.session_id)
        .await
        .unwrap();
    drop(sessions);
    drop(root);
}

fn confirmation_question_page(
    owner: &ExternalHarnessOwner,
    prepared: &HarnessPreparedSession,
    binding: &HarnessSessionBinding,
) -> HarnessObservationPage {
    let status = HarnessExecutionStatus {
        connectivity: HarnessConnectivity::Connected,
        activity: HarnessActivity::Running,
        attention: HarnessAttention::None,
        continuation: HarnessContinuation::Available,
        completeness: HarnessCompleteness::Complete,
    };
    let event = |id: &str, kind| HarnessObservation {
        observation_id: id.into(),
        session_id: owner.session_id.to_string(),
        generation: 1,
        native_correlations: vec![],
        completeness: HarnessCompleteness::Complete,
        kind,
    };
    HarnessObservationPage {
        live: Vec::new(),
        approval_inputs: Vec::new(),
        native_calls: Vec::new(),
        retention: None,
        hydration_requests: vec![],
        inventory_page: None,
        observations: vec![
            event(
                "confirmation",
                HarnessObservationKind::BindingConfirmed {
                    open_id: prepared.open_id.clone(),
                    binding: binding.clone(),
                },
            ),
            event(
                "question",
                HarnessObservationKind::Interaction {
                    interaction: HarnessInteraction {
                        input_preview: None,
                        tool_name: None,
                        request_id: "native-question".into(),
                        session_id: owner.session_id.to_string(),
                        generation: 1,
                        kind: HarnessInteractionKind::Question,
                        prompt: "Choose".into(),
                        scope: "native question".into(),
                        choices: vec![],
                    },
                },
            ),
            event(
                "running",
                HarnessObservationKind::Status {
                    status: status.clone(),
                },
            ),
        ],
        next_after: Some("running".into()),
        completeness: HarnessCompleteness::Complete,
        status,
    }
}

async fn acknowledge_answer_and_interrupt(
    sessions: &bcode_session::SessionManager,
    owner: &ExternalHarnessOwner,
    instance: &HarnessInstance,
    binding: HarnessSessionBinding,
) {
    let answer = HarnessRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: "answer".into(),
        instance: instance.clone(),
        kind: HarnessRequestKind::Respond {
            target: HarnessSessionTarget::Confirmed {
                session: binding.clone(),
            },
            response: HarnessResponse {
                response_id: "answer".into(),
                request_id: "native-question".into(),
                session_id: owner.session_id.to_string(),
                generation: 1,
                value: HarnessResponseValue::Answer {
                    choice_id: None,
                    text: "safe".into(),
                },
            },
        },
    };
    let interrupt = HarnessRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: "interrupt".into(),
        instance: instance.clone(),
        kind: HarnessRequestKind::Interrupt {
            request: HarnessControlRequest {
                target: HarnessSessionTarget::Confirmed { session: binding },
                mutation_id: "interrupt".into(),
                expected_submission_id: None,
            },
        },
    };
    for request in [&answer, &interrupt] {
        sessions
            .claim_external_harness_request(owner, request)
            .await
            .unwrap();
        sessions
            .complete_external_harness_request(
                owner,
                request,
                &HarnessServiceResponse {
                    schema_version: HARNESS_SCHEMA_VERSION,
                    request_id: request.request_id.clone(),
                    operation: request.kind.operation(),
                    kind: HarnessServiceResponseKind::Acknowledged {
                        mutation_id: request.request_id.clone(),
                    },
                },
            )
            .await
            .unwrap();
    }
}

async fn assert_settlement_cursor(
    sessions: &bcode_session::SessionManager,
    owner: &ExternalHarnessOwner,
    first: &HarnessObservationPage,
) {
    let event = |id: &str, kind| HarnessObservation {
        observation_id: id.into(),
        session_id: owner.session_id.to_string(),
        generation: 1,
        native_correlations: vec![],
        completeness: HarnessCompleteness::Complete,
        kind,
    };
    let mut repeated_prefix = first.clone();
    repeated_prefix.observations.push(event(
        "settled",
        HarnessObservationKind::Settlement {
            native_turn_id: "turn".into(),
        },
    ));
    repeated_prefix.next_after = Some("settled".into());
    assert!(
        sessions
            .commit_external_harness_page(owner, None, &repeated_prefix, Vec::new())
            .await
            .is_err()
    );
    let next = HarnessObservationPage {
        live: Vec::new(),
        approval_inputs: Vec::new(),
        native_calls: Vec::new(),
        retention: None,
        hydration_requests: vec![],
        inventory_page: None,
        observations: vec![event(
            "settled",
            HarnessObservationKind::Settlement {
                native_turn_id: "turn".into(),
            },
        )],
        next_after: Some("settled".into()),
        completeness: HarnessCompleteness::Complete,
        status: first.status.clone(),
    };
    sessions
        .commit_external_harness_page(owner, first.next_after.as_deref(), &next, Vec::new())
        .await
        .unwrap();
}

#[tokio::test]
async fn session_configuration_view_resolves_the_live_owner_of_a_local_snapshot() {
    let (_root, sessions, durable, _opening, _) = Box::pin(prepared_observation_fixture()).await;
    let mut state = std::sync::Arc::new(crate::tests::test_server_state(sessions.clone()));
    {
        let state = std::sync::Arc::get_mut(&mut state).unwrap();
        state
            .daemon_status
            .instance_id
            .clone_from(&durable.daemon_id);
        state
            .daemon_status
            .build_fingerprint
            .clone_from(&durable.artifact_id);
        state.daemon_status.artifact_id = Some(bcode_ipc::ArtifactId::current());
    }
    let store = super::CanonicalHarnessStore::new(&state);
    // Live owners carry the executable artifact while the snapshot records the build fingerprint.
    let owner = store.current_owner(durable.session_id).await.unwrap();
    drop(store);
    assert_ne!(owner.artifact_id, durable.artifact_id);
    let view = super::configuration_views::baseline(&state).unwrap();
    state
        .harness_configuration_views
        .pin(&owner, "open", view.clone())
        .await
        .unwrap();
    assert!(
        super::configuration_views::for_session(&state, durable.session_id)
            .await
            .unwrap()
            .same_config_view(&view)
    );
}

struct CursorResetTransport {
    expected_after: std::sync::Mutex<Option<String>>,
    step: std::sync::atomic::AtomicUsize,
    owner: ExternalHarnessOwner,
}

impl CursorResetTransport {
    fn next_page(
        &self,
        expected: &mut Option<String>,
        step: usize,
        idle: HarnessExecutionStatus,
    ) -> HarnessObservationPage {
        let text_obs = |id: &str, text: &str, seg: &str| HarnessObservation {
            observation_id: id.into(),
            session_id: self.owner.session_id.to_string(),
            generation: 1,
            native_correlations: Vec::new(),
            completeness: HarnessCompleteness::Complete,
            kind: HarnessObservationKind::Text {
                text: text.into(),
                segment_id: Some(seg.into()),
            },
        };
        match step {
            0 => {
                // First turn completes and sets a successor cursor while already idle.
                let observations = vec![text_obs("turn-1-text", "first reply", "seg-1")];
                let retention = bcode_harness_models::HarnessRetentionPage {
                    connection_id: "conn-1".into(),
                    page_id: "page-1".into(),
                    observations_digest: bcode_harness_models::harness_observations_digest(
                        &observations,
                    )
                    .unwrap(),
                };
                *expected = Some("cursor-1".into());
                HarnessObservationPage {
                    live: Vec::new(),
                    approval_inputs: Vec::new(),
                    native_calls: Vec::new(),
                    retention: Some(retention),
                    hydration_requests: Vec::new(),
                    inventory_page: None,
                    observations,
                    next_after: Some("cursor-1".into()),
                    completeness: HarnessCompleteness::Complete,
                    status: idle,
                }
            }
            1 | 2 => {
                // Empty idle poll resets cursor to None while keeping identical Idle status.
                *expected = None;
                HarnessObservationPage {
                    live: Vec::new(),
                    approval_inputs: Vec::new(),
                    native_calls: Vec::new(),
                    retention: None,
                    hydration_requests: Vec::new(),
                    inventory_page: None,
                    observations: Vec::new(),
                    next_after: None,
                    completeness: HarnessCompleteness::Complete,
                    status: idle,
                }
            }
            _ => {
                // Follow-up turn arrives after the cursor reset.
                *expected = Some("cursor-2".into());
                HarnessObservationPage {
                    live: Vec::new(),
                    approval_inputs: Vec::new(),
                    native_calls: Vec::new(),
                    retention: None,
                    hydration_requests: Vec::new(),
                    inventory_page: None,
                    observations: vec![text_obs("turn-2-text", "followup reply", "seg-2")],
                    next_after: Some("cursor-2".into()),
                    completeness: HarnessCompleteness::Complete,
                    status: idle,
                }
            }
        }
    }
}

impl super::ManagedHarnessTransport for CursorResetTransport {
    fn invoke(
        &self,
        request: &HarnessRequest,
    ) -> impl std::future::Future<
        Output = Result<HarnessServiceResponse, super::ManagedHarnessError>,
    > + Send {
        let result = (|| {
            let HarnessRequestKind::Observe { request: observe } = &request.kind else {
                return Err(super::ManagedHarnessError::Unsupported);
            };
            let mut expected = self.expected_after.lock().unwrap();
            if observe.after != *expected {
                return Ok(HarnessServiceResponse {
                    schema_version: HARNESS_SCHEMA_VERSION,
                    request_id: request.request_id.clone(),
                    operation: HarnessOperation::Observe,
                    kind: HarnessServiceResponseKind::Failure {
                        response: bcode_harness_models::HarnessFailure::Uncertain,
                    },
                });
            }
            let idle = HarnessExecutionStatus {
                connectivity: HarnessConnectivity::Connected,
                activity: HarnessActivity::Idle,
                attention: HarnessAttention::None,
                continuation: HarnessContinuation::Unknown,
                completeness: HarnessCompleteness::Complete,
            };
            let step = self.step.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let page = self.next_page(&mut expected, step, idle);
            drop(expected);
            Ok(HarnessServiceResponse {
                schema_version: HARNESS_SCHEMA_VERSION,
                request_id: request.request_id.clone(),
                operation: HarnessOperation::Observe,
                kind: HarnessServiceResponseKind::Observations { response: page },
            })
        })();
        std::future::ready(result)
    }
}

#[tokio::test]
async fn idle_page_that_resets_cursor_commits_so_followup_observations_stay_in_sync() {
    let (_root, sessions, durable, opening, _) = Box::pin(prepared_observation_fixture()).await;
    let mut state = std::sync::Arc::new(crate::tests::test_server_state(sessions.clone()));
    {
        let state = std::sync::Arc::get_mut(&mut state).unwrap();
        state
            .daemon_status
            .instance_id
            .clone_from(&durable.daemon_id);
        state
            .daemon_status
            .build_fingerprint
            .clone_from(&durable.artifact_id);
        state.daemon_status.artifact_id = Some(bcode_ipc::ArtifactId::current());
    }
    let store = super::CanonicalHarnessStore::new(&state);
    let owner = store.current_owner(durable.session_id).await.unwrap();
    drop(store);
    let transport = CursorResetTransport {
        expected_after: std::sync::Mutex::new(None),
        step: std::sync::atomic::AtomicUsize::new(0),
        owner: durable.clone(),
    };
    let runtime =
        super::ManagedHarnessRuntime::new(super::CanonicalHarnessStore::new(&state), transport);
    let app = super::ManagedHarnessApplication::with_owner(
        &state,
        bcode_session_models::ClientId::new(),
        &runtime,
        owner.clone(),
    );
    let query = bcode_plugin_sdk::managed_session::ManagedSessionPollRequest {
        session_id: durable.session_id.into(),
        instance_id: opening.instance.instance_id,
        generation: 1,
        limit: 16,
    };

    // Poll 0: turn 1 completes with cursor-1 and Idle status.
    assert_eq!(app.poll_observations(&query, 0).await.unwrap(), 1);
    assert_eq!(
        sessions
            .external_harness_state(&durable)
            .await
            .unwrap()
            .observation_after
            .as_deref(),
        Some("cursor-1")
    );

    // Poll 1: empty idle poll clears cursor-1 -> None; must commit despite unchanged Idle status.
    assert_eq!(app.poll_observations(&query, 0).await.unwrap(), 0);
    assert_eq!(
        sessions
            .external_harness_state(&durable)
            .await
            .unwrap()
            .observation_after,
        None
    );

    // Poll 2: steady-state idle poll (None -> None) stays in sync without failing.
    assert_eq!(app.poll_observations(&query, 0).await.unwrap(), 0);

    // Poll 3: follow-up turn observations are received and committed.
    assert_eq!(app.poll_observations(&query, 0).await.unwrap(), 1);
    assert_eq!(
        sessions
            .external_harness_state(&durable)
            .await
            .unwrap()
            .observation_after
            .as_deref(),
        Some("cursor-2")
    );
    drop(app);
    drop(runtime);
    drop(state);
}

/// An adapter that retains each page until the host acknowledges exactly what it offered.
struct RetainingTransport {
    pages: std::sync::Mutex<std::collections::VecDeque<HarnessObservationPage>>,
}

impl super::ManagedHarnessTransport for RetainingTransport {
    fn invoke(
        &self,
        request: &HarnessRequest,
    ) -> impl std::future::Future<
        Output = Result<HarnessServiceResponse, super::ManagedHarnessError>,
    > + Send {
        let HarnessRequestKind::Observe { request: observe } = &request.kind else {
            panic!("only native Observe allowed")
        };
        let mut pages = self.pages.lock().unwrap();
        if let Some(ack) = observe
            .retention
            .as_ref()
            .and_then(|context| context.acknowledgment.as_ref())
        {
            let offered = pages.pop_front().unwrap().retention.unwrap();
            assert_eq!(ack.page_id, offered.page_id);
            assert_eq!(ack.observations_digest, offered.observations_digest);
        }
        let page = pages.front().unwrap().clone();
        drop(pages);
        std::future::ready(Ok(HarnessServiceResponse {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: request.request_id.clone(),
            operation: HarnessOperation::Observe,
            kind: HarnessServiceResponseKind::Observations { response: page },
        }))
    }
}

fn retained_page(
    owner: &ExternalHarnessOwner,
    number: usize,
    kinds: Vec<HarnessObservationKind>,
) -> HarnessObservationPage {
    let observations: Vec<_> = kinds
        .into_iter()
        .enumerate()
        .map(|(index, kind)| HarnessObservation {
            observation_id: format!("page-{number}-{index}"),
            session_id: owner.session_id.to_string(),
            generation: 1,
            native_correlations: Vec::new(),
            completeness: HarnessCompleteness::Complete,
            kind,
        })
        .collect();
    HarnessObservationPage {
        live: Vec::new(),
        approval_inputs: Vec::new(),
        native_calls: Vec::new(),
        retention: Some(HarnessRetentionPage {
            connection_id: "connection".into(),
            page_id: format!("page-{number}"),
            observations_digest: harness_observations_digest(&observations).unwrap(),
        }),
        hydration_requests: Vec::new(),
        inventory_page: None,
        next_after: observations.last().map(|item| item.observation_id.clone()),
        observations,
        completeness: HarnessCompleteness::Complete,
        status: HarnessExecutionStatus {
            connectivity: HarnessConnectivity::Connected,
            activity: HarnessActivity::Running,
            attention: HarnessAttention::None,
            continuation: HarnessContinuation::Unknown,
            completeness: HarnessCompleteness::Complete,
        },
    }
}

#[tokio::test]
async fn a_refused_observation_is_skipped_with_a_notice_and_later_output_is_recorded() {
    let (_root, sessions, durable, opening, _) = Box::pin(prepared_observation_fixture()).await;
    let mut state = std::sync::Arc::new(crate::tests::test_server_state(sessions.clone()));
    {
        let state = std::sync::Arc::get_mut(&mut state).unwrap();
        state
            .daemon_status
            .instance_id
            .clone_from(&durable.daemon_id);
        state
            .daemon_status
            .build_fingerprint
            .clone_from(&durable.artifact_id);
        state.daemon_status.artifact_id = Some(bcode_ipc::ArtifactId::current());
    }
    let owner = super::CanonicalHarnessStore::new(&state)
        .current_owner(durable.session_id)
        .await
        .unwrap();
    let work = |id: &str| HarnessObservationKind::Execution {
        event: HarnessExecutionEvent::BackgroundWork {
            work_id: id.into(),
            native_task_id: Some("native-task".into()),
            origin: None,
            parent_work_id: None,
            work_kind: HarnessWorkKind::Subagent,
            label: "Native background work".into(),
            state: HarnessWorkState::Running,
            notification: HarnessNotificationState::Pending,
        },
    };
    let text = |value: &str| HarnessObservationKind::Text {
        segment_id: None,
        text: value.into(),
    };
    // One native task can never have two recorded identities, so page 2 is refused every time.
    let transport = RetainingTransport {
        pages: std::sync::Mutex::new(
            [
                retained_page(&durable, 1, vec![work("work-1")]),
                retained_page(&durable, 2, vec![text("before"), work("work-2")]),
                retained_page(&durable, 3, vec![text("after")]),
            ]
            .into(),
        ),
    };
    let runtime =
        super::ManagedHarnessRuntime::new(super::CanonicalHarnessStore::new(&state), transport);
    let app = super::ManagedHarnessApplication::with_owner(
        &state,
        bcode_session_models::ClientId::new(),
        &runtime,
        owner.clone(),
    );
    let query = bcode_plugin_sdk::managed_session::ManagedSessionPollRequest {
        session_id: durable.session_id.into(),
        instance_id: opening.instance.instance_id,
        generation: 1,
        limit: 16,
    };
    for _ in 0..3 {
        app.poll_observations(&query, 0).await.unwrap();
    }
    let history = sessions
        .external_harness_history(durable.session_id, None, 16)
        .await
        .unwrap()
        .observations;
    let recorded: Vec<_> = history
        .iter()
        .map(|item| match &item.kind {
            HarnessObservationKind::Execution {
                event: HarnessExecutionEvent::BackgroundWork { work_id, .. },
            } => work_id.as_str(),
            HarnessObservationKind::Text { text, .. } => text.as_str(),
            HarnessObservationKind::Diagnostic { code, .. } => code.as_str(),
            other => panic!("unexpected observation: {other:?}"),
        })
        .collect();
    assert_eq!(
        recorded,
        ["work-1", "before", "native_update_skipped", "after"]
    );
    drop(app);
    drop(runtime);
    drop(state);
}

/// A daemon state that owns `durable`.
fn owning_state(
    sessions: &bcode_session::SessionManager,
    durable: &ExternalHarnessOwner,
) -> std::sync::Arc<crate::ServerState> {
    let mut state = crate::tests::test_server_state(sessions.clone());
    state
        .daemon_status
        .instance_id
        .clone_from(&durable.daemon_id);
    state
        .daemon_status
        .build_fingerprint
        .clone_from(&durable.artifact_id);
    state.daemon_status.artifact_id = Some(bcode_ipc::ArtifactId::current());
    std::sync::Arc::new(state)
}

/// Records the refusal of every submission but `unrecorded`, of which it keeps only the claim. Counts
/// how often somebody began to do something with the agent.
struct RefusalStore(
    super::CanonicalHarnessStore,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
);

impl super::ManagedHarnessStore for RefusalStore {
    type OwnershipGuard =
        <super::CanonicalHarnessStore as super::ManagedHarnessStore>::OwnershipGuard;

    async fn acquire(
        &self,
        owner: &super::HarnessOwner,
    ) -> Result<Self::OwnershipGuard, super::ManagedHarnessError> {
        self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.0.acquire(owner).await
    }
    async fn claim(
        &self,
        owner: &super::HarnessOwner,
        request: &HarnessRequest,
    ) -> Result<super::DeliveryClaim, super::ManagedHarnessError> {
        self.0.claim(owner, request).await
    }
    async fn commit(
        &self,
        owner: &super::HarnessOwner,
        request: &HarnessRequest,
        response: &HarnessServiceResponse,
    ) -> Result<(), super::ManagedHarnessError> {
        if request.request_id == "unrecorded" {
            return Err(super::ManagedHarnessError::Storage);
        }
        self.0.commit(owner, request, response).await
    }
    async fn load(
        &self,
        owner: &super::HarnessOwner,
    ) -> Result<super::ManagedSession, super::ManagedHarnessError> {
        self.0.load(owner).await
    }
    async fn uncertain(
        &self,
        owner: &super::HarnessOwner,
        request: &HarnessRequest,
    ) -> Result<(), super::ManagedHarnessError> {
        self.0.uncertain(owner, request).await
    }
    async fn interaction(
        &self,
        owner: &super::HarnessOwner,
        request_id: &str,
    ) -> Result<HarnessInteraction, super::ManagedHarnessError> {
        self.0.interaction(owner, request_id).await
    }
    async fn receipt(
        &self,
        owner: &super::HarnessOwner,
        submission_id: &str,
        attempt_id: &str,
    ) -> Result<Option<HarnessReceipt>, super::ManagedHarnessError> {
        self.0.receipt(owner, submission_id, attempt_id).await
    }
    async fn observations(
        &self,
        owner: &super::HarnessOwner,
        page: &HarnessObservationPage,
    ) -> Result<(), super::ManagedHarnessError> {
        self.0.observations(owner, page).await
    }
    async fn history(
        &self,
        session_id: SessionId,
        after: Option<String>,
        limit: u16,
    ) -> Result<HarnessObservationPage, super::ManagedHarnessError> {
        self.0.history(session_id, after, limit).await
    }
}

/// Admits nothing: a submission whose text names an error fails with it, and any other with
/// storage that does not answer. One that ends with `slow`, or tells to go on in the words of Bcode,
/// gets its answer only when the test gives it. Only the text `new words` is admitted.
#[derive(Clone, Default)]
struct RefusingAdmission(
    std::sync::Arc<std::sync::Mutex<Vec<HarnessRequest>>>,
    std::sync::Arc<tokio::sync::Notify>,
);

impl crate::harness_dispatch::ManagedSessionAdmission for RefusingAdmission {
    fn retained_result<'a>(
        &'a self,
        _: &'a crate::harness_dispatch::ManagedCaller,
        call: &'a bcode_plugin_sdk::managed_session::ManagedSessionCall,
    ) -> crate::harness_dispatch::ManagedSessionTask<'a, Option<HarnessServiceResponse>> {
        let HarnessRequestKind::Submit { submission, .. } = &call.harness.kind else {
            panic!("only submissions are released")
        };
        self.0.lock().unwrap().push(call.harness.clone());
        let error = match submission.text.as_str() {
            "invalid" | "unrecorded" => super::ManagedHarnessError::Invalid,
            "unsupported" => super::ManagedHarnessError::Unsupported,
            "unauthorized" => super::ManagedHarnessError::Unauthorized,
            "new words" => return Box::pin(async { Ok(None) }),
            _ => super::ManagedHarnessError::Storage,
        };
        let waits =
            submission.text.ends_with("slow") || submission.text == crate::usage_limits::GO_ON;
        Box::pin(async move {
            if waits {
                self.1.notified().await;
            }
            Err(error)
        })
    }
    fn existing<'a>(
        &'a self,
        _: &'a crate::harness_dispatch::ManagedCaller,
        call: &'a bcode_plugin_sdk::managed_session::ManagedSessionCall,
    ) -> crate::harness_dispatch::ManagedSessionTask<'a, super::HarnessOwner> {
        let HarnessRequestKind::Submit { submission, .. } = &call.harness.kind else {
            panic!("only submissions are admitted")
        };
        let owner = super::HarnessOwner {
            session_id: call.session_id.unwrap().into(),
            generation: submission.generation,
            artifact_id: "fixture".into(),
            daemon_id: "fixture".into(),
        };
        Box::pin(async { Ok(owner) })
    }
    fn create<'a>(
        &'a self,
        _: &'a crate::harness_dispatch::ManagedCaller,
        _: &'a bcode_plugin_sdk::managed_session::ManagedSessionCall,
    ) -> crate::harness_dispatch::ManagedSessionTask<'a, super::HarnessOwner> {
        Box::pin(async { Err(super::ManagedHarnessError::Storage) })
    }
    fn auth_scope<'a>(
        &'a self,
        _: &'a crate::harness_dispatch::ManagedCaller,
        _: SessionId,
        _: &'a str,
    ) -> crate::harness_dispatch::ManagedSessionTask<
        'a,
        crate::harness_dispatch::ManagedAuthAdmission,
    > {
        Box::pin(async { Err(super::ManagedHarnessError::Storage) })
    }
}

struct HeldInput {
    root: tempfile::TempDir,
    sessions: bcode_session::SessionManager,
    owner: ExternalHarnessOwner,
    state: std::sync::Arc<crate::ServerState>,
    admission: RefusingAdmission,
    begun: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl HeldInput {
    /// A confirmed conversation at rest that holds one message with each of `texts`, which is
    /// its submission identity too.
    async fn new(texts: &[&str]) -> Self {
        let (root, sessions, owner, _, prepared) = Box::pin(prepared_observation_fixture()).await;
        let binding = HarnessSessionBinding {
            schema_version: HARNESS_SCHEMA_VERSION,
            session_id: owner.session_id.to_string(),
            instance_id: prepared.instance_id.clone(),
            generation: 1,
            native_version: prepared.native_version.clone(),
            native_session_id: "native".into(),
        };
        let confirmed = confirmation_question_page(&owner, &prepared, &binding);
        sessions
            .commit_external_harness_page(&owner, None, &confirmed, Vec::new())
            .await
            .unwrap();
        for (at, text) in texts.iter().enumerate() {
            let input = bcode_session_models::external_harness::QueuedNativeInput {
                submission_id: (*text).into(),
                attempt_id: format!("{text}-attempt"),
                text: (*text).into(),
                queued_at_ms: at.try_into().unwrap(),
            };
            sessions
                .native_input_queue(
                    owner.session_id,
                    bcode_session::NativeInputQueueChange::Queue(input),
                )
                .await
                .unwrap();
        }
        let state = owning_state(&sessions, &owner);
        let admission = RefusingAdmission::default();
        let begun = std::sync::Arc::default();
        state
            .install_managed_sessions(
                RefusalStore(
                    super::CanonicalHarnessStore::new(&state),
                    std::sync::Arc::clone(&begun),
                ),
                admission.clone(),
            )
            .unwrap();
        Self {
            root,
            sessions,
            owner,
            state,
            admission,
            begun,
        }
    }

    /// Try to send the oldest message; tells whether to look again at once.
    async fn release(&self) -> bool {
        let caller =
            crate::harness_dispatch::ManagedCaller::Client(bcode_session_models::ClientId::new());
        self.state
            .managed_sessions
            .get()
            .unwrap()
            .release_queued_input(&caller, self.owner.session_id)
            .await
            .unwrap()
    }

    /// Hold one more message.
    async fn queue(&self, id: &str, text: &str, queued_at_ms: u64) {
        let input = bcode_session_models::external_harness::QueuedNativeInput {
            submission_id: id.into(),
            attempt_id: format!("{id}-attempt"),
            text: text.into(),
            queued_at_ms,
        };
        let change = bcode_session::NativeInputQueueChange::Queue(input);
        let session = self.owner.session_id;
        self.sessions
            .native_input_queue(session, change)
            .await
            .unwrap();
    }

    /// Give the agent `text` to go on, as a client does.
    async fn go_on(
        &self,
        id: &str,
        text: &str,
    ) -> Result<HarnessServiceResponse, super::ManagedHarnessError> {
        let caller =
            crate::harness_dispatch::ManagedCaller::Client(bcode_session_models::ClientId::new());
        self.give(&caller, id, text).await
    }

    /// Have `caller` give the agent `text`.
    async fn give(
        &self,
        caller: &crate::harness_dispatch::ManagedCaller,
        id: &str,
        text: &str,
    ) -> Result<HarnessServiceResponse, super::ManagedHarnessError> {
        let call = bcode_plugin_sdk::managed_session::ManagedSessionCall {
            session_id: Some(self.owner.session_id.into()),
            parent_session_id: None,
            assistance_destination_session_id: None,
            harness: self.submit(id, text).await,
        };
        let backend = self.state.managed_sessions.get().unwrap();
        backend.execute(caller, call).await
    }

    /// The request that gives the agent `text`.
    async fn submit(&self, id: &str, text: &str) -> HarnessRequest {
        let session = self.owner.session_id;
        let native = self.sessions.session_external_harness_state(session).await;
        let native = native.unwrap().unwrap();
        let submission = bcode_harness_models::HarnessSubmission {
            submission_id: id.into(),
            attempt_id: format!("{id}-attempt"),
            session_id: session.to_string(),
            generation: native.owner.generation,
            text: text.into(),
            placement: bcode_harness_models::HarnessPlacement::NextTurn,
        };
        HarnessRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: id.into(),
            instance: native.instance,
            kind: HarnessRequestKind::Submit {
                target: native.target.unwrap(),
                submission,
            },
        }
    }

    /// Identity and text of what is held, oldest first.
    async fn held(&self) -> Vec<(String, String)> {
        self.sessions
            .native_input_queue(
                self.owner.session_id,
                bcode_session::NativeInputQueueChange::List,
            )
            .await
            .unwrap()
            .into_iter()
            .map(|input| (input.submission_id, input.text))
            .collect()
    }
}

fn held(id: &str, text: &str) -> (String, String) {
    (id.into(), text.into())
}

#[tokio::test]
async fn a_cancellation_withdraws_a_queued_message_to_go_on_and_no_other() {
    use bcode_harness_models as harness;
    let asked = format!("{}1", crate::usage_limits::ASKED_ID);
    // One that was refused as busy got another identity.
    let renewed = bcode_session_view::external_projection::next_resend_submission_id(&asked);
    let queue = Box::pin(HeldInput::new(&["own", &asked, &renewed, "later"])).await;
    let (state, session) = (&queue.state, queue.owner.session_id);
    let limit = harness::HarnessObservation {
        observation_id: "limit".into(),
        session_id: session.to_string(),
        generation: 1,
        native_correlations: Vec::new(),
        completeness: harness::HarnessCompleteness::Complete,
        kind: harness::HarnessUsageLimit {
            resets_at_ms: Some(5_000_000),
            window: None,
        }
        .observation(),
    };
    let sign_in = harness::HarnessAuthBinding {
        provider_id: "fake".into(),
        profile: "a".into(),
        credential_namespace: "/fake".into(),
        custody: harness::HarnessAuthCustody::NativeManaged,
    };
    let limits = &state.usage_limits;
    limits.configure(None, true, true);
    limits.observed(session, &sign_in, &[limit], None, 1_000_000);
    // It was queued, so the session waits no longer.
    limits.turn_begins(session, &asked, 1_000_000).unwrap();
    assert!(limits.waiting(session).is_none() && !limits.holds_input(session));

    let cancel = || crate::harness_dispatch::cancel_limit_wait(state, session);
    assert!(cancel().await.unwrap());
    let own = [held("own", "own"), held("later", "later")];
    assert_eq!(queue.held().await, own);
    // They would only reach the limit.
    assert!(limits.holds_input(session) && limits.was_cancelled(session));
    assert!(limits.turn_begins(session, &asked, 1_000_000).is_err());
    assert!(!cancel().await.unwrap());
    assert_eq!(queue.held().await, own);
}

#[tokio::test]
async fn a_message_to_go_on_that_is_cancelled_while_it_is_sent_is_not_sent_again() {
    let asked = format!("{}slow", crate::usage_limits::ASKED_ID);
    for cancelled in [true, false] {
        let queue = Box::pin(HeldInput::new(&[&asked, "own"])).await;
        let (state, session) = (&queue.state, queue.owner.session_id);
        {
            let mut release = std::pin::pin!(queue.release());
            tokio::select! {
                _ = &mut release => panic!("it is still being sent"),
                () = async {
                    while queue.admission.0.lock().unwrap().is_empty() {
                        tokio::task::yield_now().await;
                    }
                } => {}
            }
            if cancelled {
                // It may arrive yet, so its turn has to be stopped.
                let cancel = crate::harness_dispatch::cancel_limit_wait(state, session);
                assert!(!cancel.await.unwrap());
            }
            queue.admission.1.notify_one();
            release.await;
        }
        let own = held("own", "own");
        let left = if cancelled {
            vec![own]
        } else {
            vec![held(&asked, &asked), own]
        };
        assert_eq!(queue.held().await, left);
    }
}

#[tokio::test]
async fn an_agent_goes_on_with_the_words_of_bcode_or_with_those_of_the_user_and_never_both() {
    let words = format!("{}words", crate::usage_limits::ASKED_ID);
    let new = format!("{}new", crate::usage_limits::ASKED_ID);
    let later = || held("later", "later");
    for sent_already in [true, false] {
        let queue = Box::pin(HeldInput::new(&[])).await;
        queue.queue(&words, crate::usage_limits::GO_ON, 1).await;
        queue.queue("later", "later", 2).await;
        if !sent_already {
            queue.go_on(&new, "new words").await.unwrap();
            assert_eq!(queue.held().await, [held(&new, "new words"), later()]);
            continue;
        }
        let mut release = std::pin::pin!(queue.release());
        tokio::select! {
            _ = &mut release => panic!("it is still being sent"),
            () = async {
                while queue.admission.0.lock().unwrap().is_empty() {
                    tokio::task::yield_now().await;
                }
            } => {}
        }
        let answer = queue.go_on(&new, "new words").await;
        assert_eq!(answer.unwrap_err(), super::ManagedHarnessError::WentOn);
        queue.admission.1.notify_one();
        release.await;
        // It did not arrive after all, and is still what lets the agent go on.
        let of_bcode = held(&words, crate::usage_limits::GO_ON);
        assert_eq!(queue.held().await, [of_bcode, later()]);
    }
}

/// A daemon can end between the delivery of the words of Bcode and their removal from the queue.
#[tokio::test]
async fn new_words_to_go_on_do_not_follow_those_that_an_earlier_daemon_delivered() {
    let words = format!("{}words", crate::usage_limits::ASKED_ID);
    let new = format!("{}new", crate::usage_limits::ASKED_ID);
    let later = || held("later", "later");
    for (outcome, delivered) in [
        (None, true),
        (Some(HarnessFailure::Uncertain), true),
        (Some(HarnessFailure::Conflict), false),
    ] {
        let queue = Box::pin(HeldInput::new(&[])).await;
        queue.queue(&words, crate::usage_limits::GO_ON, 1).await;
        queue.queue("later", "later", 2).await;
        let sent = queue.submit(&words, crate::usage_limits::GO_ON).await;
        let (sessions, owner) = (&queue.sessions, &queue.owner);
        (sessions.claim_external_harness_request(owner, &sent).await).unwrap();
        if let Some(failure) = outcome {
            let response = HarnessServiceResponse {
                schema_version: HARNESS_SCHEMA_VERSION,
                request_id: sent.request_id.clone(),
                operation: HarnessOperation::Submit,
                kind: HarnessServiceResponseKind::Failure { response: failure },
            };
            sessions
                .complete_external_harness_request(owner, &sent, &response)
                .await
                .unwrap();
        }

        let answer = queue.go_on(&new, "new words").await;
        if delivered {
            assert_eq!(answer.unwrap_err(), super::ManagedHarnessError::WentOn);
            assert_eq!(queue.held().await, [later()]);
        } else {
            answer.unwrap();
            assert_eq!(queue.held().await, [held(&new, "new words"), later()]);
        }
    }
}

#[tokio::test]
async fn a_message_that_can_never_be_sent_leaves_the_queue_and_history_tells_it() {
    let queue = Box::pin(HeldInput::new(&["invalid", "unsupported", "unauthorized"])).await;
    for (text, refusal) in [
        ("invalid", HarnessFailure::InvalidRequest),
        ("unsupported", HarnessFailure::Unsupported),
    ] {
        assert!(queue.release().await, "the next message can go at once");
        let request = queue.admission.0.lock().unwrap().last().cloned().unwrap();
        assert_eq!(request.request_id, text);
        let recorded = queue
            .sessions
            .read_external_harness_retained_request(queue.owner.session_id, &request)
            .await
            .unwrap();
        let Some(bcode_session_models::ExternalHarnessClaim::Recorded(response)) = recorded else {
            panic!("a message must not vanish without a word: {recorded:?}")
        };
        assert_eq!(
            response.kind,
            bcode_session_models::ExternalHarnessResponseKind::Failure(refusal)
        );
    }
    // Another caller may be authorized, so this one waits.
    assert!(!queue.release().await);
    assert_eq!(queue.held().await, [held("unauthorized", "unauthorized")]);
}

#[tokio::test]
async fn a_message_whose_refusal_is_not_recorded_stays_until_it_is() {
    let queue = Box::pin(HeldInput::new(&["unrecorded", "next"])).await;
    let next = held("next", "next");
    assert!(!queue.release().await);
    let renewed = held("unrecorded.retry1", "unrecorded");
    assert_eq!(queue.held().await, [renewed, next.clone()]);
    assert!(queue.release().await);
    assert_eq!(queue.held().await, [next]);
    let request = queue.admission.0.lock().unwrap().last().cloned().unwrap();
    let recorded = queue
        .sessions
        .read_external_harness_retained_request(queue.owner.session_id, &request)
        .await
        .unwrap();
    drop(queue);
    assert!(
        matches!(
            recorded,
            Some(bcode_session_models::ExternalHarnessClaim::Recorded(_))
        ),
        "{recorded:?}"
    );
}

#[tokio::test]
async fn a_message_is_released_by_one_caller_at_a_time() {
    let queue = Box::pin(HeldInput::new(&["slow"])).await;
    let asked = || queue.admission.0.lock().unwrap().len();
    {
        let mut first = std::pin::pin!(queue.release());
        while asked() == 0 {
            tokio::select! {
                _ = &mut first => panic!("it still waits for its answer"),
                () = tokio::time::sleep(std::time::Duration::from_millis(1)) => {}
            }
        }
        let second = tokio::time::timeout(std::time::Duration::from_secs(10), queue.release());
        assert!(!second.await.expect("it need not wait for the first"));
        assert_eq!(asked(), 1);
        // The first is dropped here, as when its client leaves.
    }
    queue.admission.1.notify_one();
    assert!(!queue.release().await);
    assert_eq!(asked(), 2, "nobody sends it now, so it is tried again");
    assert_eq!(queue.held().await, [held("slow", "slow")]);
}

#[tokio::test]
async fn a_message_refused_as_busy_before_a_restart_keeps_its_place() {
    let queue = Box::pin(HeldInput::new(&["first", "second"])).await;
    let untouched = [held("first", "first"), held("second", "second")];
    assert!(!queue.release().await);
    assert_eq!(queue.held().await, untouched, "storage may answer later");
    // The earlier daemon recorded the refusal, but ended before the queue followed it.
    let request = queue.admission.0.lock().unwrap()[0].clone();
    queue
        .sessions
        .claim_external_harness_request(&queue.owner, &request)
        .await
        .unwrap();
    queue
        .sessions
        .complete_external_harness_request(
            &queue.owner,
            &request,
            &HarnessServiceResponse {
                schema_version: HARNESS_SCHEMA_VERSION,
                request_id: request.request_id.clone(),
                operation: HarnessOperation::Submit,
                kind: HarnessServiceResponseKind::Failure {
                    response: HarnessFailure::Conflict,
                },
            },
        )
        .await
        .unwrap();
    assert!(queue.release().await);
    assert_eq!(
        queue.held().await,
        [held("first.retry1", "first"), held("second", "second")]
    );
}

#[tokio::test]
async fn the_end_of_the_wait_for_a_turn_is_announced() {
    let (_root, sessions, durable, opening, _) = Box::pin(prepared_observation_fixture()).await;
    let state = owning_state(&sessions, &durable);
    let owner = super::CanonicalHarnessStore::new(&state)
        .current_owner(durable.session_id)
        .await
        .unwrap();
    let work = |state, notification| HarnessObservationKind::Execution {
        event: HarnessExecutionEvent::BackgroundWork {
            work_id: "work".into(),
            native_task_id: Some("native-task".into()),
            origin: None,
            parent_work_id: None,
            work_kind: HarnessWorkKind::Subagent,
            label: "Native background work".into(),
            state,
            notification,
        },
    };
    let mut idle = retained_page(&durable, 1, Vec::new()).status;
    idle.activity = HarnessActivity::Idle;
    let running = work(HarnessWorkState::Running, HarnessNotificationState::Pending);
    let ended = work(
        HarnessWorkState::Completed,
        HarnessNotificationState::Pending,
    );
    let transport = RetainingTransport {
        pages: std::sync::Mutex::new(
            [
                retained_page(
                    &durable,
                    1,
                    vec![running, HarnessObservationKind::Status { status: idle }],
                ),
                retained_page(&durable, 2, vec![ended]),
            ]
            .into(),
        ),
    };
    let runtime =
        super::ManagedHarnessRuntime::new(super::CanonicalHarnessStore::new(&state), transport);
    let app = super::ManagedHarnessApplication::with_owner(
        &state,
        bcode_session_models::ClientId::new(),
        &runtime,
        owner,
    );
    let query = bcode_plugin_sdk::managed_session::ManagedSessionPollRequest {
        session_id: durable.session_id.into(),
        instance_id: opening.instance.instance_id,
        generation: 1,
        limit: 16,
    };
    for _ in 0..2 {
        app.poll_observations(&query, 0).await.unwrap();
    }
    drop(app);
    drop(runtime);
    // Nothing else happens in this session from here on.
    let mut changes = state.activity_changes.subscribe();
    tokio::time::pause();
    let announced = tokio::time::timeout(std::time::Duration::from_secs(11), changes.recv()).await;
    drop(state);
    assert_eq!(announced.unwrap().unwrap(), Some(durable.session_id));
}

#[tokio::test]
async fn a_child_that_perhaps_got_its_message_is_observed() {
    use std::sync::atomic::Ordering;
    for (text, observed) in [("new words", true), ("unsupported", false)] {
        let child = Box::pin(HeldInput::new(&[])).await;
        let parent = crate::harness_dispatch::ManagedCaller::Invocation {
            session_id: SessionId::new(),
            plugin_id: "fixture".into(),
            invocation_id: "call".into(),
        };
        // No agent is there to answer, so nobody knows whether it got the message.
        let answer = child.give(&parent, "more", text).await.unwrap_err();
        assert_eq!(answer == super::ManagedHarnessError::Uncertain, observed);
        let before = child.begun.load(Ordering::SeqCst);
        let looked = tokio::time::timeout(std::time::Duration::from_millis(500), async {
            while child.begun.load(Ordering::SeqCst) == before {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        });
        let looked = looked.await.is_ok();
        drop(child);
        assert_eq!(looked, observed, "{text}");
    }
}

/// Stands in for the program that attaches a process to a session. It answers when it is told to.
struct Supplier {
    asked: std::sync::atomic::AtomicUsize,
    answers: tokio::sync::Semaphore,
}

/// [`Supplier`] behind the handle that the test keeps too.
struct Supplies(std::sync::Arc<Supplier>);

impl crate::SessionContinuer for Supplies {
    fn go_on(
        &self,
        _: SessionId,
        _: std::path::PathBuf,
        _: &'static str,
        _: String,
    ) -> std::pin::Pin<Box<dyn Future<Output = crate::Continued> + Send>> {
        unreachable!("no usage limit stopped the session")
    }

    fn supply(
        &self,
        _: SessionId,
        _: std::path::PathBuf,
    ) -> std::pin::Pin<Box<dyn Future<Output = crate::Continued> + Send>> {
        let supplier = std::sync::Arc::clone(&self.0);
        Box::pin(async move {
            supplier
                .asked
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            supplier.answers.acquire().await.unwrap().forget();
            crate::Continued::Failed("no agent is installed".into())
        })
    }
}

impl HeldInput {
    /// Let the daemon provide a process for sessions that nobody is attached to.
    fn supplied(&self) -> std::sync::Arc<Supplier> {
        let supplier = std::sync::Arc::new(Supplier {
            asked: std::sync::atomic::AtomicUsize::new(0),
            answers: tokio::sync::Semaphore::new(0),
        });
        self.state.share(&self.state);
        let continuer = std::sync::Arc::new(Supplies(supplier.clone()));
        self.state.harness_wakes.configure(Some(continuer));
        supplier
    }

    /// Have Bcode tell the session `text`, under the key `key`.
    async fn tell(
        &self,
        key: &str,
        text: &str,
    ) -> Result<crate::session_notifications::Delivery, String> {
        let notification = crate::session_notifications::SessionNotification {
            producer: "fixture".into(),
            idempotency_key: key.into(),
            text: text.into(),
            display_label: "Fixture".into(),
        };
        let session = self.owner.session_id;
        crate::session_notifications::deliver(&self.state, session, notification).await
    }

    /// The last turn of the agent ended in this way.
    async fn turn_ended(&self, disposition: HarnessTerminalDisposition) {
        let session = self.owner.session_id;
        let native = self.sessions.session_external_harness_state(session).await;
        let Some(HarnessSessionTarget::Confirmed { session: binding }) =
            native.unwrap().unwrap().target
        else {
            panic!("the conversation is confirmed")
        };
        let prepared = HarnessPreparedSession {
            requested_native_session_id: None,
            session_id: session.to_string(),
            instance_id: binding.instance_id.clone(),
            generation: 1,
            native_version: binding.native_version.clone(),
            open_id: "open".into(),
        };
        let mut page = confirmation_question_page(&self.owner, &prepared, &binding);
        let mut end = page.observations[2].clone();
        end.observation_id = "end".into();
        end.kind = HarnessObservationKind::Execution {
            event: HarnessExecutionEvent::SubmissionTerminal {
                attempt: HarnessAttemptIdentity {
                    submission_id: "submission".into(),
                    attempt_id: "attempt".into(),
                },
                native_turn_id: Some("turn".into()),
                native_frame_id: None,
                disposition,
                output: None,
            },
        };
        page.observations = vec![end];
        page.next_after = Some("end".into());
        self.sessions
            .commit_external_harness_page(&self.owner, Some("running"), &page, Vec::new())
            .await
            .unwrap();
    }
}

async fn eventually(mut seen: impl FnMut() -> bool) {
    let looks = async {
        while !seen() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    (tokio::time::timeout(std::time::Duration::from_secs(20), looks).await).expect("it happens");
}

#[tokio::test]
async fn a_message_of_the_host_is_queued_once_and_says_that_it_is_not_the_users() {
    use crate::session_notifications::Delivery;
    let queue = Box::pin(HeldInput::new(&["mine"])).await;
    assert_eq!(queue.tell("job", "it ended").await, Ok(Delivery::FollowUp));
    assert_eq!(queue.tell("job", "it ended").await, Ok(Delivery::FollowUp));
    let messages = queue.held().await;
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert_eq!(messages[0], held("mine", "mine"));
    let (id, text) = messages[1].clone();
    let (first, rest) = text.split_once('\n').unwrap();
    assert!(first.contains("from Bcode, not from the user"), "{first}");
    assert!(first.contains("approves nothing"), "{first}");
    assert_eq!(rest, "it ended");

    // An earlier daemon gave it to the agent and ended before the queue followed.
    let sent = queue.submit(&id, &text).await;
    (queue.sessions)
        .claim_external_harness_request(&queue.owner, &sent)
        .await
        .unwrap();
    let again = queue.tell("job", "it ended").await;
    assert_eq!(again, Ok(Delivery::AlreadyDelivered));
    assert_eq!(queue.held().await, [held("mine", "mine")]);

    // The session learned otherwise what this one says.
    queue.tell("other", "it ended too").await.unwrap();
    let session = queue.owner.session_id;
    let withdraw =
        || crate::session_notifications::withdraw(&queue.state, session, "fixture", "other");
    assert_eq!(withdraw().await, Ok(true));
    assert_eq!(withdraw().await, Ok(false));
    assert_eq!(queue.held().await, [held("mine", "mine")]);
}

#[tokio::test]
async fn a_message_of_the_host_waits_for_whoever_stopped_the_session_and_the_users_does_not() {
    use bcode_session_models::SessionActivityState as State;
    let queue = Box::pin(HeldInput::new(&[])).await;
    let supplier = queue.supplied();
    let session = queue.owner.session_id;
    let holds_back =
        |states: &'static [State]| crate::harness_wake::holds_back(&queue.state, session, states);
    assert_eq!(holds_back(&[]).await, None);
    assert!(holds_back(&[State::PermissionWait]).await.is_some());
    assert!(holds_back(&[State::InputWait]).await.is_some());

    queue
        .turn_ended(HarnessTerminalDisposition::Interrupted)
        .await;
    queue.tell("job", "it ended").await.unwrap();
    eventually(|| queue.state.harness_wakes.sessions().is_empty()).await;
    queue.release().await;
    assert!(queue.admission.0.lock().unwrap().is_empty());
    queue.queue("mine", "mine", u64::MAX).await;
    queue.release().await;
    let sent = queue.admission.0.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].request_id, "mine");
    assert_eq!(supplier.asked.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(queue.held().await.len(), 2, "nothing is lost");
}

#[tokio::test]
async fn a_message_of_the_host_waits_while_a_usage_limit_stops_the_session() {
    let queue = Box::pin(HeldInput::new(&[])).await;
    let supplier = queue.supplied();
    queue
        .state
        .usage_limits
        .go_on_revoked(queue.owner.session_id);
    queue.tell("job", "it ended").await.unwrap();
    eventually(|| queue.state.harness_wakes.sessions().is_empty()).await;
    queue.release().await;
    assert!(queue.admission.0.lock().unwrap().is_empty());
    assert_eq!(supplier.asked.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(queue.held().await.len(), 1);
}

#[tokio::test]
async fn one_process_at_a_time_is_started_for_a_session_and_a_failure_is_told_once() {
    let queue = Box::pin(HeldInput::new(&[])).await;
    let supplier = queue.supplied();
    let asked = || supplier.asked.load(std::sync::atomic::Ordering::SeqCst);
    queue.tell("first", "one").await.unwrap();
    eventually(|| asked() == 1).await;
    queue.tell("second", "two").await.unwrap();
    // Another daemon on the same store leaves the session to this one.
    let other = bcode_session::SessionManager::persistent(queue.root.path()).unwrap();
    let session = queue.owner.session_id;
    let kind = bcode_session::SessionOwnershipKind::QueuedCommand;
    assert!(
        other
            .acquire_session_ownership(session, kind)
            .await
            .is_err()
    );
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(asked(), 1);

    supplier.answers.add_permits(100);
    eventually(|| queue.state.harness_wakes.sessions().is_empty()).await;
    let tries = asked();
    assert!(tries <= 6, "it is not tried without end: {tries}");
    let history = queue.sessions.session_history(session).await.unwrap();
    let told = history
        .iter()
        .filter(|event| {
            matches!(&event.kind, bcode_session_models::SessionEventKind::SystemMessage { text }
                if text.contains("no agent is installed"))
        })
        .count();
    assert!((1..=2).contains(&told), "told {told} times");
    assert_eq!(queue.held().await.len(), 2, "both still wait");
}
