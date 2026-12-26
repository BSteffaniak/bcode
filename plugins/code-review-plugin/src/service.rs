//! `code-review/v1` and `review-discovery/v1` over the typed data layer.
//!
//! Each operation calls one `bcode_code_review` function. Repository reads and discovery fail
//! with the code of the underlying error, other operations with their own stable code; an
//! unreadable plugin configuration is `invalid_config`.

use bcode_code_review::data::DataError;
use bcode_code_review::{CodeReviewConfig, ReviewStore, StoreError, store};
use bcode_code_review_models as models;
use bcode_code_review_models::{code_review_contract as contract, review_discovery_contract};
use bcode_code_review_provider::{DiscoveryContributor as _, ProviderCallError};
use bcode_plugin_sdk::PluginConfigContext;
use bmux_plugin_sdk::author::{self, Call};

use crate::CodeReviewPlugin;

fn data_failure(error: &DataError) -> author::Error {
    author::Error::service(error.code(), error.to_string())
}

fn store_failure(code: &str, error: &StoreError) -> author::Error {
    author::Error::service(code, error.to_string())
}

/// The stored review state the plugin's configuration selects.
fn configured_store(settings: &PluginConfigContext) -> author::Result<ReviewStore> {
    settings
        .typed_or_default::<CodeReviewConfig>()
        .map(ReviewStore::new)
        .map_err(|error| author::Error::service("invalid_config", error.to_string()))
}

/// The stored review state for the invocation `cx` serves.
fn store_of(cx: &Call) -> author::Result<ReviewStore> {
    configured_store(&crate::settings(cx)?)
}

/// Operations answered by the repository read state's `$read`.
macro_rules! reads {
    ($($operation:ident($request:ident) -> $response:ident = $read:ident,)*) => {
        $(
            fn $operation(
                &self,
                _cx: &Call,
                request: models::$request,
            ) -> impl Future<Output = author::Result<models::$response>> + Send {
                // There is no background timer; idle `cat-file` processes stop on the next call.
                self.data.evict_idle();
                std::future::ready(
                    self.data.$read(&request).map_err(|error| data_failure(&error)),
                )
            }
        )*
    };
}

/// Operations answered by `$answer` over the configured store; their failures are `$code`.
macro_rules! stored {
    ($($operation:ident($request:ident) -> $response:ident = $code:literal, $answer:expr,)*) => {
        $(
            fn $operation(
                &self,
                cx: &Call,
                request: models::$request,
            ) -> impl Future<Output = author::Result<models::$response>> + Send {
                let answer: fn(
                    &ReviewStore,
                    models::$request,
                ) -> Result<models::$response, StoreError> = $answer;
                std::future::ready(store_of(cx).and_then(|store| {
                    answer(&store, request).map_err(|error| store_failure($code, &error))
                }))
            }
        )*
    };
}

/// Operations answered by `$answer`, which reads no stored state; their failures are `$code`.
macro_rules! stateless {
    ($($operation:ident($request:ident) -> $response:ident = $code:literal, $answer:expr,)*) => {
        $(
            fn $operation(
                &self,
                _cx: &Call,
                request: models::$request,
            ) -> impl Future<Output = author::Result<models::$response>> + Send {
                let answer: fn(models::$request) -> Result<models::$response, StoreError> =
                    $answer;
                std::future::ready(answer(request).map_err(|error| store_failure($code, &error)))
            }
        )*
    };
}

impl contract::v1::CodeReview for CodeReviewPlugin {
    reads! {
        sources_resolve(ResolveReviewSourcesRequest) -> ResolveReviewSourcesResponse = resolve_sources,
        sources_token(ReviewSourcesTokenRequest) -> ReviewSourcesTokenResponse = sources_token,
        index_get(ReviewIndexRequest) -> ReviewIndexResponse = index_get,
        index_get_many(ReviewIndexManyRequest) -> ReviewIndexManyResponse = index_get_many,
        file_hunks_get(ReviewFileHunksRequest) -> ReviewFileHunksResponse = file_hunks_get,
        blob_lines_get(ReviewBlobLinesRequest) -> ReviewBlobLinesResponse = blob_lines_get,
        refs_search(ReviewRefsSearchRequest) -> ReviewRefsSearchResponse = refs_search,
        commits_page(ReviewCommitsPageRequest) -> ReviewCommitsPageResponse = commits_page,
        files_search(ReviewFilesSearchRequest) -> ReviewFilesSearchResponse = files_search,
        stack_attribution(ReviewStackAttributionRequest) -> ReviewStackAttributionResponse = stack_attribution,
        repo_state(ReviewRepoStateRequest) -> ReviewRepoStateResponse = repo_state,
        revisions_compare(ReviewRevisionsCompareRequest) -> ReviewRevisionsCompareResponse = revisions_compare,
        patch_ids_get(ReviewPatchIdsRequest) -> ReviewPatchIdsResponse = patch_ids_get,
        comments_follow(ReviewCommentsFollowRequest) -> ReviewCommentsFollowResponse = comments_follow,
        content_pin(ReviewContentPinRequest) -> ReviewContentPinResponse = content_pin,
        compare_layers(ReviewCompareLayersRequest) -> ReviewCompareLayersResponse = compare_layers,
        compare_marks(ReviewCompareMarksRequest) -> ReviewCompareMarksResponse = compare_marks,
        versions_keep(ReviewVersionsKeepRequest) -> ReviewVersionsKeepResponse = versions_keep,
        paths_list(ReviewPathsListRequest) -> ReviewPathsListResponse = paths_list,
        paths_search(ReviewPathsSearchRequest) -> ReviewPathsSearchResponse = paths_search,
        paths_resolve(ReviewPathsResolveRequest) -> ReviewPathsResolveResponse = paths_resolve,
        paths_find(ReviewPathsFindRequest) -> ReviewPathsFindResponse = paths_find,
        worktree_marks(ReviewWorktreeMarksRequest) -> ReviewWorktreeMarksResponse = worktree_marks,
    }

    stateless! {
        create_review(CreateReviewRequest) -> ReviewSummary = "review_failed", |request| store::create_review(&request),
        repo_file_get(RepositoryFileRequest) -> RepositoryFileResponse = "repo_file_get_failed", |request| store::repository_file(&request),
        diff_get(GetReviewDiffRequest) -> ReviewDiffResponse = "review_diff_failed", |request| ReviewStore::default().review_diff(request),
        publish_bundle_preview(PublishBundleRequest) -> PublishReviewPreviewResponse = "review_publish_preview_failed", |request| store::preview_bundle(&request),
        publish_bundle_submit(PublishBundleRequest) -> PublishReviewResponse = "review_publish_submit_failed", |request| store::submit_bundle(&request),
    }

    fn publishers_list(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<models::ListReviewPublishersResponse>> + Send {
        std::future::ready(Ok(models::ListReviewPublishersResponse {
            publishers: store::publishers(),
        }))
    }

    stored! {
        workspace_list(ListReviewWorkspacesRequest) -> ListReviewWorkspacesResponse = "workspace_list_failed", |store, request| store.list_workspaces(&request),
        workspace_create(CreateReviewWorkspaceRequest) -> CreateReviewWorkspaceResponse = "workspace_create_failed", |store, request| store.create_workspace(request),
        workspace_get(GetReviewWorkspaceRequest) -> GetReviewWorkspaceResponse = "workspace_get_failed", |store, request| store.get_workspace(request),
        workspace_update(UpdateReviewWorkspaceRequest) -> UpdateReviewWorkspaceResponse = "workspace_update_failed", |store, request| store.update_workspace(request),
        workspace_archive(ArchiveReviewWorkspaceRequest) -> ArchiveReviewWorkspaceResponse = "workspace_archive_failed", |store, request| store.archive_workspace(request),
        draft_list(ListDraftsRequest) -> ListDraftsResponse = "draft_list_failed", |store, request| store.list_drafts(&request),
        draft_save(SaveDraftRequest) -> SaveDraftResponse = "draft_save_failed", |store, request| store.save_draft(request),
        draft_delete(DeleteDraftRequest) -> DeleteDraftResponse = "draft_delete_failed", |store, request| store.delete_draft(request),
        draft_update(UpdateDraftRequest) -> UpdateDraftResponse = "draft_update_failed", |store, request| store.update_draft(request),
        thread_link_session(LinkThreadSessionRequest) -> LinkThreadSessionResponse = "thread_link_session_failed", |store, request| store.link_thread_session(request),
        thread_resolve(ResolveThreadRequest) -> ResolveThreadResponse = "thread_resolve_failed", |store, request| store.resolve_thread(request),
        thread_classify(ClassifyThreadRequest) -> ClassifyThreadResponse = "thread_classify_failed", |store, request| store.classify_thread(request),
        suggestions_list(ListReviewSuggestionsRequest) -> ListReviewSuggestionsResponse = "suggestion_list_failed", |store, request| store.list_suggestions(&request),
        suggestion_save(SaveReviewSuggestionRequest) -> SaveReviewSuggestionResponse = "suggestion_save_failed", |store, request| store.save_suggestion(request),
        suggestion_delete(DeleteReviewSuggestionRequest) -> DeleteReviewSuggestionResponse = "suggestion_delete_failed", |store, request| store.delete_suggestion(request),
        ai_exchanges_list(ListReviewAiExchangesRequest) -> ListReviewAiExchangesResponse = "ai_exchange_list_failed", |store, request| store.list_ai_exchanges(&request),
        ai_exchange_save(SaveReviewAiExchangeRequest) -> SaveReviewAiExchangeResponse = "ai_exchange_save_failed", |store, request| store.save_ai_exchange(request),
        ai_exchange_delete(DeleteReviewAiExchangeRequest) -> DeleteReviewAiExchangeResponse = "ai_exchange_delete_failed", |store, request| store.delete_ai_exchange(request),
        context_get(ReviewContextRequest) -> ReviewContextResponse = "review_context_failed", |store, request| store.review_context(request),
        comments_list(ReviewContextRequest) -> ReviewCommentsResponse = "review_comments_failed", |store, request| store.review_comments(request),
        thread_get(GetReviewThreadRequest) -> ReviewThreadResponse = "review_thread_failed", |store, request| store.review_thread(request),
        bundle_get(PublishReviewRequest) -> ReviewBundle = "review_bundle_failed", |store, request| store.review_bundle(request),
        publish_preview(PublishReviewRequest) -> PublishReviewPreviewResponse = "review_publish_preview_failed", |store, request| store.publish_preview(request),
        publish_submit(PublishReviewRequest) -> PublishReviewResponse = "review_publish_submit_failed", |store, request| store.publish_submit(request),
        publish_record_save(SavePublishRecordRequest) -> SavePublishRecordResponse = "publish_record_save_failed", |store, request| store.save_publish_record(request),
        publish_records_list(ListPublishRecordsRequest) -> ListPublishRecordsResponse = "publish_records_list_failed", |store, request| store.list_publish_records(&request),
        external_import_save(SaveExternalReviewImportRequest) -> SaveExternalReviewImportResponse = "external_import_save_failed", |store, request| store.save_external_import(request),
        external_imports_list(ListExternalReviewImportsRequest) -> ListExternalReviewImportsResponse = "external_imports_list_failed", |store, request| store.list_external_imports(&request),
        conversation_save(SaveReviewConversationRequest) -> SaveReviewConversationResponse = "conversation_save_failed", |store, request| store.save_conversation(request),
        conversation_get(GetReviewConversationRequest) -> GetReviewConversationResponse = "conversation_get_failed", |store, request| store.conversation(&request),
    }
}

/// Git topology discovery.
impl review_discovery_contract::v1::ReviewDiscovery for CodeReviewPlugin {
    fn manifest(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<models::ReviewDiscoveryManifest>> + Send {
        std::future::ready(Ok(
            bcode_code_review::discovery::git::GitDiscovery.manifest()
        ))
    }

    fn discover(
        &self,
        _cx: &Call,
        request: models::ReviewDiscoveryRequest,
    ) -> impl Future<Output = author::Result<models::ReviewDiscoveryResponse>> + Send {
        std::future::ready(
            bcode_code_review::discovery::git::GitDiscovery
                .discover(&request)
                .map_err(|error: ProviderCallError| {
                    author::Error::service(error.code, error.message)
                }),
        )
    }
}

#[cfg(test)]
mod tests;
