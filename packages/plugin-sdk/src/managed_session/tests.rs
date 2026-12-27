use super::*;
use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HarnessAuthBinding, HarnessAuthCustody, HarnessContext,
    HarnessInstance, HarnessOpenRequest, HarnessPlacement, HarnessPreparedSession, HarnessRequest,
    HarnessSessionTarget, HarnessSubmission,
};
use bcode_provider_auth_models::managed::{
    AuthSensitiveInput, ManagedAuthHandle, SensitiveAuthInteraction,
};
use bcode_session_models::SessionId;

const SESSION: &str = "062eb7ca-1970-4e5c-9f2e-43121a388b11";

fn session() -> SessionId {
    SESSION.parse().unwrap()
}

fn instance() -> HarnessInstance {
    HarnessInstance {
        instance_id: "instance".into(),
        plugin_id: "native".into(),
        executable: "/explicit/native".into(),
        config_namespace: "/isolated/config".into(),
        auth: HarnessAuthBinding {
            provider_id: "auth".into(),
            profile: "native".into(),
            credential_namespace: "/isolated/config".into(),
            custody: HarnessAuthCustody::NativeManaged,
        },
    }
}

fn prepared(session: &str) -> HarnessPreparedSession {
    HarnessPreparedSession {
        open_id: "open".into(),
        session_id: session.into(),
        instance_id: "instance".into(),
        generation: 1,
        native_version: "1.2.3".into(),
        requested_native_session_id: None,
    }
}

fn open(context: Option<HarnessContext>) -> ManagedSessionCall {
    ManagedSessionCall {
        session_id: None,
        harness: HarnessRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: "open".into(),
            instance: instance(),
            kind: HarnessRequestKind::Open {
                request: HarnessOpenRequest {
                    open_id: "open".into(),
                    session_id: SESSION.into(),
                    generation: 1,
                    working_directory: "/workspace".into(),
                    resume: None,
                    parent_assistance: None,
                    bridged_tools: Vec::new(),
                    context,
                },
            },
        },
        parent_session_id: None,
        assistance_destination_session_id: None,
    }
}

fn submit(submission_id: &str, request_id: &str) -> ManagedSessionCall {
    ManagedSessionCall {
        session_id: None,
        parent_session_id: None,
        assistance_destination_session_id: None,
        harness: HarnessRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: request_id.into(),
            instance: instance(),
            kind: HarnessRequestKind::Submit {
                target: HarnessSessionTarget::Prepared {
                    session: prepared(SESSION),
                },
                submission: HarnessSubmission {
                    submission_id: submission_id.into(),
                    attempt_id: "attempt".into(),
                    session_id: SESSION.into(),
                    generation: 1,
                    text: "explicit first input".into(),
                    placement: HarnessPlacement::NextTurn,
                },
            },
        },
    }
}

#[test]
fn call_operations_admit_only_their_harness_kinds_and_retained_correlation() {
    let call = submit("submit", "submit");
    assert_eq!(call.validate(CallOperation::Followup), Ok(()));
    assert!(call.validate(CallOperation::Start).is_err());
    assert!(call.validate(CallOperation::Interrupt).is_err());
    assert_eq!(
        submit("submit", "replacement").validate(CallOperation::Followup),
        Err("mutation correlation mismatch")
    );
    for operation in CallOperation::ALL {
        assert_eq!(
            CallOperation::from_operation(operation.as_str()),
            Some(*operation)
        );
    }
    assert_eq!(CallOperation::from_operation("auth-begin"), None);
}

#[test]
fn callers_cannot_supply_an_open_context_or_a_late_parent() {
    assert_eq!(open(None).validate(CallOperation::Start), Ok(()));
    assert_eq!(
        open(Some(HarnessContext {
            text: "injected".into()
        }))
        .validate(CallOperation::Start),
        Err("managed open context is host-composed")
    );
    let mut child = open(None);
    child.parent_session_id = Some(SessionId::new().to_string());
    child.assistance_destination_session_id = child.parent_session_id.clone();
    assert_eq!(child.validate(CallOperation::Start), Ok(()));
    child.parent_session_id = Some("parent".into());
    assert_eq!(
        child.validate(CallOperation::Start),
        Err("invalid session association")
    );
    let mut followup = submit("submit", "submit");
    followup.parent_session_id = Some(SessionId::new().to_string());
    assert_eq!(
        followup.validate(CallOperation::Followup),
        Err("parent association is creation-only")
    );
}

#[test]
fn call_frames_round_trip_and_are_bound_to_their_operation() {
    let call = submit("submit", "submit");
    let frame = CallOperation::Followup.request_frame(&call).unwrap();
    assert_eq!(CallOperation::Followup.decode_frame(&frame), Ok(call));
    assert!(CallOperation::Start.decode_frame(&frame).is_err());
    assert!(
        CallOperation::Followup
            .decode_frame(b"not a frame")
            .is_err()
    );
    let oversized = vec![0; MAX_HARNESS_WIRE_BYTES + 1];
    assert!(CallOperation::Followup.decode_frame(&oversized).is_err());
}

#[test]
fn prepared_targets_remain_prepared_through_response_frames() {
    let response = bcode_harness_models::HarnessServiceResponse {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: "open".into(),
        operation: bcode_harness_models::HarnessOperation::Open,
        kind: bcode_harness_models::HarnessServiceResponseKind::Prepared {
            response: prepared(SESSION),
        },
    };
    let frame = response_frame::<contract::client::StartEndpoint>(&response).unwrap();
    assert_eq!(
        decode_response_frame::<contract::client::StartEndpoint>(&frame),
        Ok(response)
    );
}

#[test]
fn poll_requests_are_bounded_and_cannot_supply_cursor_or_retention() {
    let mut query = ManagedSessionPollRequest {
        session_id: session().into(),
        instance_id: "primary".into(),
        generation: 1,
        limit: 64,
    };
    query.validate().unwrap();
    for field in ["after", "retention", "target"] {
        let mut json = serde_json::to_value(&query).unwrap();
        json[field] = serde_json::json!("client-inferred");
        assert!(serde_json::from_value::<ManagedSessionPollRequest>(json).is_err());
    }
    query.limit = 0;
    assert!(query.validate().is_err());
    query.limit = u16::MAX;
    assert!(query.validate().is_err());
    query.limit = 1;
    query.generation = 0;
    assert!(query.validate().is_err());
}

#[test]
fn recovery_requires_explicit_bounded_identity_and_cannot_replay() {
    let mut query = ManagedSessionRecoveryRequest {
        session_id: session().into(),
        instance_id: "selected".into(),
        expected_generation: 1,
        recovery_id: "fresh-recovery".into(),
    };
    assert_eq!(query.validate(), Ok(()));
    query.expected_generation = u64::MAX;
    assert!(query.validate().is_err());
    query.expected_generation = 1;
    query.recovery_id = "x".repeat(257);
    assert!(query.validate().is_err());
    let replay = serde_json::json!({"session_id": SESSION, "instance_id": "selected",
        "expected_generation": 1, "recovery_id": "fresh-recovery", "replay_submission": "forbidden"});
    assert!(serde_json::from_value::<ManagedSessionRecoveryRequest>(replay).is_err());
}

#[test]
fn history_is_bounded() {
    let mut query = ManagedSessionHistoryRequest {
        session_id: session().into(),
        after: None,
        limit: 129,
    };
    assert!(query.validate().is_err());
    query.limit = 128;
    assert_eq!(query.validate(), Ok(()));
    query.after = Some("x".repeat(MAX_HARNESS_ID_BYTES + 1));
    assert!(query.validate().is_err());
}

#[test]
fn offline_target_snapshot_preserves_prepared_without_native_binding() {
    let snapshot = ManagedSessionTargetSnapshot {
        session_id: session().into(),
        instance: instance(),
        target: HarnessSessionTarget::Prepared {
            session: prepared(SESSION),
        },
    };
    snapshot.validate().unwrap();
    let frame =
        response_frame::<contract::client::BindingEndpoint>(&Some(snapshot.clone())).unwrap();
    assert_eq!(
        decode_response_frame::<contract::client::BindingEndpoint>(&frame),
        Ok(Some(snapshot.clone()))
    );
    let mut foreign = snapshot;
    foreign.session_id = SessionId::new().into();
    assert!(foreign.validate().is_err());
}

#[test]
fn execution_catalog_is_explicit_and_bounded() {
    let mut query = ManagedExecutionCatalogRequest {
        request_id: "discover".into(),
        instances: vec![instance()],
        provider_plugin_id: None,
        model_id: None,
    };
    assert!(query.validate().is_ok());
    query.instances.push(instance());
    assert!(query.validate().is_err());
    query.instances.clear();
    query.provider_plugin_id = Some(" ".into());
    assert!(query.validate().is_err());
}

#[test]
fn selected_start_requires_exact_route_and_fresh_open() {
    let instance = instance();
    let mut query = ManagedSelectedStartRequest {
        selection: ExecutionModelSelection {
            model_id: "advertised-key".into(),
            route: Some(ExecutionRoute::ManagedHarness {
                instance_id: instance.instance_id.clone(),
                plugin_id: instance.plugin_id.clone(),
            }),
            account_reference: Some(instance.auth.profile.clone()),
        },
        instance,
        open: HarnessOpenRequest {
            context: None,
            open_id: "open".into(),
            session_id: SessionId::new().to_string(),
            generation: 1,
            working_directory: "/workspace".into(),
            resume: None,
            parent_assistance: None,
            bridged_tools: Vec::new(),
        },
        parent_session_id: None,
    };
    assert!(query.validate().is_ok());
    query.parent_session_id = Some(query.open.session_id.parse::<SessionId>().unwrap().into());
    assert!(query.validate().is_err());
    query.parent_session_id = None;
    query.selection.route = None;
    assert!(query.validate().is_err());
    query.selection.route = Some(ExecutionRoute::ModelProvider {
        provider_plugin_id: "unrelated".into(),
    });
    assert!(query.validate().is_err());
}

#[test]
fn execution_types_convert_to_and_from_their_domain_types() {
    let selection = bcode_model::execution::ExecutionModelSelection {
        model_id: "model".into(),
        route: Some(bcode_model::execution::ExecutionRoute::ManagedHarness {
            instance_id: "instance".into(),
            plugin_id: "native".into(),
        }),
        account_reference: None,
    };
    let wire = ExecutionModelSelection::from(selection.clone());
    assert_eq!(
        bcode_model::execution::ExecutionModelSelection::from(wire),
        selection
    );
    for readiness in [
        bcode_model::execution::ExecutionModelReadiness::Ready,
        bcode_model::execution::ExecutionModelReadiness::RouteReady {
            model_access: bcode_model::execution::ExecutionModelAccess::Confirmed,
        },
        bcode_model::execution::ExecutionModelReadiness::Unavailable,
        bcode_model::execution::ExecutionModelReadiness::Unknown,
    ] {
        assert_eq!(
            bcode_model::execution::ExecutionModelReadiness::from(ExecutionModelReadiness::from(
                readiness
            )),
            readiness
        );
    }
    let queued = bcode_session_models::external_harness::QueuedNativeInput {
        submission_id: "submission".into(),
        attempt_id: "attempt".into(),
        text: "held".into(),
        queued_at_ms: 7,
    };
    assert_eq!(
        bcode_session_models::external_harness::QueuedNativeInput::from(QueuedNativeInput::from(
            queued.clone()
        )),
        queued
    );
}

fn handle() -> ManagedAuthHandle {
    ManagedAuthHandle {
        daemon_epoch: "epoch".into(),
        flow_id: 1,
    }
}

#[test]
fn sensitive_auth_input_is_redacted_from_requests_frames_and_errors() {
    let request = ManagedAuthContinueRequest {
        session_id: session().into(),
        instance_id: "instance".into(),
        handle: handle(),
        input: Some(AuthSensitiveInput::new("step".into(), "private-callback".into()).unwrap()),
    };
    assert_eq!(request.validate(), Ok(()));
    assert!(!format!("{request:?}").contains("private-callback"));
    let wrapped = contract::client::AuthContinueRequest {
        request: request.clone(),
    };
    assert!(!format!("{wrapped:?}").contains("private-callback"));
    let frame = request_frame::<contract::client::AuthContinueEndpoint>(&wrapped).unwrap();
    let decoded = decode_request_frame::<contract::client::AuthContinueEndpoint>(&frame).unwrap();
    assert_eq!(decoded.request, request);
    assert!(!format!("{decoded:?}").contains("private-callback"));
    assert!(!InvalidFrame.to_string().contains("private-callback"));
    let invalid: ManagedAuthContinueRequest = serde_json::from_value(serde_json::json!({
        "session_id": SESSION, "instance_id": "instance", "handle": {"daemon_epoch": "epoch", "flow_id": 1},
        "input": {"request_id": "step", "value": ""}}))
    .unwrap();
    assert!(invalid.validate().is_err());
}

#[test]
fn sensitive_interactions_are_redacted_from_responses() {
    let interaction = ManagedAuthInteraction {
        revision: 3,
        interaction: SensitiveAuthInteraction::Browser {
            request_id: "browser".into(),
            url: "https://example.test/private-url".into(),
            user_code: Some("private-code".into()),
        },
    };
    assert!(!format!("{interaction:?}").contains("private"));
    let frame =
        response_frame::<contract::client::AuthInteractionEndpoint>(&Some(interaction.clone()))
            .unwrap();
    let decoded =
        decode_response_frame::<contract::client::AuthInteractionEndpoint>(&frame).unwrap();
    assert_eq!(decoded.as_ref(), Some(&interaction));
    assert!(!format!("{decoded:?}").contains("private"));
}

#[test]
fn frame_encoders_zeroize_their_intermediate_message() {
    let mut message = b"private-callback".to_vec();
    let frame = seal(&mut message, |bytes| Some(bytes.to_vec())).unwrap();
    assert_eq!(frame, b"private-callback");
    assert_eq!(message, [] as [u8; 0]);
    let mut message = b"private-callback".to_vec();
    assert_eq!(seal(&mut message, |_| None), Err(InvalidFrame));
    assert_eq!(message, [] as [u8; 0]);
    let mut message = b"private-callback".to_vec();
    assert_eq!(
        seal(&mut message, |_| Some(vec![0; MAX_HARNESS_WIRE_BYTES + 1])),
        Err(InvalidFrame)
    );
    assert_eq!(message, [] as [u8; 0]);
}

#[test]
fn auth_operations_are_exactly_the_sensitive_family() {
    for operation in &AUTH_OPERATIONS {
        assert!(is_auth_operation(operation.as_str()));
    }
    for operation in CallOperation::ALL {
        assert!(!is_auth_operation(operation.as_str()));
    }
    for operation in [
        contract::OP_BINDING,
        contract::OP_HISTORY,
        contract::OP_POLL,
        contract::OP_WATCH,
        contract::OP_RECOVER,
    ] {
        assert!(!is_auth_operation(operation.as_str()));
    }
}

#[test]
fn terminal_requests_require_an_interaction_except_for_reads() {
    let mut request = ManagedTerminalRequest {
        session_id: session().into(),
        instance_id: "instance".into(),
        handle: handle(),
        interaction_id: String::new(),
        interface_id: "harness-terminal-auth/v1".into(),
    };
    assert_eq!(request.validate(true), Ok(()));
    assert!(request.validate(false).is_err());
    request.interaction_id = "native-request".into();
    assert_eq!(request.validate(false), Ok(()));
    request.interface_id = "x".repeat(MAX_HARNESS_ID_BYTES + 1);
    assert!(request.validate(false).is_err());
}

fn delegated_binding(session: &str, instance_id: &str) -> ManagedDelegationBinding {
    let mut target = prepared(session);
    target.instance_id = instance_id.into();
    ManagedDelegationBinding {
        session_id: session.into(),
        instance: instance(),
        target: HarnessSessionTarget::Prepared { session: target },
    }
}

#[test]
fn delegated_binding_must_name_the_requested_session_and_retained_instance() {
    let request = ManagedDelegationBindingRequest {
        session_id: "child".into(),
    };
    let mut response = ManagedDelegationBindingResponse {
        binding: Some(delegated_binding("child", "instance")),
    };
    assert_eq!(response.validate_for(&request), Ok(()));
    response.binding = Some(delegated_binding("other", "instance"));
    assert!(response.validate_for(&request).is_err());
    response.binding = Some(delegated_binding("child", "replacement"));
    assert!(response.validate_for(&request).is_err());
    response.binding = None;
    assert_eq!(response.validate_for(&request), Ok(()));
}

#[test]
fn delegated_history_requests_and_pages_are_bounded_and_session_scoped() {
    let mut request = ManagedDelegationHistoryRequest {
        session_id: "child".into(),
        after: None,
        limit: 2,
    };
    assert_eq!(request.validate(), Ok(()));
    request.limit = 0;
    assert!(request.validate().is_err());
    request.limit = u16::try_from(MAX_HARNESS_OBSERVATIONS + 1).unwrap();
    assert!(request.validate().is_err());
    request.limit = 1;
    request.after = Some(" padded".into());
    assert!(request.validate().is_err());
    request.after = None;
    let observation = |session: &str, id: &str| bcode_harness_models::HarnessObservation {
        observation_id: id.into(),
        session_id: session.into(),
        generation: 1,
        native_correlations: Vec::new(),
        completeness: bcode_harness_models::HarnessCompleteness::Complete,
        kind: bcode_harness_models::HarnessObservationKind::Result {
            text: "done".into(),
        },
    };
    let status = bcode_harness_models::HarnessExecutionStatus {
        connectivity: bcode_harness_models::HarnessConnectivity::Unknown,
        activity: bcode_harness_models::HarnessActivity::Unknown,
        attention: bcode_harness_models::HarnessAttention::Unknown,
        continuation: bcode_harness_models::HarnessContinuation::Unknown,
        completeness: bcode_harness_models::HarnessCompleteness::Unknown,
    };
    let mut page = HarnessObservationPage {
        retention: None,
        hydration_requests: Vec::new(),
        inventory_page: None,
        observations: vec![observation("child", "one")],
        next_after: Some("one".into()),
        completeness: bcode_harness_models::HarnessCompleteness::Complete,
        status,
        live: Vec::new(),
        approval_inputs: Vec::new(),
        native_calls: Vec::new(),
    };
    assert_eq!(request.validate_page(&page), Ok(()));
    page.observations.push(observation("child", "two"));
    assert_eq!(
        request.validate_page(&page),
        Err(HarnessContractError::BoundsExceeded)
    );
    request.limit = 2;
    page.observations[1] = observation("other", "two");
    assert_eq!(
        request.validate_page(&page),
        Err(HarnessContractError::WrongOwner)
    );
}
