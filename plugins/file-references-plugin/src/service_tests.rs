use super::*;
use bcode_plugin_sdk::composer::{
    ComposerDocument, ComposerSearchRequest, PluginComposerContributor,
};
use bcode_plugin_sdk::{PluginConfigContext, ServiceCancellation};

fn request() -> ComposerSearchRequest {
    let document = ComposerDocument {
        document_id: "doc".into(),
        revision: 1,
        text: "@src".into(),
        cursor: 4,
        selection: None,
    };
    ComposerSearchRequest {
        contribution_id: crate::CONTRIBUTION_ID.into(),
        request_id: "search".into(),
        activation: crate::FileReferenceContributor.activate(&document).unwrap(),
        document,
        max_results: 8,
        interaction_state: std::collections::BTreeMap::new(),
        action_id: None,
    }
}

fn context() -> NativeServiceContext {
    NativeServiceContext {
        plugin_id: "bcode.file-references".into(),
        request: ServiceRequest {
            interface_id: contract::INTERFACE_ID_STR.into(),
            operation: contract::OP_SEARCH.as_str().into(),
            payload: Vec::new(),
        },
        config: PluginConfigContext::default(),
        events: ServiceEventEmitter::default(),
        cancellation: ServiceCancellation::default(),
        bridge: ServiceBridge::default(),
        host: bcode_plugin_sdk::InvocationHostPort::default(),
        transient_progress_limits: TransientProgressLimits::default(),
    }
}

#[test]
fn a_call_without_a_product_host_is_refused() {
    let host = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let refused = host
        .block_on(FileReferencesPlugin::default().search(&Call::detached(), request().into()))
        .unwrap_err();
    assert_eq!(refused.service_code(), Some("unavailable"));
}

#[test]
fn an_invalid_document_is_a_bounded_error() {
    let mut request = request();
    request.document.cursor = usize::MAX;
    let refused = search(&context(), &request).unwrap_err();
    assert_eq!(refused.service_code(), Some("invalid_request"));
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
        let request = request();
        context.config.config = config;
        let snapshot = search(&context, &request).unwrap();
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
        let mut request = request();
        selector.clone_into(&mut request.contribution_id);
        let answer = search(&context(), &request);
        if selector == "another" {
            assert_eq!(
                answer.unwrap_err().service_code(),
                Some("unsupported_contribution")
            );
        } else {
            assert_eq!(
                answer.unwrap().state,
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
    let snapshot = search(&context, &request()).unwrap();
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
    let request = request();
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
    let request = request();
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
        let snapshot = search(&context, &request()).unwrap();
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
