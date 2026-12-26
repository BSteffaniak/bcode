//! Persisted review state and the reads and publishers built on it.
//!
//! The store keeps workspaces, drafts and threads, AI exchanges, suggestions, publish records,
//! and external imports, and builds whole-review context, bundles, and diffs from them.
//!
//! State lives in one Turso database per state directory (see [`CodeReviewConfig`]). Every
//! call waits its turn at the database (see `crate::access`), opens it on a worker thread, runs
//! pending migrations the first time this process opens it, and closes it again. The store holds
//! no connection between calls, so any number of review apps and the daemon's plugin use the
//! same database concurrently, each call waiting for the one before it.

mod assistant_bindings;
mod assistant_settings;
mod conversation;
mod db;
mod guides;
mod history;
mod looks;

use assistant_settings::{
    assistant_panel_size_for_request, assistant_settings_for_request,
    save_assistant_panel_size_for_request, save_assistant_settings_for_request,
};
use conversation::{conversation_for_request, save_conversation_for_request};
use guides::{
    clear_guide_section_mark_for_request, create_guide_for_request, delete_guide_for_request,
    delete_guide_thread_for_request, fork_guide_version_for_request, get_guide_for_request,
    get_guide_version_for_request, list_guide_areas_for_request, list_guide_pages_for_request,
    list_guide_section_marks_for_request, list_guide_threads_for_request,
    list_guide_versions_for_request, list_guides_for_request, rekey_guides_for_request,
    save_guide_area_for_request, save_guide_page_for_request, save_guide_thread_for_request,
    save_guide_version_for_request, set_guide_section_mark_for_request, update_guide_for_request,
};
use history::{list_layer_versions_for_request, record_layer_versions_for_request};
use looks::{list_layer_looks_for_request, record_layer_looks_for_request};

use db::{
    CodeReviewDb, now_ms, review_key, review_key_for_scope, surface_id, target_kind, workspace_id,
    workspace_review_key,
};
pub(crate) use db::{state_paths, with_database};

use bcode_code_review_models::{
    ArchiveReviewWorkspaceRequest, ArchiveReviewWorkspaceResponse, BindReviewAssistantRequest,
    BindReviewAssistantResponse, CreateReviewWorkspaceRequest, CreateReviewWorkspaceResponse,
    DeleteDraftRequest, DeleteDraftResponse, DeleteReviewAiExchangeRequest,
    DeleteReviewAiExchangeResponse, DraftAnchor, DraftComment, ExternalReviewImportRecord,
    GetReviewAssistantRequest, GetReviewAssistantResponse, GetReviewDiffRequest,
    GetReviewThreadRequest, GetReviewWorkspaceRequest, GetReviewWorkspaceResponse,
    LinkThreadSessionRequest, LinkThreadSessionResponse, ListDraftsRequest, ListDraftsResponse,
    ListExternalReviewImportsRequest, ListExternalReviewImportsResponse, ListPublishRecordsRequest,
    ListPublishRecordsResponse, ListReviewAiExchangesRequest, ListReviewAiExchangesResponse,
    ListReviewSuggestionsRequest, ListReviewSuggestionsResponse, ListReviewWorkspacesRequest,
    ListReviewWorkspacesResponse, PublishReviewPreviewResponse, PublishReviewRequest,
    PublishReviewResponse, RepositoryFileRequest, RepositoryFileResponse, ResolveThreadRequest,
    ResolveThreadResponse, ReviewAiExchange, ReviewAiExchangeStatus, ReviewAnchorKind,
    ReviewAssistantBinding, ReviewAssistantLookup, ReviewAssistantTag, ReviewBundle,
    ReviewBundleLine, ReviewBundleThread, ReviewContextRequest, ReviewFile, ReviewFileStatus,
    ReviewFileSummary, ReviewHunk, ReviewLine, ReviewLineKind, ReviewPublishRecord,
    ReviewPublisherCapabilities, ReviewPublisherManifest, ReviewScope, ReviewSource,
    ReviewSourceKind, ReviewSuggestion, ReviewSuggestionStatus, ReviewSurface, ReviewSurfaceKind,
    ReviewTarget, ReviewThreadKind, ReviewThreadSeverity, ReviewWorkspace, ReviewWorkspaceListItem,
    SaveDraftRequest, SaveDraftResponse, SaveExternalReviewImportRequest,
    SaveExternalReviewImportResponse, SavePublishRecordRequest, SavePublishRecordResponse,
    SaveReviewAiExchangeRequest, SaveReviewAiExchangeResponse, SaveReviewSuggestionRequest,
    SaveReviewSuggestionResponse, UpdateDraftRequest, UpdateDraftResponse,
    UpdateReviewWorkspaceRequest, UpdateReviewWorkspaceResponse,
};
pub use bcode_code_review_models::{
    CreateReviewRequest, ReviewCommentsResponse, ReviewContextResponse, ReviewDiffResponse,
    ReviewFileDiff, ReviewSummary, ReviewThread, ReviewThreadResponse,
};
use bcode_confined_fs::{Creation, Dir, EntryKind, OpenOptions};
use bcode_path_display::display_from_current_dir;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::future::Future;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use switchy::database::query::{FilterableQuery as _, where_eq};
use switchy::database::schema::{Column, DataType, alter_table, create_table};
use switchy::database::{Database, DatabaseError, DatabaseValue, Row};
use switchy::schema::discovery::code::{CodeMigration, CodeMigrationSource};
use switchy::schema::runner::MigrationRunner;
use switchy::schema::version::VersionTracker;
use thiserror::Error;

const CODE_REVIEW_STATE_DIR_ENV: &str = "BCODE_CODE_REVIEW_STATE_DIR";
const DEFAULT_REPO_STATE_ROOT: &str = ".bcode/code-review";
const DEFAULT_STATE_SUBDIR: &str = "code-review";
const DATABASE_FILE_NAME: &str = "code-review.db";
/// Lock file whose turns (see `crate::access`) every open of the state database takes first.
const ACCESS_LOCK_FILE_NAME: &str = "code-review.db.access.lock";
/// Longest a call waits for its turn at the state database. A turn lasts one call's database
/// work, so a wait this long means a holder that stopped making progress.
const DATABASE_ACCESS_WAIT: Duration = Duration::from_secs(30);
const MIGRATIONS_TABLE: &str = "__bcode_code_review_migrations";
const DATABASE_OPEN_RETRY_ATTEMPTS: u32 = 7;
const DATABASE_OPEN_INITIAL_RETRY_DELAY: Duration = Duration::from_millis(25);
const DATABASE_OPEN_MAX_RETRY_DELAY: Duration = Duration::from_secs(2);
const DATABASE_BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REPOSITORY_FILE_BYTES: u64 = 1_000_000;
/// Times a workspace write reads the row again after another writer replaced it first.
const MAX_WORKSPACE_WRITE_ATTEMPTS: usize = 32;

/// Code review state location preference.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodeReviewStateLocation {
    /// Store code review state under the user's Bcode state directory.
    #[default]
    User,
    /// Store code review state under the repository-local `.bcode/code-review` directory.
    Repo,
}

/// Where code review state is stored.
///
/// The environment variable `BCODE_CODE_REVIEW_STATE_DIR`, when set, overrides both fields;
/// otherwise `state_dir` takes precedence over `state_location`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeReviewConfig {
    /// State location preference. Defaults to the user's Bcode state directory.
    #[serde(default)]
    pub state_location: CodeReviewStateLocation,
    /// Explicit state directory path. Relative paths are resolved against the repository root.
    #[serde(default)]
    pub state_dir: Option<PathBuf>,
}

/// Typed access to persisted review state under one [`CodeReviewConfig`].
///
/// Each method is one blocking call: it resolves the repository root, waits its turn at the
/// state database, opens it on a worker thread (migrating it the first time this process opens
/// it), and performs the operation. Callers on an async runtime should call it from a blocking
/// task.
///
/// # Errors
///
/// Every method returns a [`StoreError`]:
///
/// * [`StoreError::InvalidRequest`] when the repository path is relative or not a directory, or
///   when a request names records that cannot be combined.
/// * [`StoreError::Connection`], [`StoreError::Database`], [`StoreError::Migration`],
///   [`StoreError::Json`], or [`StoreError::MissingColumn`] when the state database cannot be
///   opened, migrated, queried, or decoded.
/// * [`StoreError::Busy`] when other callers kept the state database for
///   longer than a call waits for its turn.
/// * [`StoreError::Io`] when the state directory or its lock file cannot be created.
/// * [`StoreError::Git`] when the repository path is not inside a git worktree.
/// * [`StoreError::Git`] or [`StoreError::Parse`] for operations that read the repository.
/// * [`StoreError::WorkspaceDeleted`] when a change to a saved review finds it deleted.
/// * [`StoreError::Conflict`] when a workspace write keeps losing to other writers.
/// * [`StoreError::UnsupportedPublisher`] for an unknown publisher id.
/// * [`StoreError::RevisionConflict`] when a guided-review write names a revision its record no
///   longer has.
/// * [`StoreError::Guide`] for a guided-review document over a bound, inconsistent, or of
///   another schema version.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewStore {
    config: CodeReviewConfig,
}

/// Generates [`ReviewStore`] methods that forward to the request functions.
macro_rules! store_operations {
    ($($(#[$doc:meta])* $name:ident($request:ty) -> $response:ty => $function:ident $(by $by_ref:tt)?;)*) => {
        impl ReviewStore {
            $(
                $(#[$doc])*
                ///
                /// # Errors
                ///
                /// * See [`ReviewStore`].
                pub fn $name(&self, request: $request) -> Result<$response, StoreError> {
                    $function(request, &self.config)
                }
            )*
        }
    };
}

impl ReviewStore {
    /// Store for `config`.
    #[must_use]
    pub const fn new(config: CodeReviewConfig) -> Self {
        Self { config }
    }

    /// The state configuration this store reads and writes.
    #[must_use]
    pub const fn config(&self) -> &CodeReviewConfig {
        &self.config
    }

    /// Apply `change` to a guide version (`None`: the current one) and write it, in one turn at
    /// the database.
    ///
    /// With `expected_revision`, the version must still be at it. Without, a write that loses a
    /// race reads the version again and applies `change` again. When `change` fails nothing is
    /// written and its error is returned in the inner result.
    ///
    /// # Errors
    ///
    /// * See [`ReviewStore`]; [`StoreError::InvalidRequest`] when the version does not exist.
    pub fn update_guide_version<T, E>(
        &self,
        repo_path: &Path,
        guide_id: String,
        version: Option<u32>,
        expected_revision: Option<u64>,
        change: impl FnMut(&mut bcode_code_review_models::GuideVersion) -> Result<T, E> + Send + 'static,
    ) -> Result<Result<(bcode_code_review_models::GuideVersionRecord, T), E>, StoreError>
    where
        T: Send + 'static,
        E: Send + 'static,
    {
        guides::update_guide_version_for_request(
            repo_path,
            guide_id,
            version,
            expected_revision,
            change,
            &self.config,
        )
    }

    /// File diffs of a review target (no stored state is read).
    ///
    /// # Errors
    ///
    /// * See [`ReviewStore`].
    pub fn review_diff(
        &self,
        request: GetReviewDiffRequest,
    ) -> Result<ReviewDiffResponse, StoreError> {
        review_diff_for_request(request)
    }
}

store_operations! {
    /// Record versions of pull requests in the version log.
    record_layer_versions(bcode_code_review_models::RecordLayerVersionsRequest)
        -> bcode_code_review_models::RecordLayerVersionsResponse
        => record_layer_versions_for_request;
    /// Versions of pull requests from the version log.
    list_layer_versions(&bcode_code_review_models::ListLayerVersionsRequest)
        -> bcode_code_review_models::ListLayerVersionsResponse
        => list_layer_versions_for_request;
    /// Record looks: which versions of pull requests the reviewer saw.
    record_layer_looks(bcode_code_review_models::RecordLayerLooksRequest)
        -> bcode_code_review_models::RecordLayerLooksResponse
        => record_layer_looks_for_request;
    /// Looks at pull requests.
    list_layer_looks(&bcode_code_review_models::ListLayerLooksRequest)
        -> bcode_code_review_models::ListLayerLooksResponse
        => list_layer_looks_for_request;
    /// Workspaces of a repository, most recently updated first.
    list_workspaces(&ListReviewWorkspacesRequest) -> ListReviewWorkspacesResponse
        => list_review_workspaces_for_request;
    /// Create and persist a workspace.
    create_workspace(CreateReviewWorkspaceRequest) -> CreateReviewWorkspaceResponse
        => create_review_workspace_for_request;
    /// One workspace by id.
    get_workspace(GetReviewWorkspaceRequest) -> GetReviewWorkspaceResponse
        => get_review_workspace_for_request;
    /// Store a workspace: with a `base`, merge what it changed from `base` into the stored one;
    /// without, replace or create it.
    update_workspace(UpdateReviewWorkspaceRequest) -> UpdateReviewWorkspaceResponse
        => update_review_workspace_for_request;
    /// Archive a workspace.
    archive_workspace(ArchiveReviewWorkspaceRequest) -> ArchiveReviewWorkspaceResponse
        => archive_review_workspace_for_request;
    /// Draft comments of a review scope.
    list_drafts(&ListDraftsRequest) -> ListDraftsResponse => list_drafts_for_request;
    /// Save a draft comment, creating its thread when needed.
    save_draft(SaveDraftRequest) -> SaveDraftResponse => save_draft_for_request;
    /// Delete a draft comment.
    delete_draft(DeleteDraftRequest) -> DeleteDraftResponse => delete_draft_for_request;
    /// Replace a draft comment's body.
    update_draft(UpdateDraftRequest) -> UpdateDraftResponse => update_draft_for_request;
    /// Link a thread to a Bcode session.
    link_thread_session(LinkThreadSessionRequest) -> LinkThreadSessionResponse
        => link_thread_session_for_request;
    /// Resolve or reopen a thread.
    resolve_thread(ResolveThreadRequest) -> ResolveThreadResponse => resolve_thread_for_request;
    /// Set a thread's kind and severity.
    classify_thread(bcode_code_review_models::ClassifyThreadRequest)
        -> bcode_code_review_models::ClassifyThreadResponse => classify_thread_for_request;
    /// AI exchanges of a review scope.
    list_ai_exchanges(&ListReviewAiExchangesRequest) -> ListReviewAiExchangesResponse
        => list_ai_exchanges_for_request;
    /// Save an AI exchange.
    save_ai_exchange(SaveReviewAiExchangeRequest) -> SaveReviewAiExchangeResponse
        => save_ai_exchange_for_request;
    /// Delete an AI exchange; deleting a missing one succeeds.
    delete_ai_exchange(DeleteReviewAiExchangeRequest) -> DeleteReviewAiExchangeResponse
        => delete_ai_exchange_for_request;
    /// Suggestions of a review scope.
    list_suggestions(&ListReviewSuggestionsRequest) -> ListReviewSuggestionsResponse
        => list_suggestions_for_request;
    /// Save a suggestion.
    save_suggestion(SaveReviewSuggestionRequest) -> SaveReviewSuggestionResponse
        => save_suggestion_for_request;
    /// Delete a suggestion.
    delete_suggestion(bcode_code_review_models::DeleteReviewSuggestionRequest)
        -> bcode_code_review_models::DeleteReviewSuggestionResponse
        => delete_suggestion_for_request;
    /// Publish records of a workspace.
    list_publish_records(&ListPublishRecordsRequest) -> ListPublishRecordsResponse
        => list_publish_records_for_request;
    /// Record one publish of a workspace.
    save_publish_record(SavePublishRecordRequest) -> SavePublishRecordResponse
        => save_publish_record_for_request;
    /// External review imports of a workspace.
    list_external_imports(&ListExternalReviewImportsRequest) -> ListExternalReviewImportsResponse
        => list_external_imports_for_request;
    /// Replace a workspace's snapshot from one importer.
    save_external_import(SaveExternalReviewImportRequest) -> SaveExternalReviewImportResponse
        => save_external_import_for_request;
    /// Replace a review's snapshot of its pull request threads.
    save_conversation(bcode_code_review_models::SaveReviewConversationRequest)
        -> bcode_code_review_models::SaveReviewConversationResponse
        => save_conversation_for_request;
    /// A review's snapshot of its pull request threads.
    conversation(&bcode_code_review_models::GetReviewConversationRequest)
        -> bcode_code_review_models::GetReviewConversationResponse
        => conversation_for_request;
    /// Bind a session to the review it assists (or refresh its binding).
    bind_assistant(BindReviewAssistantRequest) -> BindReviewAssistantResponse
        => bind_assistant_for_request;
    /// The binding of a session, or the newest binding of a review.
    assistant_binding(&GetReviewAssistantRequest) -> GetReviewAssistantResponse
        => assistant_binding_for_request;
    /// Assistant bindings of a repository, most recently refreshed first.
    list_assistants(&bcode_code_review_models::ListReviewAssistantsRequest)
        -> bcode_code_review_models::ListReviewAssistantsResponse
        => list_assistants_for_request;
    /// Remove one session's assistant binding.
    unbind_assistant(&bcode_code_review_models::UnbindReviewAssistantRequest)
        -> bcode_code_review_models::UnbindReviewAssistantResponse
        => unbind_assistant_for_request;
    /// The review app's assistant settings.
    assistant_settings(&bcode_code_review_models::GetReviewAssistantSettingsRequest)
        -> bcode_code_review_models::GetReviewAssistantSettingsResponse
        => assistant_settings_for_request;
    /// Replace the review app's assistant settings.
    save_assistant_settings(bcode_code_review_models::SaveReviewAssistantSettingsRequest)
        -> bcode_code_review_models::SaveReviewAssistantSettingsResponse
        => save_assistant_settings_for_request;
    /// The review app's assistant panel size.
    assistant_panel_size(&bcode_code_review_models::GetReviewAssistantPanelSizeRequest)
        -> bcode_code_review_models::GetReviewAssistantPanelSizeResponse
        => assistant_panel_size_for_request;
    /// Replace the review app's assistant panel size.
    save_assistant_panel_size(&bcode_code_review_models::SaveReviewAssistantPanelSizeRequest)
        -> bcode_code_review_models::SaveReviewAssistantPanelSizeResponse
        => save_assistant_panel_size_for_request;
    /// Create a guide with its first version, under the review key of its target and scope.
    create_guide(bcode_code_review_models::CreateReviewGuideRequest)
        -> bcode_code_review_models::CreateReviewGuideResponse
        => create_guide_for_request;
    /// The guides of a review, most recently changed first.
    list_guides(&bcode_code_review_models::ListReviewGuidesRequest)
        -> bcode_code_review_models::ListReviewGuidesResponse
        => list_guides_for_request;
    /// One guide.
    get_guide(&bcode_code_review_models::GetReviewGuideRequest)
        -> bcode_code_review_models::GetReviewGuideResponse
        => get_guide_for_request;
    /// Replace a guide row when it is still at the revision read.
    update_guide(bcode_code_review_models::UpdateReviewGuideRequest)
        -> bcode_code_review_models::UpdateReviewGuideResponse
        => update_guide_for_request;
    /// Delete a guide with its versions, areas, threads, and marks.
    delete_guide(&bcode_code_review_models::DeleteReviewGuideRequest)
        -> bcode_code_review_models::DeleteReviewGuideResponse
        => delete_guide_for_request;
    /// Move a review's guides to another review key (an unsaved review was saved).
    rekey_guides(&bcode_code_review_models::RekeyReviewGuidesRequest)
        -> bcode_code_review_models::RekeyReviewGuidesResponse
        => rekey_guides_for_request;
    /// One version of a guide, or its current version.
    guide_version(&bcode_code_review_models::GetGuideVersionRequest)
        -> bcode_code_review_models::GetGuideVersionResponse
        => get_guide_version_for_request;
    /// The versions of a guide, oldest first, without their documents.
    list_guide_versions(&bcode_code_review_models::ListGuideVersionsRequest)
        -> bcode_code_review_models::ListGuideVersionsResponse
        => list_guide_versions_for_request;
    /// Replace a version when it is still at the revision read.
    save_guide_version(bcode_code_review_models::SaveGuideVersionRequest)
        -> bcode_code_review_models::SaveGuideVersionResponse
        => save_guide_version_for_request;
    /// Add the next version of a guide.
    fork_guide_version(bcode_code_review_models::ForkGuideVersionRequest)
        -> bcode_code_review_models::ForkGuideVersionResponse
        => fork_guide_version_for_request;
    /// Create a fan-out area, or replace it when it is still at the revision read.
    save_guide_area(bcode_code_review_models::SaveGuideAreaRequest)
        -> bcode_code_review_models::SaveGuideAreaResponse
        => save_guide_area_for_request;
    /// The fan-out areas of a version.
    list_guide_areas(&bcode_code_review_models::ListGuideAreasRequest)
        -> bcode_code_review_models::ListGuideAreasResponse
        => list_guide_areas_for_request;
    /// Create or replace an ask thread.
    save_guide_thread(bcode_code_review_models::SaveGuideThreadRequest)
        -> bcode_code_review_models::SaveGuideThreadResponse
        => save_guide_thread_for_request;
    /// The ask threads of a guide.
    list_guide_threads(&bcode_code_review_models::ListGuideThreadsRequest)
        -> bcode_code_review_models::ListGuideThreadsResponse
        => list_guide_threads_for_request;
    /// Delete an ask thread.
    delete_guide_thread(&bcode_code_review_models::DeleteGuideThreadRequest)
        -> bcode_code_review_models::DeleteGuideThreadResponse
        => delete_guide_thread_for_request;
    /// Mark a guide section reviewed.
    set_guide_section_mark(bcode_code_review_models::SetGuideSectionMarkRequest)
        -> bcode_code_review_models::SetGuideSectionMarkResponse
        => set_guide_section_mark_for_request;
    /// Un-review a guide section.
    clear_guide_section_mark(&bcode_code_review_models::ClearGuideSectionMarkRequest)
        -> bcode_code_review_models::ClearGuideSectionMarkResponse
        => clear_guide_section_mark_for_request;
    /// The reviewed sections of a guide.
    list_guide_section_marks(&bcode_code_review_models::ListGuideSectionMarksRequest)
        -> bcode_code_review_models::ListGuideSectionMarksResponse
        => list_guide_section_marks_for_request;
    /// Attach a page to a pages guide version.
    save_guide_page(bcode_code_review_models::SaveGuidePageRequest)
        -> bcode_code_review_models::SaveGuidePageResponse
        => save_guide_page_for_request;
    /// The pages attached to a guide.
    list_guide_pages(&bcode_code_review_models::ListGuidePagesRequest)
        -> bcode_code_review_models::ListGuidePagesResponse
        => list_guide_pages_for_request;
    /// Summary of a review target with its draft counts.
    review_context(ReviewContextRequest) -> ReviewContextResponse => review_context_for_request;
    /// Draft threads of a review target.
    review_comments(ReviewContextRequest) -> ReviewCommentsResponse
        => review_comments_for_request;
    /// One thread with its selected lines and hunk context.
    review_thread(GetReviewThreadRequest) -> ReviewThreadResponse => review_thread_for_request;
    /// The provider-neutral bundle of a review.
    review_bundle(PublishReviewRequest) -> ReviewBundle => review_bundle_for_request;
    /// [`Self::review_bundle`] with every thread where it was made, for a caller that knows the
    /// review's versions better than the store and places the threads itself (see
    /// [`crate::places::place_bundle`]).
    unplaced_review_bundle(PublishReviewRequest) -> ReviewBundle
        => unplaced_review_bundle_for_request;
    /// Preview publishing a review with a built-in publisher.
    publish_preview(PublishReviewRequest) -> PublishReviewPreviewResponse
        => publish_preview_for_request;
    /// Publish a review with a built-in publisher and record it for its workspace. It writes
    /// where [`submit_bundle`] does.
    publish_submit(PublishReviewRequest) -> PublishReviewResponse => publish_submit_for_request;
}

/// Summarize the files and line counts of a git review target (no stored state is read).
///
/// # Errors
///
/// * [`StoreError::InvalidRequest`] for an invalid repository path.
/// * [`StoreError::Git`] or [`StoreError::Parse`] when the diff cannot be produced or parsed.
pub fn create_review(request: &CreateReviewRequest) -> Result<ReviewSummary, StoreError> {
    create_review_summary(request)
}

/// Read one repository file.
///
/// A symbolic link is followed only to a file inside the repository.
///
/// # Errors
///
/// * [`StoreError::InvalidRequest`] for an invalid repository path, an unconfined path, or
///   content that is not UTF-8.
/// * [`StoreError::Git`] when the path is not inside a git worktree.
/// * [`StoreError::Io`] when the file cannot be read.
///
/// A binary file, or one above 1,000,000 bytes, is not an error: the response has no content and
/// says why it is unavailable.
pub fn repository_file(
    request: &RepositoryFileRequest,
) -> Result<RepositoryFileResponse, StoreError> {
    repository_file_get(request)
}

/// Manifests of the built-in publishers (local markdown, markdown file, JSON file).
#[must_use]
pub fn publishers() -> Vec<ReviewPublisherManifest> {
    builtin_publishers()
}

/// Preview a client-built bundle with a built-in publisher. No publish record is saved.
///
/// # Errors
///
/// * [`StoreError::UnsupportedPublisher`] for an unknown publisher id.
/// * [`StoreError::Json`] when the bundle cannot be encoded.
pub fn preview_bundle(
    request: &bcode_code_review_models::PublishBundleRequest,
) -> Result<PublishReviewPreviewResponse, StoreError> {
    let preview = with_publisher(&request.publisher_id, |publisher| {
        publisher.preview(&request.bundle, &request.options)
    })?;
    Ok(PublishReviewPreviewResponse {
        publisher_id: request.publisher_id.clone(),
        preview,
    })
}

/// Submit a client-built bundle with a built-in publisher. No publish record is saved; the
/// caller records each published bundle with [`ReviewStore::save_publish_record`].
///
/// An `output_path` is the user's choice and used as given, a relative one against the working
/// directory. Only `markdown_file` with a `document` option confines it to the repository, as the
/// default file always is.
///
/// # Errors
///
/// * [`StoreError::UnsupportedPublisher`] for an unknown publisher id.
/// * [`StoreError::InvalidRequest`] when the default file or a `document` export's output path
///   leaves the repository, leads through a symbolic link, or is not a file.
/// * [`StoreError::Io`] or [`StoreError::Json`] when the export cannot be written.
pub fn submit_bundle(
    request: &bcode_code_review_models::PublishBundleRequest,
) -> Result<PublishReviewResponse, StoreError> {
    with_publisher(&request.publisher_id, |publisher| {
        publisher.submit(&request.bundle, &request.options)
    })
}

/// Submit a bundle as [`submit_bundle`] does, but to `file`. An `output_path` in the request's
/// options is not used.
///
/// # Errors
///
/// * [`StoreError::UnsupportedPublisher`] for an unknown publisher id.
/// * [`StoreError::InvalidRequest`] when `file` leaves its directory, leads through a symbolic
///   link, or is not a file.
/// * [`StoreError::Io`] or [`StoreError::Json`] when the export cannot be written.
pub fn submit_bundle_to(
    request: &bcode_code_review_models::PublishBundleRequest,
    file: ConfinedFile,
) -> Result<PublishReviewResponse, StoreError> {
    with_publisher(&request.publisher_id, |publisher| {
        publisher.submit_to(
            &request.bundle,
            &request.options,
            &PublishDestination::Confined(file),
        )
    })
}

/// Errors returned by [`ReviewStore`] operations and the review reads built on the store.
#[derive(Debug, Error)]
pub enum StoreError {
    /// The request was malformed (for example a relative repository path).
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    /// A file to read is outside the repository, or a link leads there.
    #[error("{} leads outside the repository", quoted_path(.0))]
    OutsideRepository(PathBuf),
    /// A git command failed.
    #[error("Git command failed: {0}")]
    Git(String),
    /// A unified diff could not be parsed.
    #[error("failed to parse diff: {0}")]
    Parse(String),
    /// The state database could not be opened.
    #[error("database connection failed: {0}")]
    Connection(#[from] switchy::database_connection::InitTursoError),
    /// Other callers (in this process or others) kept the state database for the whole wait.
    #[error("the review state database stayed in use for {} s; try again", .0.as_secs())]
    Busy(Duration),
    /// A database query failed.
    #[error("database operation failed: {0}")]
    Database(#[from] DatabaseError),
    /// A schema migration failed.
    #[error("database migration failed: {0}")]
    Migration(#[from] switchy::schema::MigrationError),
    /// A stored or requested JSON value could not be encoded or decoded.
    #[error("serialization failed: {0}")]
    Json(#[from] serde_json::Error),
    /// A database row lacks a required column.
    #[error("database row is missing column {0}")]
    MissingColumn(&'static str),
    /// A file or directory operation failed.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// No built-in publisher has the requested id.
    #[error("unsupported review publisher: {0}")]
    UnsupportedPublisher(String),
    /// A write named a saved review that was deleted meanwhile.
    #[error("the saved review {0} was deleted")]
    WorkspaceDeleted(String),
    /// Other writers kept replacing the review's row before this write could.
    #[error("the saved review {0} kept changing; try again")]
    Conflict(String),
    /// A guided-review record changed since it was read (or was created meanwhile); read it
    /// again and retry.
    #[error("{record} changed since it was read{}; read it again", current.map_or_else(String::new, |current| format!(" (now at revision {current})")))]
    RevisionConflict {
        /// What changed.
        record: String,
        /// Its revision now, when it exists.
        current: Option<u64>,
    },
    /// A guided-review document is over a bound, inconsistent, or of a schema version this build
    /// does not read or write.
    #[error("review guide rejected: {0}")]
    Guide(#[from] crate::guide::document::GuideDocumentError),
    /// Where some comments are now could not be read, so their review cannot be published.
    #[error(transparent)]
    PlacesUnknown(#[from] crate::places::PlacesUnknown),
    /// A source whose comments would be published does not resolve.
    #[error(transparent)]
    SourceUnresolved(#[from] crate::places::SourceUnresolved),
    /// A request names a thread its review does not have.
    #[error("the review has no thread {0}")]
    UnknownThread(String),
}

fn review_context_for_request(
    request: ReviewContextRequest,
    config: &CodeReviewConfig,
) -> Result<ReviewContextResponse, StoreError> {
    let summary = create_review_summary(&CreateReviewRequest {
        repo_path: request.repo_path.clone(),
        target: request.target.clone(),
    })?;
    let drafts = list_drafts_for_request(
        &ListDraftsRequest {
            repo_path: request.repo_path,
            target: request.target.clone(),
            scope: None,
        },
        config,
    )?
    .drafts;
    let thread_count = drafts
        .iter()
        .map(|draft| draft.thread_id.clone())
        .collect::<BTreeSet<_>>()
        .len();
    Ok(ReviewContextResponse {
        title: summary.title,
        repo_root: summary.repo_root,
        target: request.target,
        files: summary
            .files
            .iter()
            .map(|file| ReviewFileSummary {
                path: file.display_path().to_string(),
                status: file.status,
                additions: file.additions,
                deletions: file.deletions,
                hunks: file.hunks.len() as u64,
                is_binary: file.is_binary,
            })
            .collect(),
        additions: summary.additions,
        deletions: summary.deletions,
        draft_count: drafts.len() as u64,
        thread_count: thread_count as u64,
    })
}

fn review_comments_for_request(
    request: ReviewContextRequest,
    config: &CodeReviewConfig,
) -> Result<ReviewCommentsResponse, StoreError> {
    let drafts = list_drafts_for_request(
        &ListDraftsRequest {
            repo_path: request.repo_path,
            target: request.target,
            scope: None,
        },
        config,
    )?
    .drafts;
    Ok(ReviewCommentsResponse {
        threads: threads_from_drafts(drafts),
    })
}

fn review_thread_for_request(
    request: GetReviewThreadRequest,
    config: &CodeReviewConfig,
) -> Result<ReviewThreadResponse, StoreError> {
    let summary = create_review_summary(&CreateReviewRequest {
        repo_path: request.repo_path.clone(),
        target: request.target.clone(),
    })?;
    let drafts = list_drafts_for_request(
        &ListDraftsRequest {
            repo_path: request.repo_path,
            target: request.target,
            scope: None,
        },
        config,
    )?
    .drafts;
    let thread = threads_from_drafts(drafts).into_iter().find(|thread| {
        request
            .thread_id
            .as_ref()
            .is_some_and(|thread_id| thread.thread_id == *thread_id)
            || request
                .anchor
                .as_ref()
                .is_some_and(|anchor| anchors_match(&thread.anchor, anchor))
    });
    let (selected_lines, hunk_context) = thread.as_ref().map_or_else(
        || (Vec::new(), Vec::new()),
        |thread| {
            let (_, selected_lines, hunk_context) =
                diff_context_for_anchor(&summary, &thread.anchor);
            (selected_lines, hunk_context)
        },
    );
    Ok(ReviewThreadResponse {
        thread,
        selected_lines,
        hunk_context,
    })
}

fn review_diff_for_request(
    request: GetReviewDiffRequest,
) -> Result<ReviewDiffResponse, StoreError> {
    let summary = create_review_summary(&CreateReviewRequest {
        repo_path: request.repo_path,
        target: request.target,
    })?;
    let files = summary
        .files
        .iter()
        .filter(|file| {
            request
                .file_path
                .as_ref()
                .is_none_or(|path| file.display_path() == path)
        })
        .map(|file| ReviewFileDiff {
            path: file.display_path().to_string(),
            status: file.status,
            lines: rendered_diff_lines(file),
        })
        .collect();
    Ok(ReviewDiffResponse { files })
}

fn review_bundle_for_request(
    request: PublishReviewRequest,
    config: &CodeReviewConfig,
) -> Result<ReviewBundle, StoreError> {
    let (repo_path, workspace) = (request.repo_path.clone(), request.workspace.clone());
    let target = workspace.is_none().then(|| request.target.clone());
    let head = || {
        target.as_ref().map_or(Ok(None), |target| {
            target_head(&resolve_repo_root(Path::new(&repo_path))?, target)
        })
    };
    let before = head()?;
    let mut bundle = unplaced_review_bundle_for_request(request, config)?;
    place_threads(&repo_path, workspace, &mut bundle)?;
    // When the branch moved meanwhile, nobody knows which commit the lines were read from.
    let after = head()?;
    bundle.head_oid = before.filter(|before| after.as_ref() == Some(before));
    Ok(bundle)
}

fn unplaced_review_bundle_for_request(
    request: PublishReviewRequest,
    config: &CodeReviewConfig,
) -> Result<ReviewBundle, StoreError> {
    let workspace = request.workspace.clone();
    let (summary, surfaces) = if let Some(workspace) = workspace.clone() {
        let materialization =
            materialize_review_workspace(std::path::Path::new(&request.repo_path), workspace)?;
        (
            review_summary_from_materialization(&materialization),
            materialization.surfaces,
        )
    } else {
        (
            create_review_summary(&CreateReviewRequest {
                repo_path: request.repo_path.clone(),
                target: request.target.clone(),
            })?,
            Vec::new(),
        )
    };
    let review_key = workspace.as_ref().map_or_else(
        || review_key(std::path::Path::new(&summary.repo_root), &request.target),
        |workspace| Ok(workspace_review_key(workspace)),
    )?;
    let scope = workspace.as_ref().map(|workspace| ReviewScope::Workspace {
        workspace_id: crate::scope::annotation_workspace_id(workspace),
        target: request.target.clone(),
    });
    let excluded_thread_anchors = request.excluded_thread_anchors;
    let threads = threads_from_drafts(
        list_drafts_for_request(
            &ListDraftsRequest {
                repo_path: request.repo_path.clone(),
                target: request.target.clone(),
                scope,
            },
            config,
        )?
        .drafts,
    )
    .into_iter()
    .filter(|thread| !excluded_thread_anchors.contains(&thread.anchor))
    .map(|thread| {
        let (mut selected_lines, selected_diff_lines, hunk_context) =
            context_for_anchor(&summary, &thread.anchor);
        hydrate_bundle_line_anchor_metadata(&mut selected_lines, &thread.anchor);
        ReviewBundleThread {
            summary_only: false,
            outdated: false,
            thread_id: thread.thread_id,
            anchor: thread.anchor,
            comments: thread.comments,
            session_id: thread.session_id,
            resolved_at_ms: thread.resolved_at_ms,
            selected_lines,
            selected_diff_lines,
            hunk_context,
        }
    })
    .collect();
    Ok(ReviewBundle {
        pull_request: None,
        review_id: review_key,
        title: summary.title,
        repo_root: summary.repo_root,
        target: request.target,
        surfaces,
        files: summary
            .files
            .iter()
            .map(|file| ReviewFileSummary {
                path: file.display_path().to_string(),
                status: file.status,
                additions: file.additions,
                deletions: file.deletions,
                hunks: file.hunks.len() as u64,
                is_binary: file.is_binary,
            })
            .collect(),
        threads,
        generated_at_ms: now_ms(),
        head_oid: None,
    })
}

/// Put `bundle`'s threads where their code is now (see [`crate::places::place_bundle`]).
///
/// Threads of a pull request source stay as they were made, since its provider is not asked. A
/// source that Git alone resolves and that fails to is an error while it has unresolved threads.
fn place_threads(
    repo_path: &str,
    workspace: Option<ReviewWorkspace>,
    bundle: &mut ReviewBundle,
) -> Result<(), StoreError> {
    if bundle.threads.is_empty() {
        return Ok(());
    }
    // Without a workspace, every comment is on the one target.
    let one_target = workspace.is_none();
    let (sources, presentation) = workspace.map_or_else(
        || {
            let source = ReviewSource {
                id: "target".to_owned(),
                label: String::new(),
                kind: source_kind_of_target(&bundle.target),
                included: true,
            };
            (vec![source], None)
        },
        |workspace| (workspace.sources, workspace.presentation),
    );
    let data = crate::data::ReviewData::default();
    let (commits, others): (Vec<ReviewSource>, Vec<ReviewSource>) = sources
        .iter()
        .filter(|source| source.included)
        .cloned()
        .partition(crate::session::may_be_commit_series);
    let mut resolved = data
        .resolve_sources(&bcode_code_review_models::ResolveReviewSourcesRequest {
            repo_path: repo_path.to_owned(),
            sources: others,
            provider_resolutions: Vec::new(),
            browse: bcode_code_review_models::BrowseOptions::default(),
        })
        .map_err(|error| StoreError::Git(error.to_string()))?
        .sources;
    let mut series = BTreeMap::new();
    for source in &commits {
        let saved = presentation
            .as_ref()
            .and_then(|presentation| presentation.series_views.get(&source.id));
        let Ok(commits) = crate::session::resolve_commit_series(
            &data,
            std::path::Path::new(repo_path),
            source,
            saved,
        ) else {
            continue;
        };
        resolved.extend(commits.all());
        if let Some(state) = commits.state {
            series.insert(source.id.clone(), state);
        }
    }
    crate::places::check_sources(&sources, &resolved, bundle)?;
    let groups_of = |anchor: &DraftAnchor| {
        if one_target {
            (0..resolved.len()).collect()
        } else {
            crate::placement::groups_of(anchor, &resolved, &series)
        }
    };
    Ok(crate::places::place_bundle(
        &data, repo_path, &resolved, groups_of, bundle,
    )?)
}

/// The commit whose lines a diff of `target` shows on its new side; `None` when it shows
/// uncommitted content.
fn target_head(repo_root: &Path, target: &ReviewTarget) -> Result<Option<String>, StoreError> {
    let head = match target {
        ReviewTarget::LastCommit => "HEAD",
        ReviewTarget::CommitRange { head, .. } => head,
        ReviewTarget::BranchCompare { head_branch, .. } => head_branch,
        ReviewTarget::WorkingTreeUnstaged
        | ReviewTarget::IndexStaged
        | ReviewTarget::WorkingTreeAndIndex
        | ReviewTarget::Repository => return Ok(None),
    };
    git_output(
        repo_root,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{head}^{{commit}}"),
        ],
    )
    .map(|oid| Some(oid.trim().to_owned()))
}

fn review_summary_from_materialization(
    materialization: &WorkspaceMaterialization,
) -> ReviewSummary {
    ReviewSummary {
        title: materialization.workspace.title.clone(),
        repo_root: materialization.workspace.repo_root.clone(),
        files: materialization
            .surfaces
            .iter()
            .filter_map(|surface| surface.file.clone())
            .collect(),
        additions: materialization.additions,
        deletions: materialization.deletions,
    }
}

trait ReviewPublisher {
    fn manifest(&self) -> ReviewPublisherManifest;

    fn preview(
        &self,
        bundle: &ReviewBundle,
        options: &serde_json::Value,
    ) -> Result<String, StoreError>;

    /// Extension of the files it writes.
    fn extension(&self) -> &'static str {
        "md"
    }

    /// Write what [`Self::preview`] shows to the file `options` name.
    fn submit(
        &self,
        bundle: &ReviewBundle,
        options: &serde_json::Value,
    ) -> Result<PublishReviewResponse, StoreError> {
        self.submit_to(
            bundle,
            options,
            &publish_destination(bundle, options, self.extension()),
        )
    }

    /// Write what [`Self::preview`] shows to `destination`.
    fn submit_to(
        &self,
        bundle: &ReviewBundle,
        options: &serde_json::Value,
        destination: &PublishDestination,
    ) -> Result<PublishReviewResponse, StoreError> {
        let path = destination.write(&self.preview(bundle, options)?)?;
        Ok(PublishReviewResponse {
            publisher_id: self.manifest().id,
            submitted: true,
            output: Some(path.display().to_string()),
            message: format!("wrote review export to {}", display_from_current_dir(&path)),
        })
    }
}

struct LocalMarkdownPublisher;

impl ReviewPublisher for LocalMarkdownPublisher {
    fn manifest(&self) -> ReviewPublisherManifest {
        ReviewPublisherManifest {
            pull_request_provider: None,
            id: "local_markdown".to_string(),
            label: "Local review markdown".to_string(),
            description: "Write a local-first Markdown review notebook export".to_string(),
            capabilities: file_publisher_capabilities(),
            options_schema: file_publisher_options_schema(),
            route: None,
        }
    }

    fn preview(
        &self,
        bundle: &ReviewBundle,
        _options: &serde_json::Value,
    ) -> Result<String, StoreError> {
        Ok(publish_local_markdown(bundle))
    }
}

struct MarkdownFilePublisher;

impl ReviewPublisher for MarkdownFilePublisher {
    fn manifest(&self) -> ReviewPublisherManifest {
        ReviewPublisherManifest {
            pull_request_provider: None,
            id: "markdown_file".to_string(),
            label: "Markdown file".to_string(),
            description: "Write a local Markdown review export".to_string(),
            capabilities: file_publisher_capabilities(),
            options_schema: file_publisher_options_schema(),
            route: None,
        }
    }

    fn preview(
        &self,
        bundle: &ReviewBundle,
        options: &serde_json::Value,
    ) -> Result<String, StoreError> {
        Ok(markdown_document(options).map_or_else(|| publish_markdown(bundle), str::to_owned))
    }
}

/// A ready-made markdown document to write instead of the review report (a guide export),
/// from the publisher's `document` option.
fn markdown_document(options: &serde_json::Value) -> Option<&str> {
    options.get("document").and_then(serde_json::Value::as_str)
}

/// A file a publish writes: `path`, relative to the directory `root`, which it must not leave.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfinedFile {
    /// Directory the file stays in.
    pub root: PathBuf,
    /// Path of the file relative to `root`.
    pub path: PathBuf,
}

impl ConfinedFile {
    /// The file's path without `.` components and repeated separators. Links are not resolved.
    #[must_use]
    pub fn full_path(&self) -> PathBuf {
        self.root.join(&self.path).components().collect()
    }

    /// Write `contents` and return the path written: under the resolved root, `path` leads through
    /// directories, made when missing, to a regular file or nothing.
    ///
    /// Each name is looked up in the directory opened before it and never followed as a link, so
    /// a link that replaces a directory during the write is refused too. New files and
    /// directories are the user's alone on Unix.
    fn write(&self, contents: &str) -> Result<PathBuf, StoreError> {
        let refuse = |reason: &str| {
            StoreError::InvalidRequest(format!("{} {reason}", quoted_path(&self.path)))
        };
        let names = relative_names(&self.path).unwrap_or_default();
        let Some((name, parents)) = names.split_last() else {
            return Err(refuse(
                "is outside the repository or working directory it belongs to; give a path inside it",
            ));
        };
        let root = self.root.canonicalize()?;
        let mut directory = Dir::open_following_links(&root)?;
        for parent in parents {
            match entry_kind(&directory, parent)? {
                Some(EntryKind::Directory) => {}
                None => {
                    if let Err(error) = directory.create_dir(parent)
                        && error.kind() != io::ErrorKind::AlreadyExists
                    {
                        return Err(error.into());
                    }
                }
                Some(EntryKind::Symlink) => {
                    return Err(refuse(
                        "leads through a symbolic link; give the path it leads to",
                    ));
                }
                Some(_) => return Err(refuse("leads through something that is not a directory")),
            }
            directory = directory.open_dir(parent)?;
        }
        match entry_kind(&directory, name)? {
            None | Some(EntryKind::File) => {}
            Some(EntryKind::Symlink) => {
                return Err(refuse("is a symbolic link; give a path to a regular file"));
            }
            Some(_) => return Err(refuse("is not a file")),
        }
        directory
            .open_file(
                name,
                OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .creation(Creation::IfMissing),
            )?
            .write_all(contents.as_bytes())?;
        Ok(names.iter().fold(root, |path, name| path.join(name)))
    }
}

/// `path` for a message: quoted, with control characters escaped.
fn quoted_path(path: &Path) -> String {
    format!("{:?}", path.display().to_string())
}

/// The names `path` consists of, or `None` unless it is relative and without `..`.
fn relative_names(path: &Path) -> Option<Vec<&OsStr>> {
    use std::path::Component;
    path.components()
        .filter(|component| !matches!(component, Component::CurDir))
        .map(|component| match component {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect()
}

/// What `name` in `directory` is, not following a link; `None` when there is nothing.
fn entry_kind(directory: &Dir, name: &OsStr) -> Result<Option<EntryKind>, StoreError> {
    match directory.metadata_at(name) {
        Ok(metadata) => Ok(Some(metadata.kind())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Where a publish writes.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PublishDestination {
    /// A path the user chose, used as given.
    Chosen(PathBuf),
    /// A file that must stay in its directory.
    Confined(ConfinedFile),
}

impl PublishDestination {
    /// Write `contents` and return the path written.
    fn write(&self, contents: &str) -> Result<PathBuf, StoreError> {
        let path = match self {
            Self::Chosen(path) => path.clone(),
            Self::Confined(file) => return file.write(contents),
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, contents)?;
        Ok(path)
    }
}

/// Where `options` send a publish of `bundle`: to the `output_path` the user chose, as given. A
/// ready-made `document` stays in the repository, and so does the default file.
fn publish_destination(
    bundle: &ReviewBundle,
    options: &serde_json::Value,
    extension: &str,
) -> PublishDestination {
    let output_path = options
        .get("output_path")
        .and_then(serde_json::Value::as_str)
        .filter(|path| !path.trim().is_empty());
    let root = PathBuf::from(&bundle.repo_root);
    PublishDestination::Confined(match (output_path, markdown_document(options)) {
        (Some(path), None) => return PublishDestination::Chosen(PathBuf::from(path)),
        (Some(path), Some(_)) => ConfinedFile {
            root,
            path: PathBuf::from(path.trim()),
        },
        (None, _) => default_file(root, &bundle.review_id, extension),
    })
}

/// `.bcode/reviews/<review>.<extension>` in the repository at `root`.
fn default_file(root: PathBuf, review_id: &str, extension: &str) -> ConfinedFile {
    ConfinedFile {
        root,
        path: PathBuf::from(".bcode")
            .join("reviews")
            .join(format!("{}.{extension}", safe_review_id(review_id))),
    }
}

/// The file publishing `workspace` with a built-in publisher writes when no path is chosen.
///
/// # Errors
///
/// * [`StoreError::UnsupportedPublisher`] for an unknown publisher id.
pub fn default_publish_file(
    workspace: &ReviewWorkspace,
    publisher_id: &str,
) -> Result<ConfinedFile, StoreError> {
    with_publisher(publisher_id, |publisher| {
        Ok(default_file(
            PathBuf::from(&workspace.repo_root),
            &workspace_review_key(workspace),
            publisher.extension(),
        ))
    })
}

struct JsonFilePublisher;

impl ReviewPublisher for JsonFilePublisher {
    fn extension(&self) -> &'static str {
        "json"
    }

    fn manifest(&self) -> ReviewPublisherManifest {
        ReviewPublisherManifest {
            pull_request_provider: None,
            id: "json_file".to_string(),
            label: "JSON file".to_string(),
            description: "Write a local JSON review bundle".to_string(),
            capabilities: file_publisher_capabilities(),
            options_schema: file_publisher_options_schema(),
            route: None,
        }
    }

    fn preview(
        &self,
        bundle: &ReviewBundle,
        _options: &serde_json::Value,
    ) -> Result<String, StoreError> {
        serde_json::to_string_pretty(bundle).map_err(StoreError::Json)
    }
}

fn builtin_review_publishers() -> Vec<Box<dyn ReviewPublisher>> {
    vec![
        Box::new(LocalMarkdownPublisher),
        Box::new(MarkdownFilePublisher),
        Box::new(JsonFilePublisher),
    ]
}

fn builtin_publishers() -> Vec<ReviewPublisherManifest> {
    builtin_review_publishers()
        .into_iter()
        .map(|publisher| publisher.manifest())
        .collect()
}

const fn file_publisher_capabilities() -> ReviewPublisherCapabilities {
    ReviewPublisherCapabilities {
        preview: true,
        submit: true,
        update_existing: true,
        supports_threads: true,
        supports_ranges: true,
        supports_inline_comments: true,
        supports_summary_comment: true,
    }
}

fn file_publisher_options_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "output_path": { "type": "string", "description": "Optional output path" }
        }
    })
}

fn publish_preview_for_request(
    request: PublishReviewRequest,
    config: &CodeReviewConfig,
) -> Result<PublishReviewPreviewResponse, StoreError> {
    let publisher_id = request.publisher_id.clone();
    let options = request.options.clone();
    let bundle = review_bundle_for_request(request, config)?;
    let preview = with_publisher(&publisher_id, |publisher| {
        publisher.preview(&bundle, &options)
    })?;
    Ok(PublishReviewPreviewResponse {
        publisher_id,
        preview,
    })
}

fn list_external_imports_for_request(
    request: &ListExternalReviewImportsRequest,
    config: &CodeReviewConfig,
) -> Result<ListExternalReviewImportsResponse, StoreError> {
    let repo_root = resolve_repo_root(std::path::Path::new(&request.repo_path))?;
    let workspace_id = request.workspace_id.clone();
    let records = with_database(&repo_root, config, move |database| {
        Box::pin(async move {
            CodeReviewDb::new(database)
                .list_external_imports(&workspace_id)
                .await
        })
    })?;
    Ok(ListExternalReviewImportsResponse { records })
}

fn save_external_import_for_request(
    request: SaveExternalReviewImportRequest,
    config: &CodeReviewConfig,
) -> Result<SaveExternalReviewImportResponse, StoreError> {
    let repo_root = resolve_repo_root(std::path::Path::new(&request.repo_path))?;
    let workspace_id = request.workspace_id;
    let importer_id = request.import.importer_id;
    let record = ExternalReviewImportRecord {
        workspace_id,
        importer_id,
        threads: request.import.threads,
        warnings: request.import.warnings,
        updated_at_ms: now_ms(),
    };
    let record_to_save = record.clone();
    with_database(&repo_root, config, move |database| {
        Box::pin(async move {
            CodeReviewDb::new(database)
                .save_external_import(&record_to_save)
                .await
        })
    })?;
    Ok(SaveExternalReviewImportResponse { record })
}

fn list_publish_records_for_request(
    request: &ListPublishRecordsRequest,
    config: &CodeReviewConfig,
) -> Result<ListPublishRecordsResponse, StoreError> {
    let repo_root = resolve_repo_root(std::path::Path::new(&request.repo_path))?;
    let workspace_id = request.workspace_id.clone();
    let records = with_database(&repo_root, config, move |database| {
        Box::pin(async move {
            CodeReviewDb::new(database)
                .list_publish_records(&workspace_id)
                .await
        })
    })?;
    Ok(ListPublishRecordsResponse { records })
}

fn publish_submit_for_request(
    request: PublishReviewRequest,
    config: &CodeReviewConfig,
) -> Result<PublishReviewResponse, StoreError> {
    let publisher_id = request.publisher_id.clone();
    let options = request.options.clone();
    let bundle = review_bundle_for_request(request.clone(), config)?;
    let response = with_publisher(&publisher_id, |publisher| {
        publisher.submit(&bundle, &options)
    })?;
    if let Some(workspace) = request.workspace {
        let (published_thread_ids, published_thread_anchors) = published_threads(&bundle);
        let record = ReviewPublishRecord {
            id: publish_record_id(&workspace.id, &publisher_id, response.submitted),
            workspace_id: Some(workspace.id.clone()),
            review_id: bundle.review_id,
            publisher_id: response.publisher_id.clone(),
            submitted: response.submitted,
            published_thread_anchors,
            published_thread_ids,
            output: response.output.clone(),
            message: response.message.clone(),
            created_at_ms: now_ms(),
        };
        with_database(
            std::path::Path::new(&workspace.repo_root),
            config,
            move |database| {
                Box::pin(async move {
                    CodeReviewDb::new(database)
                        .save_publish_record(&record)
                        .await
                })
            },
        )?;
    }
    Ok(response)
}

/// The ids and stored anchors of `bundle`'s threads, as a publish record of an export keeps them.
pub(crate) fn published_threads(bundle: &ReviewBundle) -> (Vec<String>, Vec<DraftAnchor>) {
    bundle
        .threads
        .iter()
        .filter_map(|thread| {
            let first = thread.comments.first()?;
            Some((thread.thread_id.clone(), first.anchor.clone()))
        })
        .unzip()
}

fn save_publish_record_for_request(
    request: SavePublishRecordRequest,
    config: &CodeReviewConfig,
) -> Result<SavePublishRecordResponse, StoreError> {
    let record = ReviewPublishRecord {
        id: publish_record_id(
            &request.workspace.id,
            &request.publisher_id,
            request.submitted,
        ),
        workspace_id: Some(request.workspace.id.clone()),
        review_id: request.review_id,
        publisher_id: request.publisher_id,
        submitted: request.submitted,
        published_thread_anchors: request.published_thread_anchors,
        published_thread_ids: request.published_thread_ids,
        output: request.output,
        message: request.message,
        created_at_ms: now_ms(),
    };
    let record_to_save = record.clone();
    with_database(
        std::path::Path::new(&request.workspace.repo_root),
        config,
        move |database| {
            Box::pin(async move {
                CodeReviewDb::new(database)
                    .save_publish_record(&record_to_save)
                    .await
            })
        },
    )?;
    Ok(SavePublishRecordResponse { record })
}

fn publish_record_id(workspace_id: &str, publisher_id: &str, submitted: bool) -> String {
    let status = if submitted { "submitted" } else { "skipped" };
    format!(
        "publish-{workspace_id}-{publisher_id}-{status}-{}",
        unique_id_part(now_ms())
    )
}

/// The end of a stored record's id: the time `now_ms`, then the process and a count within it, so
/// that records made in the same millisecond, here or in another process, get their own ids.
pub(crate) fn unique_id_part(now_ms: u64) -> String {
    static MADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let count = MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{now_ms}-{}-{count}", std::process::id())
}

fn with_publisher<T>(
    publisher_id: &str,
    operation: impl FnOnce(&dyn ReviewPublisher) -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    for publisher in builtin_review_publishers() {
        if publisher.manifest().id == publisher_id {
            return operation(publisher.as_ref());
        }
    }
    Err(StoreError::UnsupportedPublisher(publisher_id.to_string()))
}

fn publish_local_markdown(bundle: &ReviewBundle) -> String {
    let mut output = String::new();
    let _ = write!(output, "# Local review: {}\n\n", bundle.title);
    let _ = writeln!(output, "* Review id: `{}`", bundle.review_id);
    let _ = writeln!(
        output,
        "* Repository: `{}`",
        display_from_current_dir(&bundle.repo_root)
    );
    let _ = writeln!(output, "* Generated: `{}`", bundle.generated_at_ms);
    let _ = writeln!(output, "* Files: `{}`", bundle.files.len());
    let open_threads = bundle
        .threads
        .iter()
        .filter(|thread| thread.resolved_at_ms.is_none())
        .count();
    let resolved_threads = bundle.threads.len().saturating_sub(open_threads);
    let comment_count = bundle
        .threads
        .iter()
        .map(|thread| thread.comments.len())
        .sum::<usize>();
    let _ = writeln!(output, "* Open threads: `{open_threads}`");
    let _ = writeln!(output, "* Resolved threads: `{resolved_threads}`");
    let _ = write!(output, "* Local comments: `{comment_count}`\n\n");

    if !bundle.files.is_empty() {
        output.push_str("## Files\n\n");
        for file in &bundle.files {
            let _ = writeln!(
                output,
                "* `{}` {:?} +{} -{}",
                file.path, file.status, file.additions, file.deletions
            );
        }
        output.push('\n');
    }

    if bundle.threads.is_empty() {
        output.push_str("## Local review threads\n\nNo local review threads.\n");
        return output;
    }

    let review_threads = bundle
        .threads
        .iter()
        .filter(|thread| thread.anchor.kind == ReviewAnchorKind::Review)
        .collect::<Vec<_>>();
    if !review_threads.is_empty() {
        output.push_str("## Review-level threads\n\n");
        for thread in review_threads {
            push_local_markdown_thread(&mut output, thread);
        }
    }

    let file_threads = bundle
        .threads
        .iter()
        .filter(|thread| thread.anchor.kind != ReviewAnchorKind::Review)
        .collect::<Vec<_>>();
    if file_threads.is_empty() {
        return output;
    }

    output.push_str("## File threads\n\n");
    for thread in file_threads {
        push_local_markdown_thread(&mut output, thread);
    }
    output
}

/// What the Markdown exports say of a thread whose lines changed; its context is the old text.
const OUTDATED_NOTE: &str =
    "* Outdated: the commented lines changed or were not found; they are shown as they were\n";

fn push_local_markdown_thread(output: &mut String, thread: &ReviewBundleThread) {
    let status = if thread.resolved_at_ms.is_some() {
        "resolved"
    } else {
        "open"
    };
    let heading = if thread.anchor.kind == ReviewAnchorKind::Review {
        "Review".to_string()
    } else {
        format!(
            "`{}` {}",
            thread.anchor.file_path,
            anchor_label(&thread.anchor)
        )
    };
    let _ = write!(output, "### {heading} ({status})\n\n");
    let _ = writeln!(output, "* Thread id: `{}`", thread.thread_id);
    if let Some(session_id) = &thread.session_id {
        let _ = writeln!(output, "* Bcode session: `{session_id}`");
    }
    if let Some(resolved_at_ms) = thread.resolved_at_ms {
        let _ = writeln!(output, "* Resolved at: `{resolved_at_ms}`");
    }
    if thread.outdated {
        output.push_str(OUTDATED_NOTE);
    }
    output.push('\n');
    for comment in &thread.comments {
        let _ = writeln!(output, "#### Comment `{}`\n", comment.comment_id);
        output.push_str(&comment.body);
        output.push_str("\n\n");
    }
    if !thread.selected_diff_lines.is_empty() {
        output.push_str("Context:\n\n```diff\n");
        output.push_str(&thread.selected_diff_lines.join("\n"));
        output.push_str("\n```\n\n");
    }
}

fn publish_markdown(bundle: &ReviewBundle) -> String {
    let mut output = String::new();
    let _ = write!(output, "# {}\n\n", bundle.title);
    let _ = writeln!(output, "* Review id: `{}`", bundle.review_id);
    let _ = writeln!(
        output,
        "* Repository: `{}`",
        display_from_current_dir(&bundle.repo_root)
    );
    let _ = writeln!(output, "* Generated: `{}`", bundle.generated_at_ms);
    if !bundle.surfaces.is_empty() {
        let _ = writeln!(output, "* Surfaces: `{}`", bundle.surfaces.len());
    }
    let _ = write!(output, "* Threads: `{}`\n\n", bundle.threads.len());
    if !bundle.surfaces.is_empty() {
        output.push_str("## Review surfaces\n\n");
        for surface in &bundle.surfaces {
            let _ = writeln!(
                output,
                "* `{}` `{}` from source `{}`",
                surface_kind_label(surface.kind),
                surface.path,
                surface.source_id
            );
        }
        output.push('\n');
    }
    for thread in &bundle.threads {
        let _ = write!(
            output,
            "## {} @ {}\n\n",
            thread.anchor.file_path,
            anchor_label(&thread.anchor)
        );
        if let Some(surface_id) = &thread.anchor.surface_id {
            let _ = writeln!(output, "* Surface: `{surface_id}`");
        }
        if let Some(source_id) = &thread.anchor.source_id {
            let _ = writeln!(output, "* Source: `{source_id}`");
        }
        if thread.anchor.is_file_anchor {
            output.push_str("* Anchor kind: `file`\n");
        }
        if thread.outdated {
            output.push_str(OUTDATED_NOTE);
        }
        if let Some(session_id) = &thread.session_id {
            let _ = write!(output, "* Bcode session: `{session_id}`\n\n");
        }
        for comment in &thread.comments {
            let _ = write!(
                output,
                "### Comment `{}`\n\n{}\n\n",
                comment.comment_id, comment.body
            );
        }
        if !thread.selected_diff_lines.is_empty() {
            output.push_str("Selected diff lines:\n\n```diff\n");
            output.push_str(&thread.selected_diff_lines.join("\n"));
            output.push_str("\n```\n\n");
        }
    }
    output
}

const fn surface_kind_label(kind: ReviewSurfaceKind) -> &'static str {
    match kind {
        ReviewSurfaceKind::Diff => "diff",
        ReviewSurfaceKind::File => "file",
    }
}

fn anchor_label(anchor: &DraftAnchor) -> String {
    match anchor.kind {
        ReviewAnchorKind::Review => "review".to_string(),
        ReviewAnchorKind::File => "file".to_string(),
        ReviewAnchorKind::Range => {
            let start = anchor.start_diff_row.unwrap_or(anchor.diff_row);
            let end = anchor.end_diff_row.unwrap_or(anchor.diff_row);
            if start == end {
                format!("row {start}")
            } else {
                format!("rows {start}-{end}")
            }
        }
    }
}

fn safe_review_id(review_id: &str) -> String {
    review_id
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect()
}

fn list_review_workspaces_for_request(
    request: &ListReviewWorkspacesRequest,
    config: &CodeReviewConfig,
) -> Result<ListReviewWorkspacesResponse, StoreError> {
    let repo_root = resolve_repo_root(std::path::Path::new(&request.repo_path))?;
    let include_archived = request.include_archived;
    let db_repo_root = repo_root.clone();
    let workspaces = with_database(&repo_root, config, move |database| {
        Box::pin(async move {
            CodeReviewDb::new(database)
                .list_workspaces(&db_repo_root, include_archived)
                .await
        })
    })?;
    let items = with_database(&repo_root, config, move |database| {
        Box::pin(async move {
            let db = CodeReviewDb::new(database);
            let mut items = Vec::new();
            for mut workspace in workspaces {
                let review_key = workspace_review_key(&workspace);
                let mut counts = db.draft_counts(&review_key).await?;
                if let Some(legacy_review_key) = workspace_legacy_review_key(&workspace)? {
                    let legacy = db.draft_counts(&legacy_review_key).await?;
                    if counts.1 == 0 && legacy.1 > 0 {
                        counts = legacy;
                    }
                }
                let (thread_count, draft_count, drafts_updated) = counts;
                // A review is updated when its comments change, not only its own record.
                workspace.updated_at_ms = workspace.updated_at_ms.max(drafts_updated);
                let last_publish = db.last_publish_record(Some(&workspace.id)).await?;
                items.push(ReviewWorkspaceListItem {
                    workspace,
                    thread_count: thread_count as u64,
                    draft_count: draft_count as u64,
                    last_publish,
                });
            }
            items.sort_by_key(|item| std::cmp::Reverse(item.workspace.updated_at_ms));
            Ok(items)
        })
    })?;
    let workspaces = items.iter().map(|item| item.workspace.clone()).collect();
    Ok(ListReviewWorkspacesResponse { workspaces, items })
}

fn create_review_workspace_for_request(
    request: CreateReviewWorkspaceRequest,
    config: &CodeReviewConfig,
) -> Result<CreateReviewWorkspaceResponse, StoreError> {
    let repo_root = resolve_repo_root(std::path::Path::new(&request.repo_path))?;
    let now = now_ms();
    let title = request
        .title
        .unwrap_or_else(|| "Untitled review".to_string());
    let id = workspace_id(&repo_root, &title, now);
    let workspace = ReviewWorkspace {
        id,
        title,
        repo_root: repo_root.display().to_string(),
        sources: request.sources,
        created_at_ms: Some(now),
        updated_at_ms: Some(now),
        viewed_files: Vec::new(),
        archived_at_ms: None,
        group_viewed_marks: BTreeMap::new(),
        viewed_marks: Vec::new(),
        viewed_threads: Vec::new(),
        reviewed_revisions: std::collections::BTreeMap::new(),
        presentation: request.presentation,
        stack_snapshots: Vec::new(),
    };
    let saved = workspace.clone();
    with_database(&repo_root, config, move |database| {
        Box::pin(async move { CodeReviewDb::new(database).save_workspace(&saved).await })
    })?;
    Ok(CreateReviewWorkspaceResponse { workspace })
}

fn get_review_workspace_for_request(
    request: GetReviewWorkspaceRequest,
    config: &CodeReviewConfig,
) -> Result<GetReviewWorkspaceResponse, StoreError> {
    let repo_root = resolve_repo_root(std::path::Path::new(&request.repo_path))?;
    let workspace_id = request.workspace_id;
    let workspace = with_database(&repo_root, config, move |database| {
        Box::pin(async move {
            CodeReviewDb::new(database)
                .get_workspace(&workspace_id)
                .await
        })
    })?;
    Ok(GetReviewWorkspaceResponse { workspace })
}

fn update_review_workspace_for_request(
    request: UpdateReviewWorkspaceRequest,
    config: &CodeReviewConfig,
) -> Result<UpdateReviewWorkspaceResponse, StoreError> {
    let repo_root = resolve_repo_root(std::path::Path::new(&request.repo_path))?;
    let mut workspace = request.workspace;
    workspace.repo_root = repo_root.display().to_string();
    let base = request.base;
    let saved = with_database(&repo_root, config, move |database| {
        Box::pin(async move {
            let db = CodeReviewDb::new(database);
            if let Some(base) = base {
                return db.merge_workspace(&base, &workspace).await;
            }
            // Presentation state (scroll position, panels) records how the review was last
            // looked at; only changes to the review itself make it updated.
            let stored = db.get_workspace(&workspace.id).await?;
            workspace.updated_at_ms = match stored {
                Some(stored) if same_review(&stored, &workspace) => stored.updated_at_ms,
                _ => Some(now_ms()),
            };
            db.save_workspace(&workspace).await?;
            Ok(workspace)
        })
    })?;
    Ok(UpdateReviewWorkspaceResponse { workspace: saved })
}

/// Whether `a` and `b` are the same review apart from timestamps and presentation state.
fn same_review(a: &ReviewWorkspace, b: &ReviewWorkspace) -> bool {
    a.title == b.title
        && a.sources == b.sources
        && a.viewed_files == b.viewed_files
        && a.group_viewed_marks == b.group_viewed_marks
        && a.viewed_marks == b.viewed_marks
        && a.reviewed_revisions == b.reviewed_revisions
        && a.archived_at_ms == b.archived_at_ms
}

fn archive_review_workspace_for_request(
    request: ArchiveReviewWorkspaceRequest,
    config: &CodeReviewConfig,
) -> Result<ArchiveReviewWorkspaceResponse, StoreError> {
    let repo_root = resolve_repo_root(std::path::Path::new(&request.repo_path))?;
    let workspace_id = request.workspace_id;
    let archived = with_database(&repo_root, config, move |database| {
        Box::pin(async move {
            CodeReviewDb::new(database)
                .archive_workspace(&workspace_id, now_ms())
                .await
        })
    })?;
    Ok(ArchiveReviewWorkspaceResponse { archived })
}

impl ReviewStore {
    /// Delete the saved review `workspace_id` of the repository at `repo_path`. Returns whether
    /// it existed. Its comments and AI answers stay in the store, unreachable.
    ///
    /// # Errors
    ///
    /// * See [`ReviewStore`].
    pub fn delete_workspace(
        &self,
        repo_path: &Path,
        workspace_id: &str,
    ) -> Result<bool, StoreError> {
        let repo_root = resolve_repo_root(repo_path)?;
        let workspace_id = workspace_id.to_owned();
        with_database(&repo_root, &self.config, move |database| {
            Box::pin(async move {
                CodeReviewDb::new(database)
                    .delete_workspace(&workspace_id)
                    .await
            })
        })
    }
}

/// A workspace's included sources materialized into reviewable surfaces (for review bundles).
#[derive(Debug)]
struct WorkspaceMaterialization {
    /// Source workspace.
    workspace: ReviewWorkspace,
    /// Reviewable surfaces produced from included sources.
    surfaces: Vec<ReviewSurface>,
    /// Total added lines across diff surfaces.
    additions: u32,
    /// Total removed lines across diff surfaces.
    deletions: u32,
}

fn materialize_review_workspace(
    repo_path: &Path,
    workspace: ReviewWorkspace,
) -> Result<WorkspaceMaterialization, StoreError> {
    let repo_root = resolve_repo_root(repo_path)?;
    let mut surfaces = Vec::new();
    let mut additions = 0_u32;
    let mut deletions = 0_u32;
    for source in workspace.sources.iter().filter(|source| source.included) {
        // A source that fails contributes no surfaces; the bundle keeps the others.
        let _ = materialize_source(
            &repo_root,
            source,
            &mut surfaces,
            &mut additions,
            &mut deletions,
        );
    }
    Ok(WorkspaceMaterialization {
        workspace,
        surfaces,
        additions,
        deletions,
    })
}

fn materialize_source(
    repo_root: &Path,
    source: &ReviewSource,
    surfaces: &mut Vec<ReviewSurface>,
    additions: &mut u32,
    deletions: &mut u32,
) -> Result<(), StoreError> {
    match review_target_from_source_kind(&source.kind) {
        Some(target) => {
            let request = CreateReviewRequest {
                repo_path: repo_root.display().to_string(),
                target,
            };
            let summary = create_review_summary(&request)?;
            for file in summary.files {
                *additions = additions.saturating_add(file.additions);
                *deletions = deletions.saturating_add(file.deletions);
                let path = file
                    .new_path
                    .clone()
                    .or_else(|| file.old_path.clone())
                    .unwrap_or_default();
                surfaces.push(ReviewSurface {
                    id: surface_id(&source.id, &path, ReviewSurfaceKind::Diff),
                    source_id: source.id.clone(),
                    path,
                    kind: ReviewSurfaceKind::Diff,
                    file: Some(file),
                });
            }
        }
        None => materialize_context_source(repo_root, source, surfaces)?,
    }
    Ok(())
}

fn materialize_context_source(
    repo_root: &Path,
    source: &ReviewSource,
    surfaces: &mut Vec<ReviewSurface>,
) -> Result<(), StoreError> {
    match &source.kind {
        ReviewSourceKind::File { path } => {
            surfaces.push(file_surface_for_path(repo_root, source, path, None)?);
        }
        ReviewSourceKind::FileRange { path, start, end } => {
            surfaces.push(file_surface_for_path(
                repo_root,
                source,
                path,
                Some((*start, *end)),
            )?);
        }
        ReviewSourceKind::Repository => {
            for file in repository_review_files(repo_root)? {
                let path = file.display_path().to_string();
                surfaces.push(ReviewSurface {
                    id: surface_id(&source.id, &path, ReviewSurfaceKind::File),
                    source_id: source.id.clone(),
                    path,
                    kind: ReviewSurfaceKind::File,
                    file: Some(file),
                });
            }
        }
        ReviewSourceKind::Commit { rev } => surfaces.push(ReviewSurface {
            id: surface_id(&source.id, rev, ReviewSurfaceKind::File),
            source_id: source.id.clone(),
            path: rev.clone(),
            kind: ReviewSurfaceKind::File,
            file: None,
        }),
        ReviewSourceKind::WorkingTreeUnstaged
        | ReviewSourceKind::IndexStaged
        | ReviewSourceKind::WorkingTreeAndIndex
        | ReviewSourceKind::LastCommit
        | ReviewSourceKind::CommitRange { .. }
        | ReviewSourceKind::BranchCompare { .. } => {}
        ReviewSourceKind::Commits { .. }
        | ReviewSourceKind::PullRequest { .. }
        | ReviewSourceKind::StackLayer { .. }
        | ReviewSourceKind::Stack { .. }
        | ReviewSourceKind::CurrentBranch { .. }
        | ReviewSourceKind::WorkingTreePaths { .. }
        | ReviewSourceKind::FileSet { .. }
        | ReviewSourceKind::Unsupported { .. } => {
            return Err(StoreError::InvalidRequest(format!(
                "source kind '{}' is not supported by this review view",
                source.kind.label()
            )));
        }
    }
    Ok(())
}

fn file_surface_for_path(
    repo_root: &Path,
    source: &ReviewSource,
    path: &str,
    range: Option<(u32, u32)>,
) -> Result<ReviewSurface, StoreError> {
    let file = review_file_for_repository_path(repo_root, path, range)?;
    Ok(ReviewSurface {
        id: surface_id(&source.id, path, ReviewSurfaceKind::File),
        source_id: source.id.clone(),
        path: path.to_string(),
        kind: ReviewSurfaceKind::File,
        file: Some(file),
    })
}

fn review_file_for_repository_path(
    repo_root: &Path,
    path: &str,
    range: Option<(u32, u32)>,
) -> Result<ReviewFile, StoreError> {
    let response = repository_file_get(&RepositoryFileRequest {
        repo_path: repo_root.display().to_string(),
        file_path: path.to_string(),
    })
    .or_else(|error| match error {
        // The review keeps the file and says why it has no content.
        StoreError::OutsideRepository(_) => Ok(RepositoryFileResponse {
            file_path: path.to_string(),
            content: None,
            size_bytes: 0,
            mtime_ms: None,
            is_binary: false,
            unavailable_reason: Some(error.to_string()),
        }),
        error => Err(error),
    })?;
    let lines = response
        .content
        .as_deref()
        .map_or_else(Vec::new, |content| file_review_lines(content, range));
    Ok(ReviewFile {
        old_path: None,
        new_path: Some(path.to_string()),
        status: ReviewFileStatus::Unknown,
        additions: 0,
        deletions: 0,
        hunks: vec![ReviewHunk {
            old_start: range.map_or(1, |(start, _)| start),
            old_count: u32::try_from(lines.len()).unwrap_or(u32::MAX),
            new_start: range.map_or(1, |(start, _)| start),
            new_count: u32::try_from(lines.len()).unwrap_or(u32::MAX),
            heading: response.unavailable_reason,
            lines,
        }],
        is_binary: response.is_binary,
    })
}

fn file_review_lines(content: &str, range: Option<(u32, u32)>) -> Vec<ReviewLine> {
    content
        .lines()
        .enumerate()
        .filter_map(|(index, line)| {
            let line_number = u32::try_from(index.saturating_add(1)).unwrap_or(u32::MAX);
            if let Some((start, end)) = range
                && (line_number < start || line_number > end)
            {
                return None;
            }
            Some(ReviewLine {
                kind: ReviewLineKind::Context,
                old_line: Some(line_number),
                new_line: Some(line_number),
                content: line.to_string(),
            })
        })
        .collect()
}

fn review_target_from_source_kind(kind: &ReviewSourceKind) -> Option<ReviewTarget> {
    match kind {
        ReviewSourceKind::WorkingTreeUnstaged => Some(ReviewTarget::WorkingTreeUnstaged),
        ReviewSourceKind::IndexStaged => Some(ReviewTarget::IndexStaged),
        ReviewSourceKind::WorkingTreeAndIndex => Some(ReviewTarget::WorkingTreeAndIndex),
        ReviewSourceKind::LastCommit => Some(ReviewTarget::LastCommit),
        ReviewSourceKind::CommitRange {
            base,
            head,
            merge_base,
        } => Some(ReviewTarget::CommitRange {
            base: base.clone(),
            head: head.clone(),
            merge_base: *merge_base,
        }),
        ReviewSourceKind::BranchCompare {
            base_branch,
            head_branch,
            merge_base,
        } => Some(ReviewTarget::BranchCompare {
            base_branch: base_branch.clone(),
            head_branch: head_branch.clone(),
            merge_base: *merge_base,
        }),
        ReviewSourceKind::Commit { rev } => Some(ReviewTarget::CommitRange {
            base: format!("{rev}^"),
            head: rev.clone(),
            merge_base: false,
        }),
        ReviewSourceKind::File { .. }
        | ReviewSourceKind::FileRange { .. }
        | ReviewSourceKind::Repository
        | ReviewSourceKind::Commits { .. }
        | ReviewSourceKind::PullRequest { .. }
        | ReviewSourceKind::StackLayer { .. }
        | ReviewSourceKind::Stack { .. }
        | ReviewSourceKind::CurrentBranch { .. }
        | ReviewSourceKind::WorkingTreePaths { .. }
        | ReviewSourceKind::FileSet { .. }
        | ReviewSourceKind::Unsupported { .. } => None,
    }
}

/// The workspace source that reviews `target`.
fn source_kind_of_target(target: &ReviewTarget) -> ReviewSourceKind {
    match target.clone() {
        ReviewTarget::WorkingTreeUnstaged => ReviewSourceKind::WorkingTreeUnstaged,
        ReviewTarget::IndexStaged => ReviewSourceKind::IndexStaged,
        ReviewTarget::WorkingTreeAndIndex => ReviewSourceKind::WorkingTreeAndIndex,
        ReviewTarget::LastCommit => ReviewSourceKind::LastCommit,
        ReviewTarget::CommitRange {
            base,
            head,
            merge_base,
        } => ReviewSourceKind::CommitRange {
            base,
            head,
            merge_base,
        },
        ReviewTarget::BranchCompare {
            base_branch,
            head_branch,
            merge_base,
        } => ReviewSourceKind::BranchCompare {
            base_branch,
            head_branch,
            merge_base,
        },
        ReviewTarget::Repository => ReviewSourceKind::Repository,
    }
}

fn workspace_legacy_review_key(workspace: &ReviewWorkspace) -> Result<Option<String>, StoreError> {
    let Some(target) = workspace
        .sources
        .iter()
        .find(|source| source.included)
        .and_then(|source| review_target_from_source_kind(&source.kind))
    else {
        return Ok(None);
    };
    review_key(std::path::Path::new(&workspace.repo_root), &target).map(Some)
}

fn list_drafts_for_request(
    request: &ListDraftsRequest,
    config: &CodeReviewConfig,
) -> Result<ListDraftsResponse, StoreError> {
    let repo_root = resolve_repo_root(std::path::Path::new(&request.repo_path))?;
    let review_key = review_key_for_scope(&repo_root, &request.target, request.scope.as_ref())?;
    let drafts = with_database(&repo_root, config, move |database| {
        Box::pin(async move { CodeReviewDb::new(database).list_drafts(&review_key).await })
    })?;
    Ok(ListDraftsResponse { drafts })
}

fn bind_assistant_for_request(
    request: BindReviewAssistantRequest,
    config: &CodeReviewConfig,
) -> Result<BindReviewAssistantResponse, StoreError> {
    let binding = request.binding;
    if binding.schema_version != bcode_code_review_models::REVIEW_ASSISTANT_BINDING_SCHEMA_VERSION {
        return Err(StoreError::InvalidRequest(format!(
            "unsupported review assistant binding schema version: {}",
            binding.schema_version
        )));
    }
    if binding.session_id.trim().is_empty() {
        return Err(StoreError::InvalidRequest(
            "a review assistant binding needs a session id".to_owned(),
        ));
    }
    let repo_root = resolve_repo_root(&request.repo_path)?;
    let db_repo_root = repo_root.clone();
    let workspace_id = crate::scope::annotation_workspace_id(&binding.workspace);
    let binding = with_database(&repo_root, config, move |database| {
        Box::pin(async move {
            CodeReviewDb::new(database)
                .save_assistant_binding(&workspace_id, &db_repo_root, binding)
                .await
        })
    })?;
    Ok(BindReviewAssistantResponse { binding })
}

fn assistant_binding_for_request(
    request: &GetReviewAssistantRequest,
    config: &CodeReviewConfig,
) -> Result<GetReviewAssistantResponse, StoreError> {
    let repo_root = resolve_repo_root(&request.repo_path)?;
    let lookup = request.lookup.clone();
    let binding = with_database(&repo_root, config, move |database| {
        Box::pin(async move {
            let db = CodeReviewDb::new(database);
            match lookup {
                ReviewAssistantLookup::Session { session_id } => {
                    db.assistant_binding_for_session(&session_id).await
                }
                ReviewAssistantLookup::Review { workspace_id } => {
                    db.assistant_binding_for_review(&workspace_id).await
                }
            }
        })
    })?;
    Ok(GetReviewAssistantResponse { binding })
}

fn list_assistants_for_request(
    request: &bcode_code_review_models::ListReviewAssistantsRequest,
    config: &CodeReviewConfig,
) -> Result<bcode_code_review_models::ListReviewAssistantsResponse, StoreError> {
    let repo_root = resolve_repo_root(&request.repo_path)?;
    let max = bcode_code_review_models::MAX_REVIEW_ASSISTANT_LIST;
    let limit = usize::try_from(request.limit.unwrap_or(max).clamp(1, max)).unwrap_or(usize::MAX);
    let db_repo_root = repo_root.clone();
    let (bindings, truncated) = with_database(&repo_root, config, move |database| {
        Box::pin(async move {
            CodeReviewDb::new(database)
                .list_assistant_bindings(&db_repo_root, limit)
                .await
        })
    })?;
    Ok(bcode_code_review_models::ListReviewAssistantsResponse {
        bindings,
        truncated,
    })
}

fn unbind_assistant_for_request(
    request: &bcode_code_review_models::UnbindReviewAssistantRequest,
    config: &CodeReviewConfig,
) -> Result<bcode_code_review_models::UnbindReviewAssistantResponse, StoreError> {
    let repo_root = resolve_repo_root(&request.repo_path)?;
    let session_id = request.session_id.clone();
    let removed = with_database(&repo_root, config, move |database| {
        Box::pin(async move {
            CodeReviewDb::new(database)
                .delete_assistant_binding(&session_id)
                .await
        })
    })?;
    Ok(bcode_code_review_models::UnbindReviewAssistantResponse { removed })
}

fn list_ai_exchanges_for_request(
    request: &ListReviewAiExchangesRequest,
    config: &CodeReviewConfig,
) -> Result<ListReviewAiExchangesResponse, StoreError> {
    let repo_root = resolve_repo_root(std::path::Path::new(&request.repo_path))?;
    let review_key = review_key_for_scope(&repo_root, &request.target, request.scope.as_ref())?;
    let exchanges = with_database(&repo_root, config, move |database| {
        Box::pin(async move {
            CodeReviewDb::new(database)
                .list_ai_exchanges(&review_key)
                .await
        })
    })?;
    Ok(ListReviewAiExchangesResponse { exchanges })
}

fn save_ai_exchange_for_request(
    request: SaveReviewAiExchangeRequest,
    config: &CodeReviewConfig,
) -> Result<SaveReviewAiExchangeResponse, StoreError> {
    if request.exchange.schema_version
        != bcode_code_review_models::REVIEW_AI_EXCHANGE_SCHEMA_VERSION
    {
        return Err(StoreError::InvalidRequest(format!(
            "unsupported review AI exchange schema version: {}",
            request.exchange.schema_version
        )));
    }
    let repo_root = resolve_repo_root(std::path::Path::new(&request.repo_path))?;
    let db_repo_root = repo_root.clone();
    let review_key = review_key_for_scope(&repo_root, &request.target, request.scope.as_ref())?;
    let target_kind = target_kind(&request.target).to_string();
    let target_json = serde_json::to_string(&request.target)?;
    let exchange = request.exchange;
    let exchange = with_database(&repo_root, config, move |database| {
        Box::pin(async move {
            CodeReviewDb::new(database)
                .save_ai_exchange(
                    &review_key,
                    &db_repo_root,
                    &target_kind,
                    &target_json,
                    exchange,
                )
                .await
        })
    })?;
    Ok(SaveReviewAiExchangeResponse { exchange })
}

fn delete_ai_exchange_for_request(
    request: DeleteReviewAiExchangeRequest,
    config: &CodeReviewConfig,
) -> Result<DeleteReviewAiExchangeResponse, StoreError> {
    let repo_root = resolve_repo_root(std::path::Path::new(&request.repo_path))?;
    let review_key = review_key_for_scope(&repo_root, &request.target, request.scope.as_ref())?;
    let exchange_id = request.exchange_id;
    let deleted = with_database(&repo_root, config, move |database| {
        Box::pin(async move {
            CodeReviewDb::new(database)
                .delete_ai_exchange(&review_key, &exchange_id)
                .await
        })
    })?;
    Ok(DeleteReviewAiExchangeResponse { deleted })
}

fn delete_suggestion_for_request(
    request: bcode_code_review_models::DeleteReviewSuggestionRequest,
    config: &CodeReviewConfig,
) -> Result<bcode_code_review_models::DeleteReviewSuggestionResponse, StoreError> {
    let repo_root = resolve_repo_root(std::path::Path::new(&request.repo_path))?;
    let review_key = review_key_for_scope(&repo_root, &request.target, request.scope.as_ref())?;
    let suggestion_id = request.suggestion_id;
    let deleted = with_database(&repo_root, config, move |database| {
        Box::pin(async move {
            CodeReviewDb::new(database)
                .delete_suggestion(&review_key, &suggestion_id)
                .await
        })
    })?;
    Ok(bcode_code_review_models::DeleteReviewSuggestionResponse { deleted })
}

fn list_suggestions_for_request(
    request: &ListReviewSuggestionsRequest,
    config: &CodeReviewConfig,
) -> Result<ListReviewSuggestionsResponse, StoreError> {
    let repo_root = resolve_repo_root(std::path::Path::new(&request.repo_path))?;
    let review_key = review_key_for_scope(&repo_root, &request.target, request.scope.as_ref())?;
    let suggestions = with_database(&repo_root, config, move |database| {
        Box::pin(async move {
            CodeReviewDb::new(database)
                .list_suggestions(&review_key)
                .await
        })
    })?;
    Ok(ListReviewSuggestionsResponse { suggestions })
}

fn save_suggestion_for_request(
    request: SaveReviewSuggestionRequest,
    config: &CodeReviewConfig,
) -> Result<SaveReviewSuggestionResponse, StoreError> {
    let repo_root = resolve_repo_root(std::path::Path::new(&request.repo_path))?;
    let db_repo_root = repo_root.clone();
    let review_key = review_key_for_scope(&repo_root, &request.target, request.scope.as_ref())?;
    let target_kind = target_kind(&request.target).to_string();
    let target_json = serde_json::to_string(&request.target)?;
    let suggestion = with_database(&repo_root, config, move |database| {
        Box::pin(async move {
            CodeReviewDb::new(database)
                .save_suggestion(
                    &review_key,
                    &db_repo_root,
                    &target_kind,
                    &target_json,
                    request.suggestion,
                )
                .await
        })
    })?;
    Ok(SaveReviewSuggestionResponse { suggestion })
}

fn save_draft_for_request(
    request: SaveDraftRequest,
    config: &CodeReviewConfig,
) -> Result<SaveDraftResponse, StoreError> {
    let repo_root = resolve_repo_root(std::path::Path::new(&request.repo_path))?;
    let db_repo_root = repo_root.clone();
    let review_key = review_key_for_scope(&repo_root, &request.target, request.scope.as_ref())?;
    let target_kind = target_kind(&request.target).to_string();
    let target_json = serde_json::to_string(&request.target)?;
    let draft = with_database(&repo_root, config, move |database| {
        Box::pin(async move {
            CodeReviewDb::new(database)
                .save_draft(
                    &review_key,
                    &db_repo_root,
                    &target_kind,
                    &target_json,
                    request.anchor,
                    request.thread_id.as_deref(),
                    &request.body,
                )
                .await
        })
    })?;
    Ok(SaveDraftResponse { draft })
}

fn delete_draft_for_request(
    request: DeleteDraftRequest,
    config: &CodeReviewConfig,
) -> Result<DeleteDraftResponse, StoreError> {
    let repo_root = resolve_repo_root(std::path::Path::new(&request.repo_path))?;
    let deleted = with_database(&repo_root, config, move |database| {
        Box::pin(async move {
            CodeReviewDb::new(database)
                .delete_draft(&request.comment_id)
                .await
        })
    })?;
    Ok(DeleteDraftResponse { deleted })
}

fn update_draft_for_request(
    request: UpdateDraftRequest,
    config: &CodeReviewConfig,
) -> Result<UpdateDraftResponse, StoreError> {
    let repo_root = resolve_repo_root(std::path::Path::new(&request.repo_path))?;
    let result = with_database(&repo_root, config, move |database| {
        Box::pin(async move {
            CodeReviewDb::new(database)
                .update_draft(&request.comment_id, &request.body)
                .await
        })
    })?;
    Ok(result)
}

fn link_thread_session_for_request(
    request: LinkThreadSessionRequest,
    config: &CodeReviewConfig,
) -> Result<LinkThreadSessionResponse, StoreError> {
    let repo_root = resolve_repo_root(std::path::Path::new(&request.repo_path))?;
    let db_repo_root = repo_root.clone();
    let review_key = review_key_for_scope(&repo_root, &request.target, request.scope.as_ref())?;
    let target_kind = target_kind(&request.target).to_string();
    let target_json = serde_json::to_string(&request.target)?;
    let response = with_database(&repo_root, config, move |database| {
        Box::pin(async move {
            CodeReviewDb::new(database)
                .link_thread_session(
                    &review_key,
                    &db_repo_root,
                    &target_kind,
                    &target_json,
                    &request.anchor,
                    request.thread_id.as_deref(),
                    &request.session_id,
                )
                .await
        })
    })?;
    Ok(response)
}

fn resolve_thread_for_request(
    request: ResolveThreadRequest,
    config: &CodeReviewConfig,
) -> Result<ResolveThreadResponse, StoreError> {
    let repo_root = resolve_repo_root(std::path::Path::new(&request.repo_path))?;
    let db_repo_root = repo_root.clone();
    let review_key = review_key_for_scope(&repo_root, &request.target, request.scope.as_ref())?;
    let target_kind = target_kind(&request.target).to_string();
    let target_json = serde_json::to_string(&request.target)?;
    let response = with_database(&repo_root, config, move |database| {
        Box::pin(async move {
            CodeReviewDb::new(database)
                .resolve_thread(
                    &review_key,
                    &db_repo_root,
                    &target_kind,
                    &target_json,
                    &request.anchor,
                    request.thread_id.as_deref(),
                    request.resolved,
                )
                .await
        })
    })?;
    Ok(response)
}

fn classify_thread_for_request(
    request: bcode_code_review_models::ClassifyThreadRequest,
    config: &CodeReviewConfig,
) -> Result<bcode_code_review_models::ClassifyThreadResponse, StoreError> {
    let repo_root = resolve_repo_root(std::path::Path::new(&request.repo_path))?;
    let db_repo_root = repo_root.clone();
    let review_key = review_key_for_scope(&repo_root, &request.target, request.scope.as_ref())?;
    let target_kind = target_kind(&request.target).to_string();
    let target_json = serde_json::to_string(&request.target)?;
    with_database(&repo_root, config, move |database| {
        Box::pin(async move {
            CodeReviewDb::new(database)
                .classify_thread(
                    &review_key,
                    &db_repo_root,
                    &target_kind,
                    &target_json,
                    &request.anchor,
                    request.thread_id.as_deref(),
                    request.thread_kind,
                    request.severity,
                )
                .await
        })
    })
}

fn threads_from_drafts(drafts: Vec<DraftComment>) -> Vec<ReviewThread> {
    let mut threads: BTreeMap<String, ReviewThread> = BTreeMap::new();
    for draft in drafts {
        let entry = threads
            .entry(draft.thread_id.clone())
            .or_insert_with(|| ReviewThread {
                thread_id: draft.thread_id.clone(),
                anchor: draft.anchor.clone(),
                session_id: draft.session_id.clone(),
                resolved_at_ms: draft.resolved_at_ms,
                comments: Vec::new(),
            });
        if entry.session_id.is_none() {
            entry.session_id.clone_from(&draft.session_id);
        }
        if entry.resolved_at_ms.is_none() {
            entry.resolved_at_ms = draft.resolved_at_ms;
        }
        entry.comments.push(draft);
    }
    threads.into_values().collect()
}

fn anchors_match(left: &DraftAnchor, right: &DraftAnchor) -> bool {
    left.file_path == right.file_path
        && left.diff_row == right.diff_row
        && left.end_diff_row == right.end_diff_row
        && left.old_line == right.old_line
        && left.new_line == right.new_line
}

fn context_for_anchor(
    summary: &ReviewSummary,
    anchor: &DraftAnchor,
) -> (Vec<ReviewBundleLine>, Vec<String>, Vec<String>) {
    match anchor.kind {
        ReviewAnchorKind::Review => (Vec::new(), Vec::new(), Vec::new()),
        ReviewAnchorKind::File => file_context_for_anchor(summary, anchor),
        ReviewAnchorKind::Range => {
            if anchor.is_file_anchor {
                file_context_for_anchor(summary, anchor)
            } else {
                diff_context_for_anchor(summary, anchor)
            }
        }
    }
}

fn file_context_for_anchor(
    summary: &ReviewSummary,
    anchor: &DraftAnchor,
) -> (Vec<ReviewBundleLine>, Vec<String>, Vec<String>) {
    let Some(file) = summary
        .files
        .iter()
        .find(|file| file.display_path() == anchor.file_path)
    else {
        return (Vec::new(), Vec::new(), Vec::new());
    };
    let lines = bundle_file_lines(file);
    let rendered_lines: Vec<String> = lines.iter().map(render_bundle_file_line).collect();
    let start =
        usize::try_from(anchor.start_diff_row.unwrap_or(anchor.diff_row)).unwrap_or(usize::MAX);
    let end = usize::try_from(anchor.end_diff_row.unwrap_or(anchor.diff_row)).unwrap_or(start);
    let selected_structured_lines = lines
        .iter()
        .filter(|line| {
            usize::try_from(line.diff_row).is_ok_and(|index| (start..=end).contains(&index))
        })
        .cloned()
        .collect();
    let selected_lines = rendered_lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| (start..=end).contains(&index).then_some(line.clone()))
        .collect();
    (selected_structured_lines, selected_lines, rendered_lines)
}

fn diff_context_for_anchor(
    summary: &ReviewSummary,
    anchor: &DraftAnchor,
) -> (Vec<ReviewBundleLine>, Vec<String>, Vec<String>) {
    let Some(file) = summary
        .files
        .iter()
        .find(|file| file.display_path() == anchor.file_path)
    else {
        return (Vec::new(), Vec::new(), Vec::new());
    };
    let lines = bundle_diff_lines(file);
    let rendered_lines: Vec<String> = lines.iter().map(render_bundle_line).collect();
    let start =
        usize::try_from(anchor.start_diff_row.unwrap_or(anchor.diff_row)).unwrap_or(usize::MAX);
    let end = usize::try_from(anchor.end_diff_row.unwrap_or(anchor.diff_row)).unwrap_or(start);
    let selected_structured_lines = lines
        .iter()
        .filter(|line| {
            usize::try_from(line.diff_row).is_ok_and(|index| (start..=end).contains(&index))
        })
        .cloned()
        .collect();
    let selected_lines = rendered_lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| (start..=end).contains(&index).then_some(line.clone()))
        .collect();
    let mut row = 0usize;
    for hunk in &file.hunks {
        let hunk_start = row;
        let hunk_lines = rendered_hunk_lines(hunk);
        let hunk_end = hunk_start
            .saturating_add(hunk_lines.len())
            .saturating_sub(1);
        if start <= hunk_end && end >= hunk_start {
            return (selected_structured_lines, selected_lines, hunk_lines);
        }
        row = row.saturating_add(hunk_lines.len());
    }
    (selected_structured_lines, selected_lines, Vec::new())
}

fn hydrate_bundle_line_anchor_metadata(lines: &mut [ReviewBundleLine], anchor: &DraftAnchor) {
    for line in lines {
        line.surface_id.clone_from(&anchor.surface_id);
        line.source_id.clone_from(&anchor.source_id);
    }
}

fn bundle_file_lines(file: &ReviewFile) -> Vec<ReviewBundleLine> {
    let mut diff_row = 0_u64;
    let mut lines = Vec::new();
    for hunk in &file.hunks {
        if let Some(heading) = &hunk.heading {
            lines.push(ReviewBundleLine {
                file_path: file.display_path().to_string(),
                kind: ReviewLineKind::Context,
                old_line: None,
                new_line: None,
                diff_row,
                content: format!("# {heading}"),
                surface_id: None,
                source_id: None,
            });
            diff_row = diff_row.saturating_add(1);
        }
        for line in &hunk.lines {
            lines.push(ReviewBundleLine {
                file_path: file.display_path().to_string(),
                kind: ReviewLineKind::Context,
                old_line: None,
                new_line: line.new_line.or(line.old_line),
                diff_row,
                content: line.content.clone(),
                surface_id: None,
                source_id: None,
            });
            diff_row = diff_row.saturating_add(1);
        }
    }
    lines
}

fn render_bundle_file_line(line: &ReviewBundleLine) -> String {
    let line_number = line
        .new_line
        .or(line.old_line)
        .map_or_else(|| "     ".to_string(), |line| format!("{line:>5}"));
    format!("{line_number} {}", line.content)
}

fn bundle_diff_lines(file: &ReviewFile) -> Vec<ReviewBundleLine> {
    let mut diff_row = 0_u64;
    let mut lines = Vec::new();
    for hunk in &file.hunks {
        lines.push(ReviewBundleLine {
            file_path: file.display_path().to_string(),
            kind: ReviewLineKind::Context,
            old_line: None,
            new_line: None,
            diff_row,
            content: format!(
                "@@ -{},{} +{},{} @@{}",
                hunk.old_start,
                hunk.old_count,
                hunk.new_start,
                hunk.new_count,
                hunk.heading
                    .as_ref()
                    .map_or(String::new(), |heading| format!(" {heading}")),
            ),
            surface_id: None,
            source_id: None,
        });
        diff_row = diff_row.saturating_add(1);
        for line in &hunk.lines {
            lines.push(ReviewBundleLine {
                file_path: file.display_path().to_string(),
                kind: line.kind,
                old_line: line.old_line,
                new_line: line.new_line,
                diff_row,
                content: line.content.clone(),
                surface_id: None,
                source_id: None,
            });
            diff_row = diff_row.saturating_add(1);
        }
    }
    lines
}

fn render_bundle_line(line: &ReviewBundleLine) -> String {
    let marker = match line.kind {
        ReviewLineKind::Context => ' ',
        ReviewLineKind::Added => '+',
        ReviewLineKind::Removed => '-',
    };
    format!("{marker}{}", line.content)
}

fn rendered_diff_lines(file: &ReviewFile) -> Vec<String> {
    file.hunks.iter().flat_map(rendered_hunk_lines).collect()
}

fn rendered_hunk_lines(hunk: &ReviewHunk) -> Vec<String> {
    let mut lines = Vec::with_capacity(hunk.lines.len().saturating_add(1));
    lines.push(format!(
        "@@ -{},{} +{},{} @@{}",
        hunk.old_start,
        hunk.old_count,
        hunk.new_start,
        hunk.new_count,
        hunk.heading
            .as_ref()
            .map_or(String::new(), |heading| format!(" {heading}")),
    ));
    lines.extend(hunk.lines.iter().map(|line| {
        let marker = match line.kind {
            ReviewLineKind::Context => ' ',
            ReviewLineKind::Added => '+',
            ReviewLineKind::Removed => '-',
        };
        format!("{marker}{}", line.content)
    }));
    lines
}

pub(crate) fn resolve_repo_root(repo_path: &Path) -> Result<PathBuf, StoreError> {
    if !repo_path.is_absolute() {
        return Err(StoreError::InvalidRequest(format!(
            "repo_path must be absolute, but received: {}",
            repo_path.display()
        )));
    }
    if !repo_path.is_dir() {
        return Err(StoreError::InvalidRequest(format!(
            "repo_path is not a directory: {}",
            display_from_current_dir(repo_path)
        )));
    }
    let repo_root = git_output(repo_path, &["rev-parse", "--show-toplevel"])?;
    Ok(PathBuf::from(repo_root.trim()))
}

/// Open the regular file at `path` in the repository at `root` for reading. Links are followed
/// while they stay in the repository; the resolved path is then opened name by name, so a link
/// that appears in it later is refused.
fn open_repository_file(root: &Path, path: &Path) -> Result<std::fs::File, StoreError> {
    let root = root.canonicalize()?;
    let resolved = root.join(path).canonicalize()?;
    let names = resolved
        .strip_prefix(&root)
        .ok()
        .and_then(relative_names)
        .ok_or_else(|| StoreError::OutsideRepository(path.to_path_buf()))?;
    let Some((name, parents)) = names.split_last() else {
        return Err(StoreError::InvalidRequest(format!(
            "{} is not a file",
            quoted_path(path)
        )));
    };
    let mut directory = Dir::open_following_links(&root)?;
    for parent in parents {
        directory = directory.open_dir(parent)?;
    }
    Ok(directory.open_file(name, OpenOptions::new().read(true))?)
}

fn repository_file_get(
    request: &RepositoryFileRequest,
) -> Result<RepositoryFileResponse, StoreError> {
    let repo_root = resolve_repo_root(std::path::Path::new(&request.repo_path))?;
    let relative_path = Path::new(&request.file_path);
    if relative_path.is_absolute()
        || relative_path
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(StoreError::InvalidRequest(
            "file_path must be repository-relative".to_string(),
        ));
    }
    let mut file = open_repository_file(&repo_root, relative_path)?;
    let metadata = file.metadata()?;
    let size_bytes = metadata.len();
    let mtime_ms = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX));
    if size_bytes > MAX_REPOSITORY_FILE_BYTES {
        return Ok(RepositoryFileResponse {
            file_path: request.file_path.clone(),
            content: None,
            size_bytes,
            mtime_ms,
            is_binary: false,
            unavailable_reason: Some(format!(
                "file is larger than {MAX_REPOSITORY_FILE_BYTES} bytes"
            )),
        });
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let is_binary = bytes.contains(&0);
    if is_binary {
        return Ok(RepositoryFileResponse {
            file_path: request.file_path.clone(),
            content: None,
            size_bytes,
            mtime_ms,
            is_binary: true,
            unavailable_reason: Some("binary file".to_string()),
        });
    }
    let content = String::from_utf8(bytes)
        .map_err(|error| StoreError::InvalidRequest(format!("file is not valid UTF-8: {error}")))?;
    Ok(RepositoryFileResponse {
        file_path: request.file_path.clone(),
        content: Some(content),
        size_bytes,
        mtime_ms,
        is_binary: false,
        unavailable_reason: None,
    })
}

fn create_review_summary(request: &CreateReviewRequest) -> Result<ReviewSummary, StoreError> {
    let repo_root = resolve_repo_root(std::path::Path::new(&request.repo_path))?;
    let files = if matches!(request.target, ReviewTarget::Repository) {
        repository_review_files(&repo_root)?
    } else {
        let diff = diff_for_target(&repo_root, &request.target)?;
        parse_unified_diff(&diff)?
    };
    let additions = files.iter().map(|file| file.additions).sum();
    let deletions = files.iter().map(|file| file.deletions).sum();

    Ok(ReviewSummary {
        title: target_title(&request.target),
        repo_root: repo_root.display().to_string(),
        files,
        additions,
        deletions,
    })
}

fn repository_review_files(repo_root: &Path) -> Result<Vec<ReviewFile>, StoreError> {
    let output = git_output(repo_root, &["ls-files"])?;
    Ok(output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|path| ReviewFile {
            old_path: None,
            new_path: Some(path.to_string()),
            status: ReviewFileStatus::Unknown,
            additions: 0,
            deletions: 0,
            hunks: Vec::new(),
            is_binary: false,
        })
        .collect())
}

fn diff_for_target(repo_root: &Path, target: &ReviewTarget) -> Result<String, StoreError> {
    match target {
        ReviewTarget::WorkingTreeUnstaged => git_output(repo_root, &["diff", "--find-renames"]),
        ReviewTarget::IndexStaged => git_output(repo_root, &["diff", "--cached", "--find-renames"]),
        ReviewTarget::WorkingTreeAndIndex => {
            git_output(repo_root, &["diff", "HEAD", "--find-renames"])
        }
        ReviewTarget::LastCommit => {
            git_output(repo_root, &["show", "--format=", "--find-renames", "HEAD"])
        }
        ReviewTarget::CommitRange {
            base,
            head,
            merge_base,
        } => git_output(
            repo_root,
            &[
                "diff",
                "--find-renames",
                &range_spec(base, head, *merge_base),
            ],
        ),
        ReviewTarget::BranchCompare {
            base_branch,
            head_branch,
            merge_base,
        } => git_output(
            repo_root,
            &[
                "diff",
                "--find-renames",
                &range_spec(base_branch, head_branch, *merge_base),
            ],
        ),
        ReviewTarget::Repository => Ok(String::new()),
    }
}

fn target_title(target: &ReviewTarget) -> String {
    match target {
        ReviewTarget::WorkingTreeUnstaged => "Unstaged Changes".to_string(),
        ReviewTarget::IndexStaged => "Staged Changes".to_string(),
        ReviewTarget::WorkingTreeAndIndex => "Staged + Unstaged Changes".to_string(),
        ReviewTarget::LastCommit => "Last Commit".to_string(),
        ReviewTarget::CommitRange {
            base,
            head,
            merge_base,
        } => format!("{base}{}{head}", if *merge_base { "..." } else { ".." }),
        ReviewTarget::BranchCompare {
            base_branch,
            head_branch,
            merge_base,
        } => format!(
            "{base_branch}{}{head_branch}",
            if *merge_base { "..." } else { ".." }
        ),
        ReviewTarget::Repository => "Repository Review".to_string(),
    }
}

fn range_spec(base: &str, head: &str, merge_base: bool) -> String {
    format!("{base}{}{head}", if merge_base { "..." } else { ".." })
}

fn git_output(repo_root: &Path, args: &[&str]) -> Result<String, StoreError> {
    let output = Command::new("git")
        .args(args)
        .current_dir(repo_root)
        .output()?;

    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }

    Err(StoreError::Git(
        String::from_utf8_lossy(&output.stderr).trim().to_string(),
    ))
}

fn parse_unified_diff(diff: &str) -> Result<Vec<ReviewFile>, StoreError> {
    let files = bcode_git::diff::parse_unified_diff(diff)
        .map_err(|error| StoreError::Parse(error.to_string()))?;
    Ok(files.into_iter().map(review_file).collect())
}

fn review_file(file: bcode_git::models::DiffFile) -> ReviewFile {
    use bcode_git::models::{DiffFileStatus, DiffLineKind};
    ReviewFile {
        old_path: file.old_path,
        new_path: file.new_path,
        status: match file.status {
            DiffFileStatus::Modified => ReviewFileStatus::Modified,
            DiffFileStatus::Added => ReviewFileStatus::Added,
            DiffFileStatus::Deleted => ReviewFileStatus::Deleted,
            DiffFileStatus::Renamed => ReviewFileStatus::Renamed,
            DiffFileStatus::Copied => ReviewFileStatus::Copied,
        },
        additions: file.additions,
        deletions: file.deletions,
        is_binary: file.is_binary,
        hunks: file
            .hunks
            .into_iter()
            .map(|hunk| ReviewHunk {
                old_start: hunk.old_start,
                old_count: hunk.old_count,
                new_start: hunk.new_start,
                new_count: hunk.new_count,
                heading: hunk.heading,
                lines: hunk
                    .lines
                    .into_iter()
                    .map(|line| ReviewLine {
                        kind: match line.kind {
                            DiffLineKind::Context => ReviewLineKind::Context,
                            DiffLineKind::Added => ReviewLineKind::Added,
                            DiffLineKind::Removed => ReviewLineKind::Removed,
                        },
                        old_line: line.old_line,
                        new_line: line.new_line,
                        // Review presentation is line-oriented; drop CRLF carriage returns.
                        content: line
                            .content
                            .strip_suffix('\r')
                            .map_or_else(|| line.content.clone(), str::to_owned),
                    })
                    .collect(),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests;
