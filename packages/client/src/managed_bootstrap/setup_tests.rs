//! Source-boundary tests only: no transport, credentials or native processes.
use super::*;
use bcode_harness_models::configuration_contract::{self as contract, client};
use bcode_harness_models::{
    HarnessAuthBinding, HarnessCandidateExecutableIdentity, HarnessCandidateReadiness,
    HarnessInstallationCandidate, HarnessInstance, HarnessNativeSetupRequest,
    HarnessPrepareCandidateRequest, HarnessPrepareCandidateResponse,
    HarnessPrepareCandidateResponseKind, HarnessPreparedCandidate,
};
use bcode_provider_auth_models::managed::AuthCustodyMode;
use serde_json::json;

fn proposal() -> HarnessNativeSetupRequest {
    let candidate = HarnessInstallationCandidate {
        plugin_id: "example.native".into(),
        executable: HarnessCandidateExecutableIdentity {
            canonical_path: "/opt/native".into(),
            invocation_path: None,
            byte_len: 12,
            modified_unix_nanos: None,
            file_key: None,
        },
        native_version: "1.0.0".into(),
        config_namespace: "/native/config".into(),
        custody: AuthCustodyMode::NativeManaged,
        readiness: HarnessCandidateReadiness::LoginRequired,
    };
    let request = HarnessPrepareCandidateRequest {
        schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
        request_id: "prepare".into(),
        instance_id: "primary".into(),
        candidate: candidate.clone(),
    };
    let response = HarnessPrepareCandidateResponse {
        schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
        request_id: "prepare".into(),
        plugin_id: "example.native".into(),
        kind: HarnessPrepareCandidateResponseKind::Prepared {
            response: Box::new(HarnessPreparedCandidate {
                candidate,
                instance: HarnessInstance {
                    instance_id: "primary".into(),
                    plugin_id: "example.native".into(),
                    executable: "/opt/native".into(),
                    config_namespace: "/native/config".into(),
                    auth: HarnessAuthBinding {
                        provider_id: "example".into(),
                        profile: "native".into(),
                        credential_namespace: "/native/config".into(),
                        custody: AuthCustodyMode::NativeManaged,
                    },
                },
                adapter_settings: json!({"native_owned": true}),
            }),
        },
    };
    HarnessNativeSetupRequest {
        request,
        response,
        adapter_configuration: json!({}),
        make_default: false,
    }
}

fn frame(request: HarnessNativeSetupRequest) -> Vec<u8> {
    bcode_plugin_sdk::endpoint_request_payload::<client::PrepareSetupEndpoint>(
        &client::PrepareSetupRequest { request },
    )
    .unwrap()
}

fn accepts(request: HarnessNativeSetupRequest) -> bool {
    validate_route(
        contract::INTERFACE_ID.as_str(),
        contract::OP_PREPARE_SETUP.as_str(),
        &frame(request),
    )
    .is_ok()
}

#[test]
fn native_setup_has_its_own_bounded_allowance_without_widening_other_routes() {
    let interface = contract::INTERFACE_ID;
    let interface = interface.as_str();
    let mut value = proposal();
    value.adapter_configuration["preserved"] = json!("x".repeat(5000));
    let payload = frame(value.clone());
    assert!(payload.len() > MAX_CONFIGURATION_REQUEST);
    assert!(accepts(value));
    for operation in ["catalog", "prepare", "open", "auth_begin", "unknown"] {
        assert!(validate_route(interface, operation, &payload).is_err());
    }
    assert!(validate_route("arbitrary.service/v1", "prepare_setup", &payload).is_err());
    assert!(
        validate_route(
            bcode_harness_models::candidates_contract::INTERFACE_ID.as_str(),
            "prepare_candidate",
            &payload
        )
        .is_err()
    );
    let mut oversized = proposal();
    oversized.adapter_configuration["preserved"] = json!("x".repeat(MAX_SETUP_REQUEST));
    assert!(validate_route(interface, "prepare_setup", &frame(oversized)).is_err());
}

#[test]
fn native_setup_rejects_malformed_and_uncorrelated_proposals() {
    assert!(accepts(proposal()));
    let changes: [fn(&mut HarnessNativeSetupRequest); 4] = [
        |value| value.request.request_id = "changed".into(),
        |value| value.response.request_id = "changed".into(),
        |value| value.response.plugin_id = "changed".into(),
        |value| value.request.schema_version = u16::MAX,
    ];
    for change in changes {
        let mut value = proposal();
        change(&mut value);
        assert!(!accepts(value));
    }
    let mut value = proposal();
    value.adapter_configuration = json!([]);
    assert!(!accepts(value));
    let mut value = proposal();
    value.response.kind = HarnessPrepareCandidateResponseKind::Failure {
        response: bcode_harness_models::HarnessFailure::Unavailable,
    };
    assert!(!accepts(value));
    for payload in [b"{}".as_slice(), b"null".as_slice()] {
        assert!(validate_route(contract::INTERFACE_ID.as_str(), "prepare_setup", payload).is_err());
    }
}

#[test]
fn candidate_preparation_decoder_requires_exact_operation_version_and_shape() {
    let value = proposal();
    let mut envelope = ManagedSessionRequest {
        schema_version: bcode_ipc::harness::MANAGED_SESSION_VERSION,
        operation: ManagedSessionOperation::PrepareCandidate,
        request_json: serde_json::to_string(&value.request).unwrap(),
    };
    assert!(envelope.decode_prepare_candidate().is_ok());
    envelope.operation = ManagedSessionOperation::DiscoverCandidates;
    assert!(envelope.decode_prepare_candidate().is_err());
    envelope.operation = ManagedSessionOperation::PrepareCandidate;
    envelope.schema_version = u16::MAX;
    assert!(envelope.decode_prepare_candidate().is_err());
    envelope.schema_version = bcode_ipc::harness::MANAGED_SESSION_VERSION;
    envelope.request_json = json!({"request_id": "prepare", "unknown": true}).to_string();
    assert!(envelope.decode_prepare_candidate().is_err());
}
