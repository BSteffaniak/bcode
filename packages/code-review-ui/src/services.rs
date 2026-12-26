//! Typed access to review data.
//!
//! [`ReviewServices`] is the UI's handle on everything a review reads or writes:
//!
//! * repository reads (sources, file indexes, hunks, blob lines, search, attribution) through a
//!   shared [`ReviewData`];
//! * stored review state (workspaces, drafts and threads, AI exchanges, suggestions, publish
//!   records, imports) through a [`ReviewStore`];
//! * review-source providers, publishers, and importers that plugins serve through the host's
//!   plugin services ([`ReviewServices::transport`]); built-in ones run in this process.
//!
//! Every request type implements [`Operation`], so a call is `services.call(request).await` and
//! the response type follows from the request. Calls run on the blocking pool (repository reads
//! spawn git processes and stored state opens a database), never on the UI thread. The data and
//! store are the same code the code review plugin serves, so the UI and the daemon agree on
//! every record.

use std::sync::{Arc, Mutex};

use bcode_code_review::provider::{
    DiscoveryContributor, ProviderCallError, ProviderRegistry, RemoteDiscovery, RemoteReviewSource,
    ReviewSourceProvider, ServiceCall, plugin_manifests,
};
use bcode_code_review::{DataError, ReviewData, ReviewStore, StoreError};
use bcode_code_review_models as models;
use bcode_code_review_models::ReviewStackLimit;

use crate::host::{HostTransport, ReviewHost};

/// Error code of stored-state failures.
pub const STORE_ERROR_FAILED: &str = "review_store_failed";

/// Result of one [`ReviewServices`] call.
pub type ServiceResult<T> = Result<T, ProviderCallError>;

/// One request the review data layer answers.
pub trait Operation: Send + 'static {
    /// Response of the request.
    type Response: Send + 'static;

    /// Stable operation name (the code review service operation of the same request).
    const NAME: &'static str;

    /// Answer the request.
    ///
    /// # Errors
    ///
    /// * The data layer's failure, with its stable error code.
    fn run(self, data: &ReviewData, store: &ReviewStore) -> ServiceResult<Self::Response>;
}

/// Preview a client-built bundle with a built-in publisher.
#[derive(Debug, Clone)]
pub struct PreviewBundle(pub models::PublishBundleRequest);

/// Submit a client-built bundle with a built-in publisher.
#[derive(Debug, Clone)]
pub struct SubmitBundle(pub models::PublishBundleRequest);

fn data_error(error: &DataError) -> ProviderCallError {
    ProviderCallError {
        code: error.code().to_owned(),
        message: error.to_string(),
    }
}

fn store_error(error: &StoreError) -> ProviderCallError {
    let code = match error {
        StoreError::WorkspaceDeleted(_) => models::REVIEW_WORKSPACE_DELETED,
        _ => STORE_ERROR_FAILED,
    };
    ProviderCallError {
        code: code.to_owned(),
        message: error.to_string(),
    }
}

fn with_data<T>(
    data: &ReviewData,
    call: impl FnOnce(&ReviewData) -> Result<T, DataError>,
) -> ServiceResult<T> {
    // There is no background timer; idle `cat-file` processes stop on the next call.
    data.evict_idle();
    call(data).map_err(|error| data_error(&error))
}

/// Implements [`Operation`] for repository reads.
macro_rules! data_operations {
    ($($request:ty => $response:ty, $name:expr, $method:ident;)*) => {
        $(
            impl Operation for $request {
                type Response = $response;
                const NAME: &'static str = $name;

                fn run(
                    self,
                    data: &ReviewData,
                    _store: &ReviewStore,
                ) -> ServiceResult<Self::Response> {
                    with_data(data, |data| data.$method(&self))
                }
            }
        )*
    };
}

/// Implements [`Operation`] for stored-state requests.
macro_rules! store_operations {
    ($($request:ty => $response:ty, $name:expr, |$store:ident, $req:ident| $body:expr;)*) => {
        $(
            impl Operation for $request {
                type Response = $response;
                const NAME: &'static str = $name;

                fn run(
                    self,
                    _data: &ReviewData,
                    $store: &ReviewStore,
                ) -> ServiceResult<Self::Response> {
                    let $req = self;
                    $body.map_err(|error| store_error(&error))
                }
            }
        )*
    };
}

data_operations! {
    models::ResolveReviewSourcesRequest => models::ResolveReviewSourcesResponse,
        "review.sources.resolve", resolve_sources;
    models::ReviewSourcesTokenRequest => models::ReviewSourcesTokenResponse,
        "review.sources.token", sources_token;
    models::ReviewIndexRequest => models::ReviewIndexResponse,
        "review.index.get", index_get;
    models::ReviewIndexManyRequest => models::ReviewIndexManyResponse,
        "review.index.get_many", index_get_many;
    models::ReviewFileHunksRequest => models::ReviewFileHunksResponse,
        "review.file.hunks.get", file_hunks_get;
    models::ReviewBlobLinesRequest => models::ReviewBlobLinesResponse,
        "review.blob.lines.get", blob_lines_get;
    models::ReviewRefsSearchRequest => models::ReviewRefsSearchResponse,
        "review.refs.search", refs_search;
    models::ReviewCommitsPageRequest => models::ReviewCommitsPageResponse,
        "review.commits.page", commits_page;
    models::ReviewFilesSearchRequest => models::ReviewFilesSearchResponse,
        "review.files.search", files_search;
    models::ReviewStackAttributionRequest => models::ReviewStackAttributionResponse,
        "review.stack.attribution", stack_attribution;
    models::ReviewRepoStateRequest => models::ReviewRepoStateResponse,
        "review.repo.state", repo_state;
    models::ReviewRevisionsCompareRequest => models::ReviewRevisionsCompareResponse,
        "review.revisions.compare", revisions_compare;
    models::ReviewPatchIdsRequest => models::ReviewPatchIdsResponse,
        "review.patch_ids.get", patch_ids_get;
    models::ReviewCommentsFollowRequest => models::ReviewCommentsFollowResponse,
        "review.comments.follow", comments_follow;
    models::ReviewContentPinRequest => models::ReviewContentPinResponse,
        "review.content.pin", content_pin;
    models::ReviewCompareLayersRequest => models::ReviewCompareLayersResponse,
        "review.compare.layers", compare_layers;
    models::ReviewCompareMarksRequest => models::ReviewCompareMarksResponse,
        "review.compare.marks", compare_marks;
    models::ReviewVersionsKeepRequest => models::ReviewVersionsKeepResponse,
        "review.versions.keep", versions_keep;
    models::ReviewPathsListRequest => models::ReviewPathsListResponse,
        "review.paths.list", paths_list;
    models::ReviewPathsSearchRequest => models::ReviewPathsSearchResponse,
        "review.paths.search", paths_search;
    models::ReviewPathsResolveRequest => models::ReviewPathsResolveResponse,
        "review.paths.resolve", paths_resolve;
    models::ReviewPathsFindRequest => models::ReviewPathsFindResponse,
        "review.paths.find", paths_find;
    models::ReviewWorktreeMarksRequest => models::ReviewWorktreeMarksResponse,
        "review.worktree.marks", worktree_marks;
}

store_operations! {
    models::RecordLayerVersionsRequest => models::RecordLayerVersionsResponse,
        models::OP_REVIEW_HISTORY_RECORD, |store, request| store.record_layer_versions(request);
    models::ListLayerVersionsRequest => models::ListLayerVersionsResponse,
        models::OP_REVIEW_HISTORY_LIST, |store, request| store.list_layer_versions(&request);
    models::RecordLayerLooksRequest => models::RecordLayerLooksResponse,
        models::OP_REVIEW_LOOKS_RECORD, |store, request| store.record_layer_looks(request);
    models::ListLayerLooksRequest => models::ListLayerLooksResponse,
        models::OP_REVIEW_LOOKS_LIST, |store, request| store.list_layer_looks(&request);
    models::ListReviewWorkspacesRequest => models::ListReviewWorkspacesResponse,
        "review.workspace.list", |store, request| store.list_workspaces(&request);
    models::CreateReviewWorkspaceRequest => models::CreateReviewWorkspaceResponse,
        "review.workspace.create", |store, request| store.create_workspace(request);
    models::GetReviewWorkspaceRequest => models::GetReviewWorkspaceResponse,
        "review.workspace.get", |store, request| store.get_workspace(request);
    models::UpdateReviewWorkspaceRequest => models::UpdateReviewWorkspaceResponse,
        "review.workspace.update", |store, request| store.update_workspace(request);
    models::ArchiveReviewWorkspaceRequest => models::ArchiveReviewWorkspaceResponse,
        "review.workspace.archive", |store, request| store.archive_workspace(request);
    models::ListDraftsRequest => models::ListDraftsResponse,
        "draft.list", |store, request| store.list_drafts(&request);
    models::SaveDraftRequest => models::SaveDraftResponse,
        "draft.save", |store, request| store.save_draft(request);
    models::DeleteDraftRequest => models::DeleteDraftResponse,
        "draft.delete", |store, request| store.delete_draft(request);
    models::UpdateDraftRequest => models::UpdateDraftResponse,
        "draft.update", |store, request| store.update_draft(request);
    models::LinkThreadSessionRequest => models::LinkThreadSessionResponse,
        "thread.link_session", |store, request| store.link_thread_session(request);
    models::ResolveThreadRequest => models::ResolveThreadResponse,
        "thread.resolve", |store, request| store.resolve_thread(request);
    models::ClassifyThreadRequest => models::ClassifyThreadResponse,
        "thread.classify", |store, request| store.classify_thread(request);
    models::ListReviewAiExchangesRequest => models::ListReviewAiExchangesResponse,
        "review.ai_exchanges.list", |store, request| store.list_ai_exchanges(&request);
    models::SaveReviewAiExchangeRequest => models::SaveReviewAiExchangeResponse,
        "review.ai_exchange.save", |store, request| store.save_ai_exchange(request);
    models::DeleteReviewAiExchangeRequest => models::DeleteReviewAiExchangeResponse,
        "review.ai_exchange.delete", |store, request| store.delete_ai_exchange(request);
    models::ListReviewSuggestionsRequest => models::ListReviewSuggestionsResponse,
        "review.suggestions.list", |store, request| store.list_suggestions(&request);
    models::SaveReviewSuggestionRequest => models::SaveReviewSuggestionResponse,
        "review.suggestion.save", |store, request| store.save_suggestion(request);
    models::DeleteReviewSuggestionRequest => models::DeleteReviewSuggestionResponse,
        "review.suggestion.delete", |store, request| store.delete_suggestion(request);
    models::ListPublishRecordsRequest => models::ListPublishRecordsResponse,
        "review.publish.records.list",
        |store, request| store.list_publish_records(&request);
    models::SavePublishRecordRequest => models::SavePublishRecordResponse,
        "review.publish.record.save", |store, request| store.save_publish_record(request);
    models::ListExternalReviewImportsRequest => models::ListExternalReviewImportsResponse,
        "review.external_imports.list",
        |store, request| store.list_external_imports(&request);
    models::SaveExternalReviewImportRequest => models::SaveExternalReviewImportResponse,
        "review.external_import.save",
        |store, request| store.save_external_import(request);
    models::SaveReviewConversationRequest => models::SaveReviewConversationResponse,
        "review.conversation.save", |store, request| store.save_conversation(request);
    models::GetReviewConversationRequest => models::GetReviewConversationResponse,
        "review.conversation.get", |store, request| store.conversation(&request);
    models::BindReviewAssistantRequest => models::BindReviewAssistantResponse,
        "review.assistant.bind", |store, request| store.bind_assistant(request);
    models::GetReviewAssistantRequest => models::GetReviewAssistantResponse,
        "review.assistant.get", |store, request| store.assistant_binding(&request);
    models::ListReviewAssistantsRequest => models::ListReviewAssistantsResponse,
        models::OP_REVIEW_ASSISTANT_LIST, |store, request| store.list_assistants(&request);
    models::UnbindReviewAssistantRequest => models::UnbindReviewAssistantResponse,
        models::OP_REVIEW_ASSISTANT_UNBIND, |store, request| store.unbind_assistant(&request);
    models::GetReviewAssistantSettingsRequest => models::GetReviewAssistantSettingsResponse,
        models::OP_REVIEW_ASSISTANT_SETTINGS_GET,
        |store, request| store.assistant_settings(&request);
    models::SaveReviewAssistantSettingsRequest => models::SaveReviewAssistantSettingsResponse,
        models::OP_REVIEW_ASSISTANT_SETTINGS_SAVE,
        |store, request| store.save_assistant_settings(request);
    models::GetReviewAssistantPanelSizeRequest => models::GetReviewAssistantPanelSizeResponse,
        models::OP_REVIEW_ASSISTANT_PANEL_SIZE_GET,
        |store, request| store.assistant_panel_size(&request);
    models::SaveReviewAssistantPanelSizeRequest => models::SaveReviewAssistantPanelSizeResponse,
        models::OP_REVIEW_ASSISTANT_PANEL_SIZE_SAVE,
        |store, request| store.save_assistant_panel_size(&request);
    models::ListReviewGuidesRequest => models::ListReviewGuidesResponse,
        "guide.list", |store, request| store.list_guides(&request);
    models::CreateReviewGuideRequest => models::CreateReviewGuideResponse,
        "guide.create", |store, request| store.create_guide(request);
    models::ListGuideVersionsRequest => models::ListGuideVersionsResponse,
        "guide.versions.list", |store, request| store.list_guide_versions(&request);
    models::RekeyReviewGuidesRequest => models::RekeyReviewGuidesResponse,
        "guide.rekey", |store, request| store.rekey_guides(&request);
    models::GetGuideVersionRequest => models::GetGuideVersionResponse,
        "guide.version.get", |store, request| store.guide_version(&request);
    models::SaveGuideVersionRequest => models::SaveGuideVersionResponse,
        "guide.version.save", |store, request| store.save_guide_version(request);
    models::ForkGuideVersionRequest => models::ForkGuideVersionResponse,
        "guide.version.fork", |store, request| store.fork_guide_version(request);
    models::SaveGuidePageRequest => models::SaveGuidePageResponse,
        "guide.pages.save", |store, request| store.save_guide_page(request);
    models::ListGuidePagesRequest => models::ListGuidePagesResponse,
        "guide.pages.list", |store, request| store.list_guide_pages(&request);
    models::ListGuideSectionMarksRequest => models::ListGuideSectionMarksResponse,
        "guide.marks.list", |store, request| store.list_guide_section_marks(&request);
    models::SetGuideSectionMarkRequest => models::SetGuideSectionMarkResponse,
        "guide.marks.set", |store, request| store.set_guide_section_mark(request);
    models::ClearGuideSectionMarkRequest => models::ClearGuideSectionMarkResponse,
        "guide.marks.clear", |store, request| store.clear_guide_section_mark(&request);
    models::ListGuideAreasRequest => models::ListGuideAreasResponse,
        "guide.areas.list", |store, request| store.list_guide_areas(&request);
    models::ListGuideThreadsRequest => models::ListGuideThreadsResponse,
        "guide.threads.list", |store, request| store.list_guide_threads(&request);
    models::SaveGuideThreadRequest => models::SaveGuideThreadResponse,
        "guide.threads.save", |store, request| store.save_guide_thread(request);
    PreviewBundle => models::PublishReviewPreviewResponse,
        "review.publish.bundle.preview",
        |_store, request| bcode_code_review::store::preview_bundle(&request.0);
    SubmitBundle => models::PublishReviewResponse,
        "review.publish.bundle.submit",
        |_store, request| bcode_code_review::store::submit_bundle(&request.0);
}

/// Where calls run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Execution {
    /// On the Tokio blocking pool.
    Pool,
    /// On the calling task, in call order (deterministic test scenarios).
    #[cfg(test)]
    Inline,
}

/// The UI's handle on review data; cheap to clone, shared by every task.
#[derive(Clone)]
pub struct ReviewServices {
    /// Repository reads: internally synchronized, shared by every task without a lock.
    data: Arc<ReviewData>,
    store: ReviewStore,
    host: Arc<dyn ReviewHost>,
    execution: Execution,
    stack_limit: ReviewStackLimit,
    conversation: Arc<crate::config::conversation::ConversationConfig>,
    assistant: Arc<crate::assistant::profile::AssistantConfig>,
    compare: crate::config::compare::CompareConfig,
    guide: Arc<bcode_code_review::guide::config::GuideConfig>,
    /// How sessions step into and out of permission bypass.
    permissions: bcode_config::PermissionsConfig,
    /// Which of the review's sessions run in permission bypass during this launch.
    bypass: Arc<Mutex<crate::bypass::BypassPolicy>>,
    /// Whether stepping into bypass was confirmed during this launch.
    bypass_confirmation: Arc<Mutex<crate::bypass::Confirmation>>,
    /// Every notification shown during this launch, on any screen.
    notifications: crate::notifications::NotificationLog,
    /// Providers and contributors: built-in ones, plus plugin-backed ones once found.
    providers: Arc<Mutex<ProviderRegistry>>,
    /// Whether plugin-backed providers were looked for (once, in the background).
    plugins_sought: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(test)]
    probe: Arc<probe::Probe>,
    /// Test state (such as a temporary state directory) that lives as long as any clone.
    #[cfg(test)]
    _guard: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

impl std::fmt::Debug for ReviewServices {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReviewServices")
            .field("store", &self.store)
            .finish_non_exhaustive()
    }
}

impl ReviewServices {
    /// Services over `store` and the plugin services of `host`.
    #[must_use]
    pub fn new(store: ReviewStore, host: Arc<dyn ReviewHost>) -> Self {
        Self {
            data: Arc::default(),
            store,
            host,
            execution: Execution::Pool,
            stack_limit: ReviewStackLimit::default(),
            conversation: Arc::default(),
            assistant: Arc::default(),
            compare: crate::config::compare::CompareConfig::default(),
            guide: Arc::default(),
            permissions: bcode_config::PermissionsConfig::default(),
            bypass: Arc::default(),
            bypass_confirmation: Arc::default(),
            notifications: crate::notifications::NotificationLog::default(),
            providers: Arc::default(),
            plugins_sought: Arc::default(),
            #[cfg(test)]
            probe: Arc::default(),
            #[cfg(test)]
            _guard: None,
        }
    }

    /// Keep immutable results (file indexes, merge bases) and what providers report (pull
    /// requests, stacks) in the on-disk `cache` too, so a later run opens from it. Call before
    /// the services are cloned.
    #[must_use]
    pub fn with_cache(mut self, cache: Arc<bcode_code_review::cache::ReviewCache>) -> Self {
        self.data = Arc::new(ReviewData::with_cache(Arc::clone(&cache)));
        {
            let mut providers = lock(&self.providers);
            *providers = std::mem::take(&mut *providers).with_cache(cache);
        }
        self
    }

    /// Use `limit` for stacks: what providers are asked to cut, and when the app warns.
    #[must_use]
    pub const fn with_stack_limit(mut self, limit: ReviewStackLimit) -> Self {
        self.stack_limit = limit;
        self
    }

    /// Register a built-in review-source provider (called in-process). Built-in providers win
    /// over plugin-backed ones with the same id.
    #[must_use]
    pub fn with_source(self, provider: Arc<dyn ReviewSourceProvider>) -> Self {
        lock(&self.providers).add_source(provider);
        self
    }

    /// Register every provider and contributor of `registry` (called in-process).
    #[must_use]
    pub fn with_providers(self, registry: &ProviderRegistry) -> Self {
        {
            let mut providers = lock(&self.providers);
            for route in registry.sources() {
                providers.add_source(Arc::clone(&route.provider));
            }
            for route in registry.contributors() {
                providers.add_contributor(Arc::clone(&route.contributor));
            }
        }
        self
    }

    /// Register a built-in discovery contributor (called in-process).
    #[must_use]
    pub fn with_contributor(self, contributor: Arc<dyn DiscoveryContributor>) -> Self {
        lock(&self.providers).add_contributor(contributor);
        self
    }

    /// The providers and contributors to ask now: the built-in ones, plus those a running
    /// Bcode's plugins offer once they are found. Finding them starts on the first call, in the
    /// background (a [`crate::host::StandaloneHost`] starts Bcode for it when needed), so nothing
    /// built in waits for Bcode and the standalone app works without it.
    #[must_use]
    pub fn providers(&self) -> ProviderRegistry {
        if !self
            .plugins_sought
            .swap(true, std::sync::atomic::Ordering::AcqRel)
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let services = self.clone();
            handle.spawn(async move { services.add_plugin_providers().await });
        }
        lock(&self.providers).clone()
    }

    /// Add the providers and contributors a running Bcode's plugins offer that are not built in.
    /// Their calls block on the host from the blocking threads provider work runs on.
    async fn add_plugin_providers(&self) {
        let Ok(found) = plugin_manifests(&self.transport()).await else {
            return;
        };
        let handle = tokio::runtime::Handle::current();
        let call = |plugin_id: String, interface: &'static str| -> ServiceCall {
            let (host, handle) = (Arc::clone(&self.host), handle.clone());
            Box::new(move |operation, payload| {
                handle
                    .block_on(host.invoke_plugin(
                        plugin_id.clone(),
                        interface.to_owned(),
                        operation.to_owned(),
                        payload,
                    ))
                    .map_err(ProviderCallError::from)
            })
        };
        let mut registry = lock(&self.providers);
        for (plugin_id, manifest) in found.sources {
            if registry.source(&manifest.id).is_none() {
                let invoke = call(
                    plugin_id,
                    bcode_code_review_models::review_source_contract::INTERFACE_ID_STR,
                );
                registry.add_source(Arc::new(RemoteReviewSource::new(manifest, invoke)));
            }
        }
        for (plugin_id, manifest) in found.contributors {
            let invoke = call(
                plugin_id,
                models::review_discovery_contract::INTERFACE_ID_STR,
            );
            registry.add_contributor(Arc::new(RemoteDiscovery::new(manifest, invoke)));
        }
    }

    /// Run blocking provider work: on the blocking pool, or on the calling task in scenario tests.
    ///
    /// # Errors
    ///
    /// * `work`'s error, or a failure when the blocking task did not finish.
    pub async fn blocking<T, F>(&self, work: F) -> Result<T, ProviderCallError>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T, ProviderCallError> + Send + 'static,
    {
        match self.execution {
            Execution::Pool => tokio::task::spawn_blocking(work).await.map_err(|error| {
                ProviderCallError::new(
                    models::REVIEW_SOURCE_ERROR_FAILED,
                    format!("provider work did not finish: {error}"),
                )
            })?,
            #[cfg(test)]
            Execution::Inline => work(),
        }
    }

    /// The repository reads, for blocking work that drives them directly (opening a review).
    #[must_use]
    pub fn data(&self) -> Arc<ReviewData> {
        Arc::clone(&self.data)
    }

    /// Every notification shown during this launch (clones share it).
    #[must_use]
    pub fn notifications(&self) -> crate::notifications::NotificationLog {
        self.notifications.clone()
    }

    /// The configured stack layer limit.
    #[must_use]
    pub const fn stack_limit(&self) -> ReviewStackLimit {
        self.stack_limit
    }

    /// How pull request conversations show and stay current.
    #[must_use]
    pub fn conversation_config(&self) -> Arc<crate::config::conversation::ConversationConfig> {
        Arc::clone(&self.conversation)
    }

    /// The review assistant's configuration.
    #[must_use]
    pub fn assistant_config(&self) -> Arc<crate::assistant::profile::AssistantConfig> {
        Arc::clone(&self.assistant)
    }

    /// Use `config` for the review assistant.
    #[must_use]
    pub fn with_assistant(mut self, config: crate::assistant::profile::AssistantConfig) -> Self {
        self.assistant = Arc::new(config);
        self
    }

    /// How pull requests are compared with earlier versions.
    #[must_use]
    pub const fn compare_config(&self) -> crate::config::compare::CompareConfig {
        self.compare
    }

    /// Use `config` for comparisons with earlier versions.
    #[must_use]
    pub const fn with_compare(mut self, config: crate::config::compare::CompareConfig) -> Self {
        self.compare = config;
        self
    }

    /// How guided reviews are written and shown.
    #[must_use]
    pub fn guide_config(&self) -> Arc<bcode_code_review::guide::config::GuideConfig> {
        Arc::clone(&self.guide)
    }

    /// How sessions step into and out of permission bypass.
    #[must_use]
    pub const fn permissions(&self) -> bcode_config::PermissionsConfig {
        self.permissions
    }

    /// Use `permissions` for stepping sessions into and out of permission bypass.
    #[must_use]
    pub const fn with_permissions(mut self, permissions: bcode_config::PermissionsConfig) -> Self {
        self.permissions = permissions;
        self
    }

    /// Which of the review's sessions run in permission bypass during this launch.
    #[must_use]
    pub fn bypass_policy(&self) -> crate::bypass::BypassPolicy {
        self.bypass
            .lock()
            .map_or_else(|poisoned| *poisoned.into_inner(), |policy| *policy)
    }

    /// Whether stepping into bypass may go ahead now (see
    /// [`crate::bypass::Confirmation::step_in`]).
    #[must_use]
    pub fn confirm_bypass(&self, dont_ask_again: bool) -> (bool, Option<String>) {
        match self.bypass_confirmation.lock() {
            Ok(mut confirmation) => confirmation.step_in(dont_ask_again),
            Err(poisoned) => poisoned.into_inner().step_in(dont_ask_again),
        }
    }

    /// Keep the choice not to be asked before stepping into bypass at `path`.
    #[cfg(test)]
    #[must_use]
    pub fn with_bypass_confirmation_at(mut self, path: std::path::PathBuf) -> Self {
        self.bypass_confirmation = Arc::new(Mutex::new(crate::bypass::Confirmation::at(path)));
        self
    }

    /// Start as `launch` asked: with review-wide bypass on, confirmed by the flag itself.
    #[must_use]
    pub fn with_launch(self, launch: crate::ReviewLaunch) -> Self {
        if launch.permission_mode == bcode_session_models::TurnPermissionMode::Bypass {
            self.set_bypass_policy(crate::bypass::BypassPolicy {
                review_wide: true,
                ..self.bypass_policy()
            });
            match self.bypass_confirmation.lock() {
                Ok(mut confirmation) => confirmation.confirm(),
                Err(poisoned) => poisoned.into_inner().confirm(),
            }
        }
        self
    }

    /// Replace which of the review's sessions run in permission bypass.
    pub fn set_bypass_policy(&self, policy: crate::bypass::BypassPolicy) {
        match self.bypass.lock() {
            Ok(mut current) => *current = policy,
            Err(poisoned) => *poisoned.into_inner() = policy,
        }
    }

    /// Use `config` for guided reviews.
    #[must_use]
    pub fn with_guide(mut self, config: bcode_code_review::guide::config::GuideConfig) -> Self {
        self.guide = Arc::new(config);
        self
    }

    /// Use `config` for pull request conversations.
    #[must_use]
    pub fn with_conversation(
        mut self,
        config: crate::config::conversation::ConversationConfig,
    ) -> Self {
        self.conversation = Arc::new(config);
        self
    }

    /// Services that answer on the calling task, so scenario tests observe completions in a
    /// fixed order.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn inline(
        store: ReviewStore,
        host: Arc<dyn ReviewHost>,
        guard: Arc<dyn std::any::Any + Send + Sync>,
    ) -> Self {
        Self {
            execution: Execution::Inline,
            _guard: Some(guard),
            // Scenario tests register their providers; nothing is looked for in the background.
            plugins_sought: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            ..Self::new(store, host)
        }
    }

    /// The stored-state configuration.
    #[must_use]
    pub const fn store(&self) -> &ReviewStore {
        &self.store
    }

    /// The host whose plugin services serve providers, publishers, and importers.
    #[must_use]
    pub fn host(&self) -> &dyn ReviewHost {
        self.host.as_ref()
    }

    /// Call `E` on `plugin` with its checked frames.
    ///
    /// # Errors
    ///
    /// The plugin's failure, or a frame that does not decode.
    pub async fn call_plugin<E: bcode_code_review::provider::TypedServiceEndpoint>(
        &self,
        plugin: &str,
        request: &E::Request,
    ) -> Result<E::Response, String>
    where
        E::Request: serde::Serialize,
        E::Response: serde::de::DeserializeOwned,
    {
        let frame = bcode_code_review::provider::request_frame::<E>(request)
            .map_err(|error| error.message)?;
        let response = self
            .host
            .invoke_plugin(
                plugin.to_owned(),
                E::INTERFACE_ID.as_str().to_owned(),
                E::OPERATION.as_str().to_owned(),
                frame,
            )
            .await
            .map_err(|error| error.message)?;
        bcode_code_review::provider::response_of::<E>(&response).map_err(|error| error.message)
    }

    /// Provider transport over the host's plugin services.
    #[must_use]
    pub fn transport(&self) -> HostTransport<'_> {
        HostTransport(self.host.as_ref())
    }

    /// Answer `request`.
    ///
    /// # Errors
    ///
    /// * The data layer's failure, with its stable error code.
    pub async fn call<O: Operation>(&self, request: O) -> ServiceResult<O::Response> {
        #[cfg(test)]
        self.probe.observe(O::NAME)?;
        match self.execution {
            Execution::Pool => {
                let (data, store) = (Arc::clone(&self.data), self.store.clone());
                tokio::task::spawn_blocking(move || request.run(&data, &store))
                    .await
                    .map_err(|error| ProviderCallError {
                        code: models::REVIEW_SOURCE_ERROR_FAILED.to_owned(),
                        message: format!("{} did not finish: {error}", O::NAME),
                    })?
            }
            #[cfg(test)]
            Execution::Inline => {
                let response = request.run(&self.data, &self.store);
                // A delayed answer lets work started later finish first, as a slow call would.
                for _ in 0..self.probe.delay(O::NAME) {
                    tokio::task::yield_now().await;
                }
                response
            }
        }
    }

    /// Answer `request` on the calling thread, outside the call log and injected failures.
    #[cfg(test)]
    pub(crate) fn answer<O: Operation>(&self, request: O) -> ServiceResult<O::Response> {
        request.run(&self.data, &self.store)
    }

    /// Make every later call of `operation` fail (or succeed again when `fail` is false).
    #[cfg(test)]
    pub(crate) fn set_failing(&self, operation: &str, fail: bool) {
        self.probe.set_failing(operation, fail);
    }

    /// Calls of `operation` made so far (failed ones included).
    #[cfg(test)]
    pub(crate) fn calls(&self, operation: &str) -> usize {
        self.probe.calls(operation)
    }

    /// Answer every later call of `operation` only after `yields` yields to other tasks (none
    /// when zero), so work started after it finishes first.
    #[cfg(test)]
    pub(crate) fn set_delay(&self, operation: &str, yields: u32) {
        self.probe.set_delay(operation, yields);
    }
}

/// Lock `mutex`, recovering the guard if a holder panicked (the registry stays usable).
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod probe {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Mutex;

    use bcode_code_review::provider::ProviderCallError;

    /// Fails or delays chosen operations.
    #[derive(Debug, Default)]
    pub struct Probe {
        failing: Mutex<BTreeSet<String>>,
        delays: Mutex<BTreeMap<String, u32>>,
        calls: Mutex<BTreeMap<String, usize>>,
    }

    impl Probe {
        pub fn delay(&self, name: &str) -> u32 {
            self.delays
                .lock()
                .expect("delay lock")
                .get(name)
                .copied()
                .unwrap_or(0)
        }

        pub fn set_delay(&self, name: &str, yields: u32) {
            let mut delays = self.delays.lock().expect("delay lock");
            if yields == 0 {
                delays.remove(name);
            } else {
                delays.insert(name.to_owned(), yields);
            }
        }

        pub fn calls(&self, name: &str) -> usize {
            self.calls
                .lock()
                .expect("calls lock")
                .get(name)
                .copied()
                .unwrap_or(0)
        }

        pub fn observe(&self, name: &str) -> Result<(), ProviderCallError> {
            *self
                .calls
                .lock()
                .expect("calls lock")
                .entry(name.to_owned())
                .or_default() += 1;
            if self.failing.lock().expect("failing lock").contains(name) {
                return Err(ProviderCallError {
                    code: "test_failure".to_owned(),
                    message: format!("{name} failed (test)"),
                });
            }
            Ok(())
        }

        pub fn set_failing(&self, name: &str, fail: bool) {
            let mut failing = self.failing.lock().expect("failing lock");
            if fail {
                failing.insert(name.to_owned());
            } else {
                failing.remove(name);
            }
        }
    }
}
