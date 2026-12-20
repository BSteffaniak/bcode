use super::*;
use bcode_plugin_sdk::composer::{
    ComposerDocument, ComposerSearchRequest, PluginComposerContributor, composer_search_payload,
};
use bcode_plugin_sdk::{PluginConfigContext, ServiceCancellation};

/// The snapshot a successful search answered with.
fn snapshot_of(response: &ServiceResponse) -> ComposerSnapshot {
    bcode_plugin_sdk::decode_endpoint_response_payload::<contract::client::SearchEndpoint>(
        &response.payload,
    )
    .unwrap()
    .into()
}

/// The search request a context carries.
fn request_of(context: &NativeServiceContext) -> ComposerSearchRequest {
    decode_composer_search(&context.request.payload).unwrap()
}

fn context() -> NativeServiceContext {
    let document = ComposerDocument {
        document_id: "doc".into(),
        revision: 1,
        text: "@src".into(),
        cursor: 4,
        selection: None,
    };
    let request = ComposerSearchRequest {
        contribution_id: crate::CONTRIBUTION_ID.into(),
        request_id: "search".into(),
        activation: crate::FileReferenceContributor.activate(&document).unwrap(),
        document,
        max_results: 8,
        interaction_state: std::collections::BTreeMap::new(),
        action_id: None,
    };
    NativeServiceContext {
        plugin_id: "bcode.file-references".into(),
        request: ServiceRequest {
            interface_id: contract::INTERFACE_ID_STR.into(),
            operation: contract::OP_SEARCH.as_str().into(),
            payload: composer_search_payload(&request).unwrap(),
        },
        config: PluginConfigContext::default(),
        events: ServiceEventEmitter::default(),
        cancellation: ServiceCancellation::default(),
        bridge: ServiceBridge::default(),
        transient_progress_limits: TransientProgressLimits::default(),
    }
}

fn invoke(context: NativeServiceContext) -> ServiceResponse {
    FileReferencesPlugin.invoke_service(context)
}

#[test]
fn malformed_payload_and_unsupported_routes_are_bounded_errors() {
    for payload in [b"{".to_vec(), vec![0xff], b"{}".to_vec()] {
        let mut context = context();
        context.request.payload = payload;
        assert_eq!(invoke(context).error.unwrap().code, "invalid_request");
    }
    let mut context = context();
    context.request.operation = "unknown".into();
    assert_eq!(invoke(context).error.unwrap().code, "unsupported_service");
}

#[test]
fn unavailable_and_bad_config_return_valid_error_snapshots() {
    for (config, expected) in [
        (serde_json::Value::Null, "search_unavailable"),
        (
            serde_json::json!({"workspace_root":"/untrusted"}),
            "invalid_config",
        ),
        (serde_json::json!({"max_results":"bad"}), "invalid_config"),
    ] {
        let mut context = context();
        let request = request_of(&context);
        context.config.config = config;
        let response = invoke(context);
        assert!(response.error.is_none());
        let snapshot = snapshot_of(&response);
        assert_eq!(
            snapshot.state,
            ComposerSnapshotState::Error {
                code: expected.into()
            }
        );
        assert_eq!(
            snapshot.candidates,
            [] as [bcode_plugin_sdk::composer::ComposerCandidate; 0]
        );
        snapshot.validate_for(&request).unwrap();
    }
}

extern "C" fn cancelled_reply(
    _request: *const u8,
    _request_len: usize,
    output: *mut u8,
    capacity: usize,
    output_len: *mut usize,
    _data: *mut std::ffi::c_void,
) -> i32 {
    let response =
        ServiceBridgeResponse::Service(bcode_tool::ToolInvocationServiceResolution::Cancelled);
    let Ok(bytes) = serde_json::to_vec(&response) else {
        return 1;
    };
    if bytes.len() > capacity {
        return 1;
    }
    // SAFETY: bridge provides valid output buffers and capacity was checked.
    unsafe {
        *output_len = bytes.len();
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), output, bytes.len());
    }
    bcode_plugin_sdk::SERVICE_BRIDGE_STATUS_OK
}

#[test]
fn contribution_dispatch_accepts_own_and_legacy_only() {
    for selector in ["", crate::CONTRIBUTION_ID, "another"] {
        let mut context = context();
        let mut request = request_of(&context);
        selector.clone_into(&mut request.contribution_id);
        context.request.payload = composer_search_payload(&request).unwrap();
        let response = invoke(context);
        if selector == "another" {
            assert_eq!(response.error.unwrap().code, "unsupported_contribution");
        } else {
            assert!(response.error.is_none());
            assert_eq!(
                snapshot_of(&response).state,
                ComposerSnapshotState::Error {
                    code: "search_unavailable".into()
                }
            );
        }
    }
}

#[derive(Debug)]
struct UncertainSearchReply {
    cancellation: ServiceCancellation,
}

impl bcode_plugin_sdk::ProductHostBridge for UncertainSearchReply {
    fn request(
        &self,
        _request: &ServiceBridgeRequest,
    ) -> Result<ServiceBridgeResponse, bcode_plugin_sdk::ServiceBridgeError> {
        self.cancellation.cancel();
        Err(bcode_plugin_sdk::ServiceBridgeError::Unavailable)
    }
}

#[test]
fn cancellation_after_nested_dispatch_does_not_claim_no_effects() {
    let mut context = context();
    context.bridge = ServiceBridge::from_owned(
        std::sync::Arc::new(UncertainSearchReply {
            cancellation: context.cancellation.clone(),
        }),
        context.cancellation.clone(),
    );
    let snapshot = snapshot_of(&invoke(context));
    assert_eq!(
        snapshot.state,
        ComposerSnapshotState::Error {
            code: "search_unavailable".into(),
        }
    );
    assert_eq!(
        snapshot.candidates,
        [] as [bcode_plugin_sdk::composer::ComposerCandidate; 0]
    );
}

#[test]
fn typed_path_cancellation_is_preserved_without_reason_inference() {
    let request = request_of(&context());
    let paths = bcode_filesystem_models::SearchPathsOutput::terminal(
        bcode_filesystem_models::SearchPathsState::Cancelled,
        "not_used_to_classify_cancellation",
    );
    assert_eq!(
        crate::search::snapshot(&request, paths).unwrap_err(),
        "cancelled"
    );
}

#[test]
fn unavailable_path_reason_does_not_masquerade_as_typed_cancellation() {
    let request = request_of(&context());
    let paths = bcode_filesystem_models::SearchPathsOutput::terminal(
        bcode_filesystem_models::SearchPathsState::Unavailable,
        "cancelled",
    );
    assert_eq!(
        crate::search::snapshot(&request, paths).unwrap_err(),
        "search_unavailable"
    );
}

#[test]
fn cancellation_before_search_and_in_nested_reply_are_truthful() {
    for nested in [false, true] {
        let mut context = context();
        if nested {
            context.bridge = ServiceBridge::new(
                Some(cancelled_reply),
                std::ptr::null_mut(),
                context.cancellation.clone(),
            );
        } else {
            context.cancellation.cancel();
        }
        let snapshot = snapshot_of(&invoke(context));
        assert_eq!(
            snapshot.state,
            ComposerSnapshotState::Error {
                code: "cancelled".into()
            }
        );
        assert_eq!(
            snapshot.candidates,
            [] as [bcode_plugin_sdk::composer::ComposerCandidate; 0]
        );
    }
}
