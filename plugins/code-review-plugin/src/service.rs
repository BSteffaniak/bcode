//! Adapters from `code-review/v1` operations to the typed data layer.
//!
//! Each operation decodes its checked request frame, calls one `bcode_code_review` function,
//! and encodes the checked response frame. Failures map to the operation's stable error code; a
//! payload that is not the operation's frame is `invalid_request` and an unreadable plugin
//! configuration is `invalid_config`.

use bcode_code_review::data::DataError;
use bcode_code_review::{CodeReviewConfig, ReviewData, ReviewStore, StoreError, store};
use bcode_code_review_models::code_review_contract::client as op;
use bcode_code_review_provider::{ProviderCallError, ProviderResult, TypedServiceEndpoint, serve};
use bcode_plugin_sdk::prelude::{ServiceRequest, ServiceResponse};
use serde::Serialize;
use serde::de::DeserializeOwned;

fn respond(result: ProviderResult<Vec<u8>>) -> ServiceResponse {
    match result {
        Ok(payload) => ServiceResponse::ok(payload),
        Err(error) => ServiceResponse::error(error.code, error.message),
    }
}

fn data_failure(error: &DataError) -> ProviderCallError {
    ProviderCallError::new(error.code(), error.to_string())
}

/// Serve a repository read operation, or return `None` when `request` is not one.
pub fn dispatch_data(data: &ReviewData, request: &ServiceRequest) -> Option<ServiceResponse> {
    /// Answer `E` with the data layer's `read`.
    fn read<E: TypedServiceEndpoint>(
        request: &ServiceRequest,
        read: impl FnOnce(E::Request) -> Result<E::Response, DataError>,
    ) -> ServiceResponse
    where
        E::Request: DeserializeOwned,
        E::Response: Serialize,
    {
        respond(serve::<E>(&request.payload, |call| {
            read(call).map_err(|error| data_failure(&error))
        }))
    }
    // There is no background timer; idle `cat-file` processes stop on the next call.
    data.evict_idle();
    let operation = request.operation.as_str();
    macro_rules! reads {
        ($($endpoint:ident => $method:ident,)*) => {
            $(
                if operation == op::$endpoint::OPERATION.as_str() {
                    return Some(read::<op::$endpoint>(request, |call| {
                        data.$method(&call.request)
                    }));
                }
            )*
        };
    }
    reads! {
        SourcesResolveEndpoint => resolve_sources,
        SourcesTokenEndpoint => sources_token,
        IndexGetEndpoint => index_get,
        IndexGetManyEndpoint => index_get_many,
        FileHunksGetEndpoint => file_hunks_get,
        BlobLinesGetEndpoint => blob_lines_get,
        RefsSearchEndpoint => refs_search,
        CommitsPageEndpoint => commits_page,
        FilesSearchEndpoint => files_search,
        StackAttributionEndpoint => stack_attribution,
        RepoStateEndpoint => repo_state,
        RevisionsCompareEndpoint => revisions_compare,
        PatchIdsGetEndpoint => patch_ids_get,
        CompareLayersEndpoint => compare_layers,
        CompareMarksEndpoint => compare_marks,
        VersionsKeepEndpoint => versions_keep,
        PathsListEndpoint => paths_list,
        PathsSearchEndpoint => paths_search,
        PathsResolveEndpoint => paths_resolve,
        PathsFindEndpoint => paths_find,
        WorktreeMarksEndpoint => worktree_marks,
    }
    None
}

/// Serve a stored-state or review operation, or return `None` when `request` is not one.
///
/// `config` reads the plugin configuration; it is called only by operations that use stored
/// state, after their request decoded.
// One arm per operation: a dispatch table.
#[allow(clippy::too_many_lines)]
pub fn dispatch_store(
    request: &ServiceRequest,
    config: impl FnOnce() -> Result<CodeReviewConfig, serde_json::Error>,
) -> Option<ServiceResponse> {
    /// Answer `E` with `operation` over the configured store; its failures are `code`.
    fn stored<E: TypedServiceEndpoint>(
        request: &ServiceRequest,
        config: impl FnOnce() -> Result<CodeReviewConfig, serde_json::Error>,
        code: &str,
        operation: impl FnOnce(&ReviewStore, E::Request) -> Result<E::Response, StoreError>,
    ) -> ServiceResponse
    where
        E::Request: DeserializeOwned,
        E::Response: Serialize,
    {
        respond(serve::<E>(&request.payload, |call| {
            let store = config()
                .map(ReviewStore::new)
                .map_err(|error| ProviderCallError::new("invalid_config", error.to_string()))?;
            operation(&store, call).map_err(|error| ProviderCallError::new(code, error.to_string()))
        }))
    }
    /// Answer `E` with `operation`, which reads no stored state; its failures are `code`.
    fn stateless<E: TypedServiceEndpoint>(
        request: &ServiceRequest,
        code: &str,
        operation: impl FnOnce(E::Request) -> Result<E::Response, StoreError>,
    ) -> ServiceResponse
    where
        E::Request: DeserializeOwned,
        E::Response: Serialize,
    {
        respond(serve::<E>(&request.payload, |call| {
            operation(call).map_err(|error| ProviderCallError::new(code, error.to_string()))
        }))
    }

    let operation = request.operation.as_str();
    let is = |name: &str| operation == name;
    macro_rules! stored {
        ($endpoint:ident, $code:literal, &$method:ident) => {
            stored!(@ $endpoint, $code, |store, call| store.$method(&call.request))
        };
        ($endpoint:ident, $code:literal, $method:ident) => {
            stored!(@ $endpoint, $code, |store, call| store.$method(call.request))
        };
        (@ $endpoint:ident, $code:literal, $answer:expr) => {
            if is(op::$endpoint::OPERATION.as_str()) {
                return Some(stored::<op::$endpoint>(request, config, $code, $answer));
            }
        };
    }
    macro_rules! stateless {
        ($endpoint:ident, $code:literal, &$answer:path) => {
            stateless!($endpoint, $code, |request| $answer(&request))
        };
        ($endpoint:ident, $code:literal, $answer:expr) => {
            if is(op::$endpoint::OPERATION.as_str()) {
                return Some(stateless::<op::$endpoint>(request, $code, |call| {
                    $answer(call.request)
                }));
            }
        };
    }

    stateless!(CreateReviewEndpoint, "review_failed", &store::create_review);
    stateless!(
        RepoFileGetEndpoint,
        "repo_file_get_failed",
        &store::repository_file
    );
    stateless!(DiffGetEndpoint, "review_diff_failed", |request| {
        ReviewStore::default().review_diff(request)
    });
    if is(op::PublishersListEndpoint::OPERATION.as_str()) {
        return Some(stateless::<op::PublishersListEndpoint>(
            request,
            "review_publishers_failed",
            |()| {
                Ok(bcode_code_review_models::ListReviewPublishersResponse {
                    publishers: store::publishers(),
                })
            },
        ));
    }
    stateless!(
        PublishBundlePreviewEndpoint,
        "review_publish_preview_failed",
        &store::preview_bundle
    );
    stateless!(
        PublishBundleSubmitEndpoint,
        "review_publish_submit_failed",
        &store::submit_bundle
    );
    stored!(
        WorkspaceListEndpoint,
        "workspace_list_failed",
        &list_workspaces
    );
    stored!(
        WorkspaceCreateEndpoint,
        "workspace_create_failed",
        create_workspace
    );
    stored!(WorkspaceGetEndpoint, "workspace_get_failed", get_workspace);
    stored!(
        WorkspaceUpdateEndpoint,
        "workspace_update_failed",
        update_workspace
    );
    stored!(
        WorkspaceArchiveEndpoint,
        "workspace_archive_failed",
        archive_workspace
    );
    stored!(DraftListEndpoint, "draft_list_failed", &list_drafts);
    stored!(DraftSaveEndpoint, "draft_save_failed", save_draft);
    stored!(DraftDeleteEndpoint, "draft_delete_failed", delete_draft);
    stored!(DraftUpdateEndpoint, "draft_update_failed", update_draft);
    stored!(
        ThreadLinkSessionEndpoint,
        "thread_link_session_failed",
        link_thread_session
    );
    stored!(
        ThreadResolveEndpoint,
        "thread_resolve_failed",
        resolve_thread
    );
    stored!(
        ThreadClassifyEndpoint,
        "thread_classify_failed",
        classify_thread
    );
    stored!(
        SuggestionsListEndpoint,
        "suggestion_list_failed",
        &list_suggestions
    );
    stored!(
        SuggestionSaveEndpoint,
        "suggestion_save_failed",
        save_suggestion
    );
    stored!(
        SuggestionDeleteEndpoint,
        "suggestion_delete_failed",
        delete_suggestion
    );
    stored!(
        AiExchangesListEndpoint,
        "ai_exchange_list_failed",
        &list_ai_exchanges
    );
    stored!(
        AiExchangeSaveEndpoint,
        "ai_exchange_save_failed",
        save_ai_exchange
    );
    stored!(
        AiExchangeDeleteEndpoint,
        "ai_exchange_delete_failed",
        delete_ai_exchange
    );
    stored!(ContextGetEndpoint, "review_context_failed", review_context);
    stored!(
        CommentsListEndpoint,
        "review_comments_failed",
        review_comments
    );
    stored!(ThreadGetEndpoint, "review_thread_failed", review_thread);
    stored!(BundleGetEndpoint, "review_bundle_failed", review_bundle);
    stored!(
        PublishPreviewEndpoint,
        "review_publish_preview_failed",
        publish_preview
    );
    stored!(
        PublishSubmitEndpoint,
        "review_publish_submit_failed",
        publish_submit
    );
    stored!(
        PublishRecordSaveEndpoint,
        "publish_record_save_failed",
        save_publish_record
    );
    stored!(
        PublishRecordsListEndpoint,
        "publish_records_list_failed",
        &list_publish_records
    );
    stored!(
        ExternalImportSaveEndpoint,
        "external_import_save_failed",
        save_external_import
    );
    stored!(
        ExternalImportsListEndpoint,
        "external_imports_list_failed",
        &list_external_imports
    );
    stored!(
        ConversationSaveEndpoint,
        "conversation_save_failed",
        save_conversation
    );
    stored!(
        ConversationGetEndpoint,
        "conversation_get_failed",
        &conversation
    );
    None
}

#[cfg(test)]
mod tests;

/// Serve `review-discovery/v1` with git topology discovery.
pub fn dispatch_discovery(request: &ServiceRequest) -> ServiceResponse {
    match bcode_code_review_provider::serve_discovery(
        &bcode_code_review::discovery::git::GitDiscovery,
        &request.operation,
        &request.payload,
    ) {
        Ok(payload) => ServiceResponse::ok(payload),
        Err(error) => ServiceResponse::error(error.code, error.message),
    }
}
