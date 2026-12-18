//! The service adapters, driven through the plugin entry point with checked frames.

use bcode_code_review::testing::fixture::{FixtureSpec, GitFixture};
use bcode_code_review_models::code_review_contract::client as op;
use bcode_code_review_models::{
    BrowseOptions, GetReviewWorkspaceRequest, REVIEW_ERROR_PATH_REJECTED,
    ResolveReviewSourcesRequest, ReviewBlobLinesRequest, ReviewSource, ReviewSourceKind,
    ReviewTarget, ReviewWorkspace, UpdateReviewWorkspaceRequest,
};
use bcode_code_review_provider::{TypedServiceEndpoint, request_frame, response_of};
use bcode_plugin_sdk::prelude::{RustPlugin as _, ServiceResponse};

fn call_frame(
    plugin: &mut crate::CodeReviewPlugin,
    operation: &str,
    payload: &[u8],
    config: &serde_json::Value,
) -> ServiceResponse {
    let context = serde_json::from_value(serde_json::json!({
        "plugin_id": "bcode.code_review",
        "request": {
            "interface_id": bcode_code_review_models::code_review_contract::INTERFACE_ID_STR,
            "operation": operation,
            "payload": payload,
        },
        "config": { "config": config },
    }))
    .expect("context");
    plugin.invoke_service(context)
}

/// Call `E` with `request` through the plugin entry point.
fn call<E: TypedServiceEndpoint>(
    plugin: &mut crate::CodeReviewPlugin,
    request: &E::Request,
    config: &serde_json::Value,
) -> ServiceResponse
where
    E::Request: serde::Serialize,
{
    call_frame(
        plugin,
        E::OPERATION.as_str(),
        &request_frame::<E>(request).expect("request frame"),
        config,
    )
}

fn answer<E: TypedServiceEndpoint>(response: &ServiceResponse) -> E::Response
where
    E::Response: serde::de::DeserializeOwned,
{
    assert!(response.error.is_none(), "{:?}", response.error);
    response_of::<E>(&response.payload).expect("response frame")
}

#[test]
fn repository_reads_decode_requests_and_map_errors_to_stable_codes() {
    let fixture = GitFixture::generate(FixtureSpec::small());
    let mut plugin = crate::CodeReviewPlugin::default();
    let none = serde_json::Value::Null;
    let repo_path = fixture.root().display().to_string();
    let response = call::<op::SourcesResolveEndpoint>(
        &mut plugin,
        &op::SourcesResolveRequest {
            request: ResolveReviewSourcesRequest {
                repo_path: repo_path.clone(),
                sources: vec![ReviewSource {
                    id: "s".to_owned(),
                    label: "Last commit".to_owned(),
                    kind: ReviewSourceKind::LastCommit,
                    included: true,
                }],
                provider_resolutions: Vec::new(),
                browse: BrowseOptions::default(),
            },
        },
        &none,
    );
    let resolved = answer::<op::SourcesResolveEndpoint>(&response);
    assert_eq!(resolved.sources.len(), 1);

    let response = call::<op::BlobLinesGetEndpoint>(
        &mut plugin,
        &op::BlobLinesGetRequest {
            request: serde_json::from_value::<ReviewBlobLinesRequest>(serde_json::json!({
                "repo_path": repo_path,
                "blob": {"kind": "revision", "revision": {"kind": "working_tree"}, "path": "../x"},
                "start_line": 1,
                "count": 1,
            }))
            .expect("request"),
        },
        &none,
    );
    assert_eq!(
        response.error.map(|error| error.code),
        Some(REVIEW_ERROR_PATH_REJECTED.to_string())
    );

    // A payload that is not the operation's checked frame is refused.
    let response = call_frame(
        &mut plugin,
        op::SourcesResolveEndpoint::OPERATION.as_str(),
        b"1",
        &none,
    );
    assert_eq!(
        response.error.map(|error| error.code),
        Some("invalid_request".to_string())
    );
}

#[test]
fn stored_state_uses_the_configured_state_directory() {
    let fixture = GitFixture::generate(FixtureSpec::small());
    let state = tempfile::tempdir().expect("state");
    let config = serde_json::json!({ "state_dir": state.path() });
    let mut plugin = crate::CodeReviewPlugin::default();
    let mut workspace = ReviewWorkspace::from_target(fixture.root(), ReviewTarget::LastCommit);
    workspace.id = "workspace-1".to_owned();
    let repo_path = fixture.root().display().to_string();

    let response = call::<op::WorkspaceUpdateEndpoint>(
        &mut plugin,
        &op::WorkspaceUpdateRequest {
            request: UpdateReviewWorkspaceRequest {
                repo_path: repo_path.clone(),
                workspace,
                base: None,
            },
        },
        &config,
    );
    assert!(response.error.is_none(), "{:?}", response.error);
    assert!(state.path().join("code-review.db").exists());

    let get = op::WorkspaceGetRequest {
        request: GetReviewWorkspaceRequest {
            repo_path,
            workspace_id: "workspace-1".to_owned(),
        },
    };
    let response = call::<op::WorkspaceGetEndpoint>(&mut plugin, &get, &config);
    let loaded = answer::<op::WorkspaceGetEndpoint>(&response);
    assert_eq!(
        loaded.workspace.map(|workspace| workspace.id).as_deref(),
        Some("workspace-1")
    );

    let response = call::<op::WorkspaceGetEndpoint>(
        &mut plugin,
        &get,
        &serde_json::json!({ "state_location": "elsewhere" }),
    );
    assert_eq!(
        response.error.map(|error| error.code),
        Some("invalid_config".to_string())
    );
}
