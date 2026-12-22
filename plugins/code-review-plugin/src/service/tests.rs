//! The service adapters over a fixture repository.

use bcode_code_review::testing::fixture::{FixtureSpec, GitFixture};
use bcode_code_review_models::code_review_contract::v1::CodeReview as _;
use bcode_code_review_models::{
    BrowseOptions, GetReviewWorkspaceRequest, REVIEW_ERROR_PATH_REJECTED,
    ResolveReviewSourcesRequest, ReviewBlobLinesRequest, ReviewSource, ReviewSourceKind,
    ReviewTarget, ReviewWorkspace, UpdateReviewWorkspaceRequest,
};
use bcode_plugin_sdk::PluginConfigContext;
use bmux_plugin_sdk::author::Call;
use futures::executor::block_on;

#[test]
fn repository_reads_map_errors_to_stable_codes() {
    let fixture = GitFixture::generate(FixtureSpec::small());
    let plugin = crate::CodeReviewPlugin::default();
    let cx = Call::detached();
    let repo_path = fixture.root().display().to_string();
    let resolved = block_on(plugin.sources_resolve(
        &cx,
        ResolveReviewSourcesRequest {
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
    ))
    .expect("sources");
    assert_eq!(resolved.sources.len(), 1);

    let refused = block_on(
        plugin.blob_lines_get(
            &cx,
            serde_json::from_value::<ReviewBlobLinesRequest>(serde_json::json!({
                "repo_path": repo_path,
                "blob": {"kind": "revision", "revision": {"kind": "working_tree"}, "path": "../x"},
                "start_line": 1,
                "count": 1,
            }))
            .expect("request"),
        ),
    )
    .expect_err("a path outside the repository");
    assert_eq!(refused.service_code(), Some(REVIEW_ERROR_PATH_REJECTED));
}

#[test]
fn stored_state_uses_the_configured_state_directory() {
    let settings = |config| PluginConfigContext {
        config,
        ..PluginConfigContext::default()
    };
    let fixture = GitFixture::generate(FixtureSpec::small());
    let state = tempfile::tempdir().expect("state");
    let store =
        super::configured_store(&settings(serde_json::json!({ "state_dir": state.path() })))
            .expect("store");
    let mut workspace = ReviewWorkspace::from_target(fixture.root(), ReviewTarget::LastCommit);
    workspace.id = "workspace-1".to_owned();
    let repo_path = fixture.root().display().to_string();

    store
        .update_workspace(UpdateReviewWorkspaceRequest {
            repo_path: repo_path.clone(),
            workspace,
            base: None,
        })
        .expect("update");
    assert!(state.path().join("code-review.db").exists());

    let loaded = store
        .get_workspace(GetReviewWorkspaceRequest {
            repo_path,
            workspace_id: "workspace-1".to_owned(),
        })
        .expect("get");
    assert_eq!(
        loaded.workspace.map(|workspace| workspace.id).as_deref(),
        Some("workspace-1")
    );

    let refused = super::configured_store(&settings(
        serde_json::json!({ "state_location": "elsewhere" }),
    ))
    .expect_err("an unreadable configuration");
    assert_eq!(refused.service_code(), Some("invalid_config"));
}
