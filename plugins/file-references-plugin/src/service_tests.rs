use super::*;
use bcode_plugin_sdk::composer::{
    ComposerDocument, ComposerSearchRequest, PluginComposerContributor,
};
use bcode_plugin_sdk::definition::invocation_services::HostAnswer;
use bcode_plugin_sdk::{
    InvocationHost, InvocationHostPort, NestedCall, PluginConfigContext, ServiceCancellation,
    ServiceOutcome,
};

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

#[tokio::test]
async fn a_call_without_a_product_host_is_refused() {
    let refused = FileReferencesPlugin
        .search(&Call::detached(), request().into())
        .await
        .unwrap_err();
    assert_eq!(refused.service_code(), Some("unavailable"));
}

#[tokio::test]
async fn an_invalid_document_is_a_bounded_error() {
    let mut request = request();
    request.document.cursor = usize::MAX;
    let refused = search(&context(), &request).await.unwrap_err();
    assert_eq!(refused.service_code(), Some("invalid_request"));
}

#[tokio::test]
async fn unavailable_and_bad_config_return_valid_error_snapshots() {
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
        let snapshot = search(&context, &request).await.unwrap();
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

/// Answers each search with `outcome`, after cancelling the invocation when it has one.
struct Answers {
    outcome: ServiceOutcome,
    cancels: Option<ServiceCancellation>,
}

impl InvocationHost for Answers {
    fn call_service(&self, _call: NestedCall) -> HostAnswer<ServiceOutcome> {
        if let Some(cancellation) = &self.cancels {
            cancellation.cancel();
        }
        Box::pin(std::future::ready(self.outcome.clone()))
    }
}

#[tokio::test]
async fn contribution_dispatch_accepts_own_and_legacy_only() {
    for selector in ["", crate::CONTRIBUTION_ID, "another"] {
        let mut request = request();
        selector.clone_into(&mut request.contribution_id);
        let answer = search(&context(), &request).await;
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

#[tokio::test]
async fn cancellation_after_nested_dispatch_does_not_claim_no_effects() {
    let mut context = context();
    context.host = InvocationHostPort::serving(
        std::sync::Arc::new(Answers {
            outcome: ServiceOutcome::failed("unavailable", "unavailable"),
            cancels: Some(context.cancellation.clone()),
        }),
        context.cancellation.clone(),
    );
    let snapshot = search(&context, &request()).await.unwrap();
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

#[tokio::test]
async fn cancellation_before_search_and_in_nested_reply_are_truthful() {
    for nested in [false, true] {
        let mut context = context();
        if nested {
            context.host = InvocationHostPort::serving(
                std::sync::Arc::new(Answers {
                    outcome: ServiceOutcome::Cancelled,
                    cancels: None,
                }),
                context.cancellation.clone(),
            );
        } else {
            context.cancellation.cancel();
        }
        let snapshot = search(&context, &request()).await.unwrap();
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
