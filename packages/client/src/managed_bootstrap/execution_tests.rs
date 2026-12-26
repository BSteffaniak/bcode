//! Deferred-auth client route guards; no transport or native process is needed.
use super::*;

fn catalog_frame() -> Vec<u8> {
    managed::request_frame::<endpoint::ExecutionCatalogEndpoint>(
        &endpoint::ExecutionCatalogRequest {
            request: managed::ManagedExecutionCatalogRequest {
                request_id: "catalog".into(),
                instances: Vec::new(),
                provider_plugin_id: None,
                model_id: None,
            },
        },
    )
    .unwrap()
}

#[test]
fn execution_catalog_uses_managed_application_not_native_plugin_route() {
    let bytes = catalog_frame();
    let interface = managed::INTERFACE_ID_STR;
    assert!(validate_route(interface, "execution-catalog", &bytes).is_ok());
    assert!(validate_route(interface, "start-selected", &bytes).is_err());
    assert!(
        validate_route(
            bcode_harness_models::models_contract::INTERFACE_ID_STR,
            "discover_models",
            &bytes
        )
        .is_err()
    );
    assert!(
        validate_route(
            bcode_harness_models::contract::INTERFACE_ID_STR,
            "open",
            &bytes
        )
        .is_err()
    );
}

#[test]
fn catalog_cannot_smuggle_an_invalid_or_foreign_request() {
    let interface = managed::INTERFACE_ID_STR;
    let invalid = managed::request_frame::<endpoint::ExecutionCatalogEndpoint>(
        &endpoint::ExecutionCatalogRequest {
            request: managed::ManagedExecutionCatalogRequest {
                request_id: " padded".into(),
                instances: Vec::new(),
                provider_plugin_id: None,
                model_id: None,
            },
        },
    )
    .unwrap();
    assert!(validate_route(interface, "execution-catalog", &invalid).is_err());
    let candidates = managed::request_frame::<endpoint::DiscoverCandidatesEndpoint>(
        &endpoint::DiscoverCandidatesRequest {
            request: managed::ManagedCandidatesRequest {
                request_id: "catalog".into(),
            },
        },
    )
    .unwrap();
    assert!(validate_route(interface, "execution-catalog", &candidates).is_err());
}

#[test]
fn candidates_allow_no_native_launch_inputs_or_direct_vendor_route() {
    let interface = managed::INTERFACE_ID_STR;
    let bytes = managed::request_frame::<endpoint::DiscoverCandidatesEndpoint>(
        &endpoint::DiscoverCandidatesRequest {
            request: managed::ManagedCandidatesRequest {
                request_id: "candidate-query".into(),
            },
        },
    )
    .unwrap();
    assert!(validate_route(interface, "discover-candidates", &bytes).is_ok());
    assert!(
        validate_route(
            bcode_harness_models::candidates_contract::INTERFACE_ID_STR,
            "discover_candidates",
            &bytes
        )
        .is_err()
    );
    assert!(validate_route(interface, "discover-candidates", &catalog_frame()).is_err());
}

#[test]
fn authentication_never_travels_the_generic_route() {
    let frame =
        managed::request_frame::<endpoint::AuthStatusEndpoint>(&endpoint::AuthStatusRequest {
            request: managed::ManagedAuthRequest {
                session_id: bcode_session_models::SessionId::new().into(),
                instance_id: "primary".into(),
            },
        })
        .unwrap();
    assert!(validate_route(managed::INTERFACE_ID_STR, "auth-status", &frame).is_err());
}
