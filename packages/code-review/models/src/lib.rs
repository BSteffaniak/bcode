#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Shared code review models for Bcode.

mod assistant;
mod compare;
mod conversation;
mod data;
mod guide;
mod history;
mod ordering;
pub use ordering::sorted_set;
mod paths;
mod review_source;
mod series;

pub use assistant::*;
pub use compare::*;
pub use conversation::*;
pub use data::*;
pub use guide::*;
pub use history::*;
pub use paths::*;
pub use review_source::*;

/// Code review's contracts generated from `bpdl/code-review.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/code_review.rs"));
}

/// Interface identity, operations and endpoints of `review-discovery/v1`: local evidence
/// about how branches relate, and notes about them (see `docs/review-discovery.md`).
pub use bpdl::review_discovery as review_discovery_contract;
pub use bpdl::review_discovery::{
    AnnotationSeverity, BranchAnnotation, BranchLink, ReviewDiscoveryManifest,
    ReviewDiscoveryRequest, ReviewDiscoveryResponse,
};

/// Interface identity, operations and endpoints of `code-review/v1`: local review state and
/// repository reads, served by the code review plugin.
pub use bpdl::code_review as code_review_contract;
/// Interface identity, operations and endpoints of `review-importer/v1`: importing review state
/// kept somewhere else, read-only.
pub use bpdl::review_importer as review_importer_contract;
/// The review's domain model, shared by every review contract (`review-model` in
/// `bpdl/code-review.bpdl`).
pub use bpdl::review_model::{
    ArchiveReviewWorkspaceRequest, ArchiveReviewWorkspaceResponse, BrowseOptions, BrowseSelection,
    BrowseUntracked, Check, CheckState, Checks, ClassifyThreadRequest, ClassifyThreadResponse,
    CommentPostRequest, CommentPostedResponse, ConversationCapabilities, CreateReviewRequest,
    CreateReviewWorkspaceRequest, CreateReviewWorkspaceResponse, DeleteDraftRequest,
    DeleteDraftResponse, DeleteReviewAiExchangeRequest, DeleteReviewAiExchangeResponse,
    DeleteReviewSuggestionRequest, DeleteReviewSuggestionResponse, DeltaFile, DeltaKind, DiffSide,
    DraftAnchor, DraftComment, ExternalAnchorMappingStatus, ExternalPublishReviewRequest,
    ExternalReviewAnchorMapping, ExternalReviewComment, ExternalReviewIdentity,
    ExternalReviewImportRecord, ExternalReviewImportRequest, ExternalReviewImportResponse,
    ExternalReviewThread, ExternalReviewThreadState, FileSince, Finding, FindingKind,
    GetReviewConversationRequest, GetReviewConversationResponse, GetReviewDiffRequest,
    GetReviewThreadRequest, GetReviewWorkspaceRequest, GetReviewWorkspaceResponse, HeldReply,
    LayerDelta, LayerPair, LinkThreadSessionRequest, LinkThreadSessionResponse, ListDraftsRequest,
    ListDraftsResponse, ListExternalReviewImportsRequest, ListExternalReviewImportsResponse,
    ListPublishRecordsRequest, ListPublishRecordsResponse, ListReviewAiExchangesRequest,
    ListReviewAiExchangesResponse, ListReviewPublishersResponse, ListReviewSuggestionsRequest,
    ListReviewSuggestionsResponse, ListReviewWorkspacesRequest, ListReviewWorkspacesResponse,
    Participant, ParticipantKind, PathSelector, PublishBundleRequest, PublishReviewPreviewResponse,
    PublishReviewRequest, PublishReviewResponse, PullActivity, PullHistory, PullHistoryEvent,
    PullLocator, PullRequestSummary, PullReview, PullState, PullThreadRecord, RemoteAnchor,
    RemoteComment, RemoteThread, RemovedSince, RepositoryFileRequest, RepositoryFileResponse,
    ResolveReviewSourcesRequest, ResolveReviewSourcesResponse, ResolveThreadRequest,
    ResolveThreadResponse, ResolvedReviewStack, ResolvedSource, ResolvedSourceMode,
    ResolvedSourcePart, ResolvedStackLayer, ReviewAiExchange, ReviewAiExchangeStatus,
    ReviewAnchorKind, ReviewBlobLinesRequest, ReviewBlobLinesResponse, ReviewBlobRef,
    ReviewBlobSelector, ReviewBundle, ReviewBundleLine, ReviewBundleThread, ReviewChangeCount,
    ReviewCommentsFollowRequest, ReviewCommentsFollowResponse, ReviewCommentsResponse,
    ReviewCommitEntry, ReviewCommitsPageRequest, ReviewCommitsPageResponse, ReviewCompareBaseline,
    ReviewCompareChoice, ReviewCompareLayersRequest, ReviewCompareLayersResponse,
    ReviewCompareMarksRequest, ReviewCompareMarksResponse, ReviewContentPinRequest,
    ReviewContentPinResponse, ReviewContextRequest, ReviewContextResponse,
    ReviewConversationSnapshot, ReviewDecision, ReviewDiffResponse, ReviewFile, ReviewFileDiff,
    ReviewFileExpansion, ReviewFileHunksRequest, ReviewFileHunksResponse, ReviewFileSearchEntry,
    ReviewFileStatus, ReviewFileSummary, ReviewFilesSearchRequest, ReviewFilesSearchResponse,
    ReviewFollowComment, ReviewFollowOutcome, ReviewFollowedComment, ReviewGroupKey, ReviewHunk,
    ReviewHunksTruncation, ReviewImporterManifest, ReviewIndexEntry, ReviewIndexFlag,
    ReviewIndexManyRequest, ReviewIndexManyResponse, ReviewIndexOutcome, ReviewIndexRequest,
    ReviewIndexResponse, ReviewItemKey, ReviewLayoutMode, ReviewLine, ReviewLineInterval,
    ReviewLineKind, ReviewLineSide, ReviewOriginalLine, ReviewPanelState, ReviewPatchIdsRequest,
    ReviewPatchIdsResponse, ReviewPathEntry, ReviewPathKind, ReviewPathMatch, ReviewPathMatchKind,
    ReviewPathStatus, ReviewPathsFindRequest, ReviewPathsFindResponse, ReviewPathsListRequest,
    ReviewPathsListResponse, ReviewPathsResolveRequest, ReviewPathsResolveResponse,
    ReviewPathsSearchRequest, ReviewPathsSearchResponse, ReviewPinnedLine, ReviewPresentationState,
    ReviewPreviewResponse, ReviewPublishRecord, ReviewPublisherCapabilities,
    ReviewPublisherManifest, ReviewPublisherRoute, ReviewPullFetchResult, ReviewPullFetchTarget,
    ReviewPullRequestTarget, ReviewRefEntry, ReviewRefKind, ReviewRefsSearchRequest,
    ReviewRefsSearchResponse, ReviewRepoStateRequest, ReviewRepoStateResponse,
    ReviewRevisionsCompareRequest, ReviewRevisionsCompareResponse, ReviewScope, ReviewScrollAnchor,
    ReviewSelectorCount, ReviewSeriesPresentation, ReviewSeriesView, ReviewSource,
    ReviewSourceBatchCapabilities, ReviewSourceCapabilities, ReviewSourceDiagnostic,
    ReviewSourceDiagnosticSeverity, ReviewSourceKind, ReviewSourceProviderManifest,
    ReviewSourceProviderOutcome, ReviewSourceProviderResolution, ReviewSourcePullFetchRequest,
    ReviewSourcePullsActivityRequest, ReviewSourcePullsActivityResponse,
    ReviewSourcePullsFetchRequest, ReviewSourcePullsFetchResponse, ReviewSourcePullsGetRequest,
    ReviewSourcePullsGetResponse, ReviewSourcePullsHistoryRequest,
    ReviewSourcePullsHistoryResponse, ReviewSourcePullsListRequest, ReviewSourcePullsListResponse,
    ReviewSourcePullsWatchRequest, ReviewSourcePullsWatchResponse, ReviewSourceStackResolveRequest,
    ReviewSourceStackResolveResponse, ReviewSourcesTokenRequest, ReviewSourcesTokenResponse,
    ReviewStack, ReviewStackAttributionRequest, ReviewStackAttributionResponse, ReviewStackLayer,
    ReviewStackLineAttribution, ReviewStackSibling, ReviewStackSnapshot, ReviewStackView,
    ReviewState, ReviewSubmitRequest, ReviewSubmitResponse, ReviewSuggestion,
    ReviewSuggestionStatus, ReviewSummary, ReviewSurface, ReviewSurfaceKind, ReviewTarget,
    ReviewThread, ReviewThreadKind, ReviewThreadResponse, ReviewThreadSeverity, ReviewVerdict,
    ReviewVersionsKeepRequest, ReviewVersionsKeepResponse, ReviewWorkspace,
    ReviewWorkspaceListItem, ReviewWorktreeFileMarks, ReviewWorktreeMarksRequest,
    ReviewWorktreeMarksResponse, ReviewedRevision, RevisionRef, SaveDraftRequest,
    SaveDraftResponse, SaveExternalReviewImportRequest, SaveExternalReviewImportResponse,
    SavePublishRecordRequest, SavePublishRecordResponse, SaveReviewAiExchangeRequest,
    SaveReviewAiExchangeResponse, SaveReviewConversationRequest, SaveReviewConversationResponse,
    SaveReviewSuggestionRequest, SaveReviewSuggestionResponse, ThreadFoldMark, ThreadPlacement,
    ThreadReplyRequest, ThreadResolveRequest, ThreadResolveResponse, ThreadViewMark,
    UpdateDraftRequest, UpdateDraftResponse, UpdateReviewWorkspaceRequest,
    UpdateReviewWorkspaceResponse, VerdictSupport, VersionPoint, ViewedMark, ViewerAbilities,
    WatchMechanism,
};
/// Interface identity, operations and endpoints of `review-publisher/v1`: publishing a review
/// somewhere else.
pub use bpdl::review_publisher as review_publisher_contract;
/// Interface identity, operations and endpoints of `review-source/v1`: pull requests, stacks
/// and their conversations from a forge or stacking tool.
pub use bpdl::review_source as review_source_contract;

/// Most links, related branches, or annotations one discovery contributor returns.
pub const REVIEW_DISCOVERY_MAX_ITEMS: usize = 1_000;

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fmt::Write as _;
use std::path::{Component, Path};

/// Current persisted schema version for review AI exchanges.
pub const REVIEW_AI_EXCHANGE_SCHEMA_VERSION: u16 = 1;

impl DraftAnchor {
    /// This anchor without the versions it was made at: the same place written at any version.
    #[must_use]
    pub fn without_versions(&self) -> Self {
        Self {
            head_oid: None,
            blob_oid: None,
            other_blob_oid: None,
            ..self.clone()
        }
    }

    /// Whether `other` is the same place: equal but for the versions, whose content must not be
    /// known to differ. Line 5 of one content is not line 5 of another.
    #[must_use]
    pub fn same_place(&self, other: &Self) -> bool {
        let differ = |a: &Option<String>, b: &Option<String>| {
            a.as_ref().zip(b.as_ref()).is_some_and(|(a, b)| a != b)
        };
        self.without_versions() == other.without_versions()
            && !(self.kind == ReviewAnchorKind::Range && differ(&self.blob_oid, &other.blob_oid))
    }
}

impl ViewedMark {
    /// Build a migrated mark with unknown identity for a legacy viewed path.
    #[must_use]
    pub fn legacy(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            old_oid: None,
            new_oid: None,
            patch_id: None,
        }
    }

    /// Whether the mark carries no identity at all.
    #[must_use]
    pub const fn is_legacy(&self) -> bool {
        self.old_oid.is_none() && self.new_oid.is_none() && self.patch_id.is_none()
    }

    /// Whether the mark can identify file content: it has a patch id, or both blob sides are
    /// pinned. A mark without one (a legacy mark, or working-tree content marked before its
    /// hunks were loaded) is a mark of unknown identity.
    #[must_use]
    pub const fn has_identity(&self) -> bool {
        self.patch_id.is_some() || (self.old_oid.is_some() && self.new_oid.is_some())
    }
}

impl ReviewedRevision {
    /// Record the commit sides of a resolved source.
    #[must_use]
    pub fn from_resolved(source: &ResolvedSource, recorded_at_ms: Option<u64>) -> Self {
        Self {
            reviewed_base_oid: source.base.commit_oid().map(str::to_string),
            reviewed_head_oid: source.head.commit_oid().map(str::to_string),
            recorded_at_ms,
        }
    }
}

/// Current schema version of [`ReviewPresentationState`].
///
/// Version 3 keeps the review body's panels as the user arranged them, a panel layout save
/// ([`ReviewPanelState::panel_save`]); version 2 kept a layout snapshot with one panel per
/// possible place ([`ReviewPanelState::layout`]) and version 1 shares per place and minimized
/// flags, which are still read.
pub const REVIEW_PRESENTATION_SCHEMA_VERSION: u16 = 3;

/// Parts of the whole a panel share is counted in: a share of `2_500` is a quarter.
pub const PANEL_SHARE_SCALE: u16 = 10_000;

impl ReviewPresentationState {
    /// How a stack review shows its stack, from [`Self::stack_view`], else from
    /// [`Self::all_stack_layers`].
    #[must_use]
    pub fn stack_view(&self) -> ReviewStackView {
        self.stack_view.unwrap_or(if self.all_stack_layers {
            ReviewStackView::AllLayers
        } else {
            ReviewStackView::OneLayer
        })
    }

    /// Record how a stack review shows its stack (keeping [`Self::all_stack_layers`] in step).
    pub fn set_stack_view(&mut self, view: ReviewStackView) {
        self.stack_view = Some(view);
        self.all_stack_layers = view == ReviewStackView::AllLayers;
    }
}

impl Default for ReviewPresentationState {
    fn default() -> Self {
        Self {
            schema_version: REVIEW_PRESENTATION_SCHEMA_VERSION,
            scroll_anchor: None,
            layout_mode: None,
            panels: ReviewPanelState::default(),
            expansions: Vec::new(),
            layer_positions: BTreeMap::new(),
            series_views: BTreeMap::new(),
            collapsed_threads: Vec::new(),
            thread_folds: BTreeMap::new(),
            shown_threads: Vec::new(),
            hide_resolved_threads: false,
            hide_viewed_files: false,
            flat_files: None,
            uncommitted_marks: None,
            show_ignored: None,
            all_stack_layers: false,
            stack_view: None,
            conversation_seen: BTreeMap::new(),
            collapsed_files: Vec::new(),
            opened_files: Vec::new(),
            dismissed_notices: Vec::new(),
            compare: ReviewCompareChoice::default(),
        }
    }
}

impl ReviewWorkspace {
    /// Create a transient workspace from an entry-point review target.
    #[must_use]
    pub fn from_target(repo_root: &Path, target: ReviewTarget) -> Self {
        let source_kind = ReviewSourceKind::from(target);
        let title = source_kind.label();
        Self {
            id: "transient-review-workspace".to_string(),
            title: title.clone(),
            repo_root: repo_root.display().to_string(),
            sources: vec![ReviewSource {
                id: "source-1".to_string(),
                kind: source_kind,
                label: title,
                included: true,
            }],
            created_at_ms: None,
            updated_at_ms: None,
            viewed_files: Vec::new(),
            archived_at_ms: None,
            viewed_marks: Vec::new(),
            group_viewed_marks: BTreeMap::new(),
            viewed_threads: Vec::new(),
            reviewed_revisions: BTreeMap::new(),
            presentation: None,
            stack_snapshots: Vec::new(),
        }
    }
}

impl ReviewSourceKind {
    /// Return a human-readable source label.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::WorkingTreeUnstaged => "Unstaged changes".to_string(),
            Self::IndexStaged => "Staged changes".to_string(),
            Self::WorkingTreeAndIndex => "Working tree and index".to_string(),
            Self::LastCommit => "Last commit".to_string(),
            Self::Commit { rev } => format!("Commit {}", short_rev(rev)),
            Self::CommitRange {
                base,
                head,
                merge_base,
            } => {
                let separator = if *merge_base { "..." } else { ".." };
                format!("Range {}{separator}{}", short_rev(base), short_rev(head))
            }
            Self::BranchCompare {
                base_branch,
                head_branch,
                merge_base,
            } => {
                let separator = if *merge_base { "..." } else { ".." };
                format!("Compare {base_branch}{separator}{head_branch}")
            }
            Self::File { path } => format!("File {path}"),
            Self::FileRange { path, start, end } => format!("File {path}:{start}-{end}"),
            Self::Repository => "Repository browser".to_string(),
            Self::Commits { revs } => match revs.as_slice() {
                [] => "Commits".to_string(),
                [rev] => format!("Commit {}", short_rev(rev)),
                [first, rest @ ..] => format!("Commits {} +{}", short_rev(first), rest.len()),
            },
            Self::PullRequest {
                repository, number, ..
            } => format!("Pull request {repository}#{number}"),
            Self::StackLayer {
                repository, number, ..
            } => format!("Stack layer {repository}#{number}"),
            Self::Stack {
                repository, top, ..
            } => format!("Stack {repository}#{top}"),
            Self::CurrentBranch { base: Some(base) } => format!("Current branch vs {base}"),
            Self::CurrentBranch { base: None } => "Current branch".to_string(),
            Self::WorkingTreePaths {
                paths,
                staged,
                unstaged,
            } => {
                let what = match (staged, unstaged) {
                    (true, false) => "Staged changes",
                    (false, true) => "Unstaged changes",
                    _ => "Uncommitted changes",
                };
                match paths.as_slice() {
                    [] => what.to_string(),
                    [path] => format!("{what} in {path}"),
                    [first, rest @ ..] => format!("{what} in {first} +{}", rest.len()),
                }
            }
            Self::FileSet { include, exclude } => {
                let mut label = match include.as_slice() {
                    [] => "Files".to_string(),
                    [PathSelector::Folder { path }] => format!("Files in {path}/"),
                    [selector] => format!("Files: {selector}"),
                    [first, second] => format!("Files: {first}, {second}"),
                    [first, second, rest @ ..] => {
                        format!("Files: {first}, {second} +{}", rest.len())
                    }
                };
                if !exclude.is_empty() {
                    let _ = write!(label, " ({} excluded)", exclude.len());
                }
                label
            }
            Self::Unsupported {
                unknown_kind: kind, ..
            } => format!("Unsupported source ({kind})"),
        }
    }

    /// Whether this kind is unknown to this version.
    #[must_use]
    pub const fn is_unsupported(&self) -> bool {
        matches!(self, Self::Unsupported { .. })
    }
}

/// Sources as stored with a workspace.
///
/// A kind this version does not recognize (one a newer version wrote) is kept verbatim as
/// [`ReviewSourceKind::Unsupported`] and written back unchanged, so newer workspaces survive a
/// round trip through an older version.
pub mod stored_sources {
    use crate::{ReviewSource, ReviewSourceKind};
    use serde_json::Value;

    /// The stored JSON of `sources`.
    ///
    /// # Errors
    ///
    /// When a source cannot be encoded.
    pub fn to_string(sources: &[ReviewSource]) -> serde_json::Result<String> {
        let values = sources
            .iter()
            .map(|source| {
                let mut value = serde_json::to_value(source)?;
                if let (ReviewSourceKind::Unsupported { raw, .. }, Some(object)) =
                    (&source.kind, value.as_object_mut())
                {
                    object.insert("kind".to_owned(), raw.clone());
                }
                Ok(value)
            })
            .collect::<serde_json::Result<Vec<_>>>()?;
        serde_json::to_string(&values)
    }

    /// The sources stored as `json`.
    ///
    /// # Errors
    ///
    /// When `json` is not a list of sources.
    pub fn from_str(json: &str) -> serde_json::Result<Vec<ReviewSource>> {
        serde_json::from_str::<Vec<Value>>(json)?
            .into_iter()
            .map(from_value)
            .collect()
    }

    /// One stored source.
    ///
    /// # Errors
    ///
    /// When `value` is not a source.
    pub fn from_value(mut value: Value) -> serde_json::Result<ReviewSource> {
        if let Some(object) = value.as_object_mut()
            && let Some(stored) = object.remove("kind")
        {
            object.insert("kind".to_owned(), serde_json::to_value(kind(stored))?);
        }
        serde_json::from_value(value)
    }

    /// The stored source kind `value`: [`ReviewSourceKind::Unsupported`] when this version
    /// does not recognize it.
    #[must_use]
    pub fn kind(value: Value) -> ReviewSourceKind {
        serde_json::from_value(value.clone()).unwrap_or_else(|_| ReviewSourceKind::Unsupported {
            unknown_kind: value
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            raw: value,
        })
    }
}

/// A revision for display: full object ids (SHA-1 or SHA-256 hex) shortened to 7 characters,
/// anything else (branch names, short ids, expressions) as written.
fn short_rev(rev: &str) -> &str {
    let full = matches!(rev.len(), 40 | 64) && rev.bytes().all(|byte| byte.is_ascii_hexdigit());
    if full { &rev[..7] } else { rev }
}

impl From<ReviewTarget> for ReviewSourceKind {
    fn from(target: ReviewTarget) -> Self {
        match target {
            ReviewTarget::WorkingTreeUnstaged => Self::WorkingTreeUnstaged,
            ReviewTarget::IndexStaged => Self::IndexStaged,
            ReviewTarget::WorkingTreeAndIndex => Self::WorkingTreeAndIndex,
            ReviewTarget::LastCommit => Self::LastCommit,
            ReviewTarget::CommitRange {
                base,
                head,
                merge_base,
            } => Self::CommitRange {
                base,
                head,
                merge_base,
            },
            ReviewTarget::BranchCompare {
                base_branch,
                head_branch,
                merge_base,
            } => Self::BranchCompare {
                base_branch,
                head_branch,
                merge_base,
            },
            ReviewTarget::Repository => Self::Repository,
        }
    }
}

/// Error code of a workspace write whose saved review was deleted meanwhile.
pub const REVIEW_WORKSPACE_DELETED: &str = "review_workspace_deleted";

impl ReviewScope {
    /// Return the target associated with this scope.
    #[must_use]
    pub const fn target(&self) -> &ReviewTarget {
        match self {
            Self::Target { target } | Self::Workspace { target, .. } => target,
        }
    }
}

impl ReviewFile {
    /// Return display path for the file.
    #[must_use]
    pub fn display_path(&self) -> &str {
        self.new_path
            .as_deref()
            .or(self.old_path.as_deref())
            .unwrap_or("<unknown>")
    }
}

/// Current portable adversarial review contract version.
pub const ADVERSARIAL_REVIEW_CONTRACT_VERSION: u32 = 1;
/// Maximum reviewers retained in one panel result.
pub const MAX_ADVERSARIAL_REVIEWERS: usize = 32;
/// Maximum findings retained in one report, or decisions in one consensus; also the maximum
/// selected paths of one assignment or assignment request.
pub const MAX_ADVERSARIAL_REVIEW_FINDINGS: usize = 512;
/// Maximum UTF-8 bytes retained in one free-text field (finding title, evidence or remediation,
/// decision rationale, failure message).
pub const MAX_ADVERSARIAL_REVIEW_TEXT_BYTES: usize = 16_384;
/// Maximum tool identities retained for one reviewer.
pub const MAX_ADVERSARIAL_REVIEW_FACTS: usize = 64;

/// Portable validation error for adversarial review contracts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdversarialReviewValidationError {
    /// Stable contract field path.
    pub path: String,
    /// Actionable validation message.
    pub message: String,
}

impl fmt::Display for AdversarialReviewValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "invalid adversarial review at '{}': {}",
            self.path, self.message
        )
    }
}

impl std::error::Error for AdversarialReviewValidationError {}

fn adversarial_review_error(
    path: impl Into<String>,
    message: impl Into<String>,
) -> AdversarialReviewValidationError {
    AdversarialReviewValidationError {
        path: path.into(),
        message: message.into(),
    }
}

fn validate_review_id(path: &str, value: &str) -> Result<(), AdversarialReviewValidationError> {
    if value.is_empty()
        || value.len() > 256
        || !value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'/' | b'_' | b'-' | b':')
        })
    {
        return Err(adversarial_review_error(
            path,
            "identity must contain 1..=256 safe ASCII bytes",
        ));
    }
    Ok(())
}

fn validate_sha256(path: &str, value: &str) -> Result<(), AdversarialReviewValidationError> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(adversarial_review_error(
            path,
            "digest must be 64 lowercase hexadecimal bytes",
        ));
    }
    Ok(())
}

fn validate_review_path(path: &str, value: &str) -> Result<(), AdversarialReviewValidationError> {
    let candidate = Path::new(value);
    if value.is_empty()
        || value.len() > 4_096
        || candidate.is_absolute()
        || candidate
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(adversarial_review_error(
            path,
            "path must be a bounded confined repository-relative path",
        ));
    }
    Ok(())
}

fn validate_review_text(path: &str, value: &str) -> Result<(), AdversarialReviewValidationError> {
    if value.trim().is_empty() || value.len() > MAX_ADVERSARIAL_REVIEW_TEXT_BYTES {
        return Err(adversarial_review_error(
            path,
            format!("text must contain 1..={MAX_ADVERSARIAL_REVIEW_TEXT_BYTES} UTF-8 bytes"),
        ));
    }
    Ok(())
}

/// Exact immutable repository state reviewed by every member of one panel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewRepositorySnapshot {
    /// Must equal [`ADVERSARIAL_REVIEW_CONTRACT_VERSION`].
    pub version: u32,
    /// Git-owner supplied stable repository identity digest.
    pub repository_identity_sha256: String,
    /// Exact HEAD object identity at assignment time.
    pub head_object_id: String,
    /// Git-owner supplied aggregate repository snapshot digest.
    pub aggregate_sha256: String,
    /// Exact project-instruction fingerprint included in the snapshot.
    pub project_instruction_fingerprint_sha256: String,
}

impl ReviewRepositorySnapshot {
    /// Validate exact repository snapshot facts.
    ///
    /// # Errors
    ///
    /// Returns an error for unsupported versions or malformed digest/object identities.
    pub fn validate(&self) -> Result<(), AdversarialReviewValidationError> {
        if self.version != ADVERSARIAL_REVIEW_CONTRACT_VERSION {
            return Err(adversarial_review_error(
                "snapshot.version",
                "unsupported version",
            ));
        }
        validate_sha256(
            "snapshot.repository_identity_sha256",
            &self.repository_identity_sha256,
        )?;
        validate_review_id("snapshot.head_object_id", &self.head_object_id)?;
        validate_sha256("snapshot.aggregate_sha256", &self.aggregate_sha256)?;
        validate_sha256(
            "snapshot.project_instruction_fingerprint_sha256",
            &self.project_instruction_fingerprint_sha256,
        )
    }
}

/// One independent reviewer assignment bound to one exact repository snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewAssignment {
    pub version: u32,
    pub assignment_id: String,
    pub reviewer_id: String,
    pub snapshot: ReviewRepositorySnapshot,
    /// Bounded confined repository-relative paths selected for review; empty means the full snapshot.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include_paths: Vec<String>,
    /// Stable review policy identity.
    pub policy_id: String,
}

/// Deterministic request to materialize one independent assignment per reviewer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewPanelAssignmentRequest {
    pub version: u32,
    /// Stable identity of this review round.
    pub round_id: String,
    pub snapshot: ReviewRepositorySnapshot,
    /// Reviewer identities in strictly ascending order.
    pub reviewer_ids: Vec<String>,
    /// Repository-relative paths every reviewer is limited to; empty means the full snapshot.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include_paths: Vec<String>,
    pub policy_id: String,
}

/// Ordered exact assignments for one review round and repository snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewPanelAssignments {
    pub version: u32,
    pub round_id: String,
    /// The snapshot's [`ReviewRepositorySnapshot::aggregate_sha256`].
    pub snapshot_sha256: String,
    pub assignments: Vec<ReviewAssignment>,
}

impl ReviewPanelAssignmentRequest {
    /// Materialize stable ordered assignments without runtime or persistence behavior.
    ///
    /// # Errors
    ///
    /// Returns an error for unsupported versions, malformed identities/paths/snapshot, fewer than
    /// two reviewers, excessive reviewers, reviewer identities not in strict unique order,
    /// excessive or duplicate paths, or a resulting assignment identity
    /// (`round_id:reviewer_id`) that is too long.
    pub fn materialize(&self) -> Result<ReviewPanelAssignments, AdversarialReviewValidationError> {
        if self.version != ADVERSARIAL_REVIEW_CONTRACT_VERSION {
            return Err(adversarial_review_error(
                "panel_assignment.version",
                "unsupported version",
            ));
        }
        validate_review_id("panel_assignment.round_id", &self.round_id)?;
        validate_review_id("panel_assignment.policy_id", &self.policy_id)?;
        self.snapshot.validate()?;
        if self.reviewer_ids.len() < 2 || self.reviewer_ids.len() > MAX_ADVERSARIAL_REVIEWERS {
            return Err(adversarial_review_error(
                "panel_assignment.reviewer_ids",
                format!("panel requires 2..={MAX_ADVERSARIAL_REVIEWERS} reviewers"),
            ));
        }
        if self.include_paths.len() > MAX_ADVERSARIAL_REVIEW_FINDINGS {
            return Err(adversarial_review_error(
                "panel_assignment.include_paths",
                "selected paths exceed the review bound",
            ));
        }
        let mut previous = None;
        for reviewer_id in &self.reviewer_ids {
            validate_review_id("panel_assignment.reviewer_ids", reviewer_id)?;
            if previous.is_some_and(|identity: &str| identity >= reviewer_id.as_str()) {
                return Err(adversarial_review_error(
                    "panel_assignment.reviewer_ids",
                    "reviewer identities must be strictly ordered and unique",
                ));
            }
            previous = Some(reviewer_id.as_str());
        }
        let mut paths = BTreeSet::new();
        for path in &self.include_paths {
            validate_review_path("panel_assignment.include_paths", path)?;
            if !paths.insert(path) {
                return Err(adversarial_review_error(
                    "panel_assignment.include_paths",
                    "selected paths must be unique",
                ));
            }
        }
        let assignments = self
            .reviewer_ids
            .iter()
            .map(|reviewer_id| ReviewAssignment {
                version: ADVERSARIAL_REVIEW_CONTRACT_VERSION,
                assignment_id: format!("{}:{reviewer_id}", self.round_id),
                reviewer_id: reviewer_id.clone(),
                snapshot: self.snapshot.clone(),
                include_paths: self.include_paths.clone(),
                policy_id: self.policy_id.clone(),
            })
            .collect::<Vec<_>>();
        for assignment in &assignments {
            assignment.validate()?;
        }
        Ok(ReviewPanelAssignments {
            version: ADVERSARIAL_REVIEW_CONTRACT_VERSION,
            round_id: self.round_id.clone(),
            snapshot_sha256: self.snapshot.aggregate_sha256.clone(),
            assignments,
        })
    }
}

impl ReviewAssignment {
    /// Validate assignment identity, exact snapshot binding, and selected paths.
    ///
    /// # Errors
    ///
    /// Returns an error for unsupported versions, malformed identities, excessive, duplicate or
    /// unconfined paths, or an invalid repository snapshot.
    pub fn validate(&self) -> Result<(), AdversarialReviewValidationError> {
        if self.version != ADVERSARIAL_REVIEW_CONTRACT_VERSION {
            return Err(adversarial_review_error(
                "assignment.version",
                "unsupported version",
            ));
        }
        validate_review_id("assignment.assignment_id", &self.assignment_id)?;
        validate_review_id("assignment.reviewer_id", &self.reviewer_id)?;
        validate_review_id("assignment.policy_id", &self.policy_id)?;
        self.snapshot.validate()?;
        if self.include_paths.len() > MAX_ADVERSARIAL_REVIEW_FINDINGS {
            return Err(adversarial_review_error(
                "assignment.include_paths",
                "selected paths exceed the review bound",
            ));
        }
        let mut paths = BTreeSet::new();
        for path in &self.include_paths {
            validate_review_path("assignment.include_paths", path)?;
            if !paths.insert(path) {
                return Err(adversarial_review_error(
                    "assignment.include_paths",
                    "selected paths must be unique",
                ));
            }
        }
        Ok(())
    }
}

/// Severity of one normalized review finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewFindingSeverity {
    Advisory,
    Minor,
    Major,
    Critical,
}

/// Reviewer's requested treatment before consensus disposition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewFindingDisposition {
    Required,
    Advisory,
}

/// Exact optional repository source range for one finding.
///
/// Lines and columns start at 1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewSourceRange {
    pub path: String,
    pub start_line: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_column: Option<u32>,
    pub end_line: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_column: Option<u32>,
}

impl ReviewSourceRange {
    fn validate(&self) -> Result<(), AdversarialReviewValidationError> {
        validate_review_path("finding.location.path", &self.path)?;
        if self.start_line == 0
            || self.end_line < self.start_line
            || self.start_column == Some(0)
            || self.end_column == Some(0)
            || (self.start_line == self.end_line
                && self
                    .start_column
                    .zip(self.end_column)
                    .is_some_and(|(start, end)| end < start))
        {
            return Err(adversarial_review_error(
                "finding.location",
                "source range is malformed or reversed",
            ));
        }
        Ok(())
    }
}

/// Stable snapshot-bound normalized review finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewFinding {
    pub version: u32,
    pub finding_id: String,
    /// [`ReviewRepositorySnapshot::aggregate_sha256`] of the snapshot the finding is about.
    pub snapshot_sha256: String,
    pub severity: ReviewFindingSeverity,
    pub disposition: ReviewFindingDisposition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<ReviewSourceRange>,
    pub title: String,
    pub evidence: String,
    pub remediation: String,
}

impl ReviewFinding {
    /// Validate one stable bounded snapshot-bound finding.
    ///
    /// # Errors
    ///
    /// Returns an error for unsupported versions, malformed identity/snapshot/range, or blank or
    /// oversized text.
    pub fn validate(&self) -> Result<(), AdversarialReviewValidationError> {
        if self.version != ADVERSARIAL_REVIEW_CONTRACT_VERSION {
            return Err(adversarial_review_error(
                "finding.version",
                "unsupported version",
            ));
        }
        validate_review_id("finding.finding_id", &self.finding_id)?;
        validate_sha256("finding.snapshot_sha256", &self.snapshot_sha256)?;
        if let Some(location) = &self.location {
            location.validate()?;
        }
        validate_review_text("finding.title", &self.title)?;
        validate_review_text("finding.evidence", &self.evidence)?;
        validate_review_text("finding.remediation", &self.remediation)
    }
}

/// Exact normalized model and tool facts recorded for one reviewer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewExecutionFacts {
    pub provider_id: String,
    pub model_id: String,
    pub agent_profile: String,
    /// Exact read-only tool identities available to this reviewer.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub tools: BTreeSet<String>,
}

impl ReviewExecutionFacts {
    fn validate(&self) -> Result<(), AdversarialReviewValidationError> {
        validate_review_id("report.execution.provider_id", &self.provider_id)?;
        validate_review_id("report.execution.model_id", &self.model_id)?;
        validate_review_id("report.execution.agent_profile", &self.agent_profile)?;
        if self.tools.len() > MAX_ADVERSARIAL_REVIEW_FACTS {
            return Err(adversarial_review_error(
                "report.execution.tools",
                "tool facts exceed the review bound",
            ));
        }
        for tool in &self.tools {
            validate_review_id("report.execution.tools", tool)?;
        }
        Ok(())
    }
}

/// One independent typed reviewer report for one exact assignment and snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewReport {
    pub version: u32,
    pub assignment_id: String,
    pub reviewer_id: String,
    /// [`ReviewRepositorySnapshot::aggregate_sha256`] of the reviewed snapshot.
    pub snapshot_sha256: String,
    pub execution: ReviewExecutionFacts,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<ReviewFinding>,
}

impl ReviewReport {
    /// Validate report identity, bounds, finding uniqueness, and exact snapshot binding.
    ///
    /// # Errors
    ///
    /// Returns an error for unsupported versions, malformed identities, facts or findings,
    /// excessive tools or findings, duplicate finding identities, or mixed snapshot identities.
    pub fn validate(&self) -> Result<(), AdversarialReviewValidationError> {
        if self.version != ADVERSARIAL_REVIEW_CONTRACT_VERSION {
            return Err(adversarial_review_error(
                "report.version",
                "unsupported version",
            ));
        }
        validate_review_id("report.assignment_id", &self.assignment_id)?;
        validate_review_id("report.reviewer_id", &self.reviewer_id)?;
        validate_sha256("report.snapshot_sha256", &self.snapshot_sha256)?;
        self.execution.validate()?;
        if self.findings.len() > MAX_ADVERSARIAL_REVIEW_FINDINGS {
            return Err(adversarial_review_error(
                "report.findings",
                "findings exceed the review bound",
            ));
        }
        let mut findings = BTreeMap::new();
        for finding in &self.findings {
            finding.validate()?;
            if finding.snapshot_sha256 != self.snapshot_sha256 {
                return Err(adversarial_review_error(
                    "report.findings.snapshot_sha256",
                    "every finding must bind to the report snapshot",
                ));
            }
            if findings.insert(&finding.finding_id, finding).is_some() {
                return Err(adversarial_review_error(
                    "report.findings.finding_id",
                    "finding identities must be unique",
                ));
            }
        }
        Ok(())
    }

    /// Validate this report against the exact assignment it answers.
    ///
    /// # Errors
    ///
    /// Returns an error when assignment/reviewer/snapshot facts differ or either contract is
    /// malformed.
    pub fn validate_against_assignment(
        &self,
        assignment: &ReviewAssignment,
    ) -> Result<(), AdversarialReviewValidationError> {
        self.validate()?;
        assignment.validate()?;
        if self.assignment_id != assignment.assignment_id
            || self.reviewer_id != assignment.reviewer_id
            || self.snapshot_sha256 != assignment.snapshot.aggregate_sha256
        {
            return Err(adversarial_review_error(
                "report.assignment",
                "report must exactly match its assignment, reviewer, and repository snapshot",
            ));
        }
        Ok(())
    }
}

/// Ordered independent reports for one exact repository snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewPanelResult {
    pub version: u32,
    /// [`ReviewRepositorySnapshot::aggregate_sha256`] of the reviewed snapshot.
    pub snapshot_sha256: String,
    /// Reports ordered by deterministic panel member identity.
    pub reports: Vec<ReviewReport>,
}

impl ReviewPanelResult {
    /// Validate bounded ordered unique reports and exact common snapshot binding.
    ///
    /// # Errors
    ///
    /// Returns an error for unsupported versions, a malformed snapshot digest or reports, fewer
    /// than two or too many reports, ordering/identity conflicts, or mixed snapshots.
    pub fn validate(&self) -> Result<(), AdversarialReviewValidationError> {
        if self.version != ADVERSARIAL_REVIEW_CONTRACT_VERSION {
            return Err(adversarial_review_error(
                "panel.version",
                "unsupported version",
            ));
        }
        validate_sha256("panel.snapshot_sha256", &self.snapshot_sha256)?;
        if self.reports.len() < 2 || self.reports.len() > MAX_ADVERSARIAL_REVIEWERS {
            return Err(adversarial_review_error(
                "panel.reports",
                format!("panel requires 2..={MAX_ADVERSARIAL_REVIEWERS} reports"),
            ));
        }
        let mut previous = None;
        let mut findings = BTreeMap::<&str, &ReviewFinding>::new();
        for report in &self.reports {
            report.validate()?;
            if report.snapshot_sha256 != self.snapshot_sha256 {
                return Err(adversarial_review_error(
                    "panel.reports.snapshot_sha256",
                    "every report must bind to the panel snapshot",
                ));
            }
            if previous.is_some_and(|identity: &str| identity >= report.reviewer_id.as_str()) {
                return Err(adversarial_review_error(
                    "panel.reports.reviewer_id",
                    "reports must be strictly ordered by unique reviewer identity",
                ));
            }
            for finding in &report.findings {
                if findings
                    .insert(&finding.finding_id, finding)
                    .is_some_and(|existing| existing != finding)
                {
                    return Err(adversarial_review_error(
                        "panel.reports.findings.finding_id",
                        "duplicate finding identities must have identical normalized payloads",
                    ));
                }
            }
            previous = Some(report.reviewer_id.as_str());
        }
        Ok(())
    }

    fn findings_by_id(&self) -> BTreeMap<&str, &ReviewFinding> {
        self.reports
            .iter()
            .flat_map(|report| &report.findings)
            .map(|finding| (finding.finding_id.as_str(), finding))
            .collect()
    }
}

/// Consensus treatment of one submitted finding identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewConsensusDisposition {
    Required,
    Advisory,
    Invalid,
    Duplicate,
}

/// One auditable consensus decision for a submitted finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewConsensusDecision {
    pub finding_id: String,
    pub disposition: ReviewConsensusDisposition,
    /// Canonical retained finding for required/advisory decisions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finding: Option<ReviewFinding>,
    /// Existing canonical finding identity for duplicate decisions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duplicate_of: Option<String>,
    pub rationale: String,
}

/// Complete bounded consensus over one exact panel result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewConsensus {
    pub version: u32,
    /// [`ReviewRepositorySnapshot::aggregate_sha256`] of the reviewed snapshot.
    pub snapshot_sha256: String,
    /// Decisions ordered by submitted finding identity.
    pub decisions: Vec<ReviewConsensusDecision>,
}

impl ReviewConsensus {
    /// Validate ordered decisions, disposition payloads, and snapshot binding.
    ///
    /// # Errors
    ///
    /// Returns an error for unsupported versions, a malformed snapshot digest, excessive,
    /// malformed, unordered or duplicate decisions, inconsistent disposition payloads, or mixed
    /// snapshot identities.
    pub fn validate(&self) -> Result<(), AdversarialReviewValidationError> {
        if self.version != ADVERSARIAL_REVIEW_CONTRACT_VERSION {
            return Err(adversarial_review_error(
                "consensus.version",
                "unsupported version",
            ));
        }
        validate_sha256("consensus.snapshot_sha256", &self.snapshot_sha256)?;
        if self.decisions.len() > MAX_ADVERSARIAL_REVIEW_FINDINGS {
            return Err(adversarial_review_error(
                "consensus.decisions",
                "decisions exceed the review bound",
            ));
        }
        let mut previous = None;
        for decision in &self.decisions {
            validate_review_id("consensus.decisions.finding_id", &decision.finding_id)?;
            validate_review_text("consensus.decisions.rationale", &decision.rationale)?;
            if previous.is_some_and(|identity: &str| identity >= decision.finding_id.as_str()) {
                return Err(adversarial_review_error(
                    "consensus.decisions.finding_id",
                    "decisions must be strictly ordered by unique finding identity",
                ));
            }
            match decision.disposition {
                ReviewConsensusDisposition::Required | ReviewConsensusDisposition::Advisory => {
                    let finding = decision.finding.as_ref().ok_or_else(|| {
                        adversarial_review_error(
                            "consensus.decisions.finding",
                            "retained decision requires the canonical finding",
                        )
                    })?;
                    finding.validate()?;
                    if finding.finding_id != decision.finding_id
                        || finding.snapshot_sha256 != self.snapshot_sha256
                        || decision.duplicate_of.is_some()
                    {
                        return Err(adversarial_review_error(
                            "consensus.decisions",
                            "retained decision payload is inconsistent",
                        ));
                    }
                }
                ReviewConsensusDisposition::Duplicate => {
                    if decision.finding.is_some()
                        || decision.duplicate_of.as_deref().is_none_or(|identity| {
                            identity == decision.finding_id
                                || validate_review_id("duplicate_of", identity).is_err()
                        })
                    {
                        return Err(adversarial_review_error(
                            "consensus.decisions.duplicate_of",
                            "duplicate decision requires one different canonical finding identity",
                        ));
                    }
                }
                ReviewConsensusDisposition::Invalid => {
                    if decision.finding.is_some() || decision.duplicate_of.is_some() {
                        return Err(adversarial_review_error(
                            "consensus.decisions",
                            "invalid decision cannot retain a finding or duplicate target",
                        ));
                    }
                }
            }
            previous = Some(decision.finding_id.as_str());
        }
        Ok(())
    }

    /// Validate consensus as a complete disposition of the exact panel findings.
    ///
    /// # Errors
    ///
    /// Returns an error when the consensus or panel is invalid or their snapshots differ, a panel
    /// finding is omitted, an unknown finding is introduced, a retained payload differs, a
    /// duplicate target is absent or itself a duplicate, or a required reviewer finding is not
    /// decided as required.
    pub fn validate_against_panel(
        &self,
        panel: &ReviewPanelResult,
    ) -> Result<(), AdversarialReviewValidationError> {
        self.validate()?;
        panel.validate()?;
        if self.snapshot_sha256 != panel.snapshot_sha256 {
            return Err(adversarial_review_error(
                "consensus.snapshot_sha256",
                "consensus must bind to the panel snapshot",
            ));
        }
        let findings = panel.findings_by_id();
        if self.decisions.len() != findings.len() {
            return Err(adversarial_review_error(
                "consensus.decisions",
                "consensus must disposition every distinct panel finding exactly once",
            ));
        }
        let decisions = self
            .decisions
            .iter()
            .map(|decision| (decision.finding_id.as_str(), decision))
            .collect::<BTreeMap<_, _>>();
        for (finding_id, finding) in findings {
            let decision = decisions.get(finding_id).ok_or_else(|| {
                adversarial_review_error(
                    "consensus.decisions",
                    "consensus omitted a submitted finding",
                )
            })?;
            if finding.disposition == ReviewFindingDisposition::Required
                && !matches!(decision.disposition, ReviewConsensusDisposition::Required)
            {
                return Err(adversarial_review_error(
                    "consensus.decisions.disposition",
                    "required reviewer findings must remain required unless separately adjudicated with an explicit supported proof contract",
                ));
            }
            if matches!(
                decision.disposition,
                ReviewConsensusDisposition::Required | ReviewConsensusDisposition::Advisory
            ) && decision.finding.as_ref() != Some(finding)
            {
                return Err(adversarial_review_error(
                    "consensus.decisions.finding",
                    "retained consensus finding must equal the normalized panel finding",
                ));
            }
            if let Some(duplicate_of) = &decision.duplicate_of {
                let Some(target) = decisions.get(duplicate_of.as_str()) else {
                    return Err(adversarial_review_error(
                        "consensus.decisions.duplicate_of",
                        "duplicate target must be another submitted finding",
                    ));
                };
                if matches!(target.disposition, ReviewConsensusDisposition::Duplicate) {
                    return Err(adversarial_review_error(
                        "consensus.decisions.duplicate_of",
                        "duplicate chains are prohibited",
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Terminal result of one bounded adversarial review round.
///
/// Each `snapshot_sha256` is the reviewed snapshot's
/// [`ReviewRepositorySnapshot::aggregate_sha256`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReviewRoundOutcome {
    Clean {
        version: u32,
        snapshot_sha256: String,
    },
    RemediationRequired {
        version: u32,
        snapshot_sha256: String,
        consensus: ReviewConsensus,
    },
    Exhausted {
        version: u32,
        snapshot_sha256: String,
        rounds: u32,
        consensus: ReviewConsensus,
    },
    Failed {
        version: u32,
        snapshot_sha256: String,
        message: String,
    },
    Cancelled {
        version: u32,
        snapshot_sha256: String,
    },
}

impl ReviewRoundOutcome {
    /// Validate one terminal review outcome and its exact snapshot binding.
    ///
    /// # Errors
    ///
    /// Returns an error for unsupported versions, malformed snapshots/messages, zero exhaustion
    /// rounds, or a consensus that is invalid or bound to another snapshot.
    pub fn validate(&self) -> Result<(), AdversarialReviewValidationError> {
        let (version, snapshot) = match self {
            Self::Clean {
                version,
                snapshot_sha256,
            }
            | Self::Cancelled {
                version,
                snapshot_sha256,
            } => (*version, snapshot_sha256),
            Self::RemediationRequired {
                version,
                snapshot_sha256,
                consensus,
            } => {
                consensus.validate()?;
                if consensus.snapshot_sha256 != *snapshot_sha256 {
                    return Err(adversarial_review_error(
                        "outcome.consensus.snapshot_sha256",
                        "consensus must bind to the outcome snapshot",
                    ));
                }
                (*version, snapshot_sha256)
            }
            Self::Exhausted {
                version,
                snapshot_sha256,
                rounds,
                consensus,
            } => {
                if *rounds == 0 {
                    return Err(adversarial_review_error(
                        "outcome.rounds",
                        "exhausted outcome requires at least one round",
                    ));
                }
                consensus.validate()?;
                if consensus.snapshot_sha256 != *snapshot_sha256 {
                    return Err(adversarial_review_error(
                        "outcome.consensus.snapshot_sha256",
                        "consensus must bind to the outcome snapshot",
                    ));
                }
                (*version, snapshot_sha256)
            }
            Self::Failed {
                version,
                snapshot_sha256,
                message,
            } => {
                validate_review_text("outcome.message", message)?;
                (*version, snapshot_sha256)
            }
        };
        if version != ADVERSARIAL_REVIEW_CONTRACT_VERSION {
            return Err(adversarial_review_error(
                "outcome.version",
                "unsupported version",
            ));
        }
        validate_sha256("outcome.snapshot_sha256", snapshot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presentation_state_saved_with_expanded_answers_still_loads() {
        let json = r#"{
            "schema_version": 1,
            "collapsed_threads": ["thread-1"],
            "expanded_answers": ["exchange-1", "exchange-2"],
            "hide_resolved_threads": true
        }"#;
        let state: ReviewPresentationState = serde_json::from_str(json).expect("loads");
        assert!(sorted_set::contains(&state.collapsed_threads, "thread-1"));
        assert!(state.hide_resolved_threads);
        let saved = serde_json::to_string(&state).expect("saves");
        assert!(!saved.contains("exchange-1"), "{saved}");
    }

    fn review_snapshot() -> ReviewRepositorySnapshot {
        ReviewRepositorySnapshot {
            version: ADVERSARIAL_REVIEW_CONTRACT_VERSION,
            repository_identity_sha256: "a".repeat(64),
            head_object_id: "0123456789abcdef".to_string(),
            aggregate_sha256: "b".repeat(64),
            project_instruction_fingerprint_sha256: "c".repeat(64),
        }
    }

    fn review_finding(id: &str) -> ReviewFinding {
        ReviewFinding {
            version: ADVERSARIAL_REVIEW_CONTRACT_VERSION,
            finding_id: id.to_string(),
            snapshot_sha256: "b".repeat(64),
            severity: ReviewFindingSeverity::Major,
            disposition: ReviewFindingDisposition::Required,
            location: Some(ReviewSourceRange {
                path: "src/lib.rs".to_string(),
                start_line: 10,
                start_column: Some(2),
                end_line: 12,
                end_column: Some(8),
            }),
            title: "Terminal state can reopen".to_string(),
            evidence: "A stale update overwrites the persisted terminal state.".to_string(),
            remediation: "Reject updates after the authoritative terminal transition.".to_string(),
        }
    }

    fn review_report(reviewer: &str, finding_id: &str) -> ReviewReport {
        ReviewReport {
            version: ADVERSARIAL_REVIEW_CONTRACT_VERSION,
            assignment_id: format!("assignment-{reviewer}"),
            reviewer_id: reviewer.to_string(),
            snapshot_sha256: "b".repeat(64),
            execution: ReviewExecutionFacts {
                provider_id: "provider".to_string(),
                model_id: "model".to_string(),
                agent_profile: "reviewer".to_string(),
                tools: BTreeSet::from(["filesystem.read".to_string()]),
            },
            findings: vec![review_finding(finding_id)],
        }
    }

    #[test]
    fn adversarial_review_contracts_validate_and_round_trip() {
        let assignment_request = ReviewPanelAssignmentRequest {
            version: ADVERSARIAL_REVIEW_CONTRACT_VERSION,
            round_id: "round-1".to_string(),
            snapshot: review_snapshot(),
            reviewer_ids: vec!["reviewer-a".to_string(), "reviewer-b".to_string()],
            include_paths: vec!["src/lib.rs".to_string()],
            policy_id: "strict".to_string(),
        };
        let assignments = assignment_request.materialize().expect("assignments");
        assert_eq!(assignments.assignments.len(), 2);
        assert_eq!(
            assignments.assignments[0].assignment_id,
            "round-1:reviewer-a"
        );
        assert_eq!(
            assignments.assignments[1].assignment_id,
            "round-1:reviewer-b"
        );

        let assignment = ReviewAssignment {
            version: ADVERSARIAL_REVIEW_CONTRACT_VERSION,
            assignment_id: "assignment-a".to_string(),
            reviewer_id: "reviewer-a".to_string(),
            snapshot: review_snapshot(),
            include_paths: vec!["src/lib.rs".to_string()],
            policy_id: "strict".to_string(),
        };
        assignment.validate().expect("assignment");

        let panel = ReviewPanelResult {
            version: ADVERSARIAL_REVIEW_CONTRACT_VERSION,
            snapshot_sha256: "b".repeat(64),
            reports: vec![
                review_report("reviewer-a", "finding-a"),
                review_report("reviewer-b", "finding-b"),
            ],
        };
        panel.validate().expect("panel");
        let encoded = serde_json::to_string(&panel).expect("serialize panel");
        assert_eq!(
            serde_json::from_str::<ReviewPanelResult>(&encoded).expect("deserialize panel"),
            panel
        );

        let findings = [review_finding("finding-a"), review_finding("finding-b")];
        let consensus = ReviewConsensus {
            version: ADVERSARIAL_REVIEW_CONTRACT_VERSION,
            snapshot_sha256: "b".repeat(64),
            decisions: findings
                .into_iter()
                .map(|finding| ReviewConsensusDecision {
                    finding_id: finding.finding_id.clone(),
                    disposition: ReviewConsensusDisposition::Required,
                    finding: Some(finding),
                    duplicate_of: None,
                    rationale: "The evidence demonstrates a correctness defect.".to_string(),
                })
                .collect(),
        };
        consensus.validate().expect("consensus");
        consensus
            .validate_against_panel(&panel)
            .expect("panel consensus");
        ReviewRoundOutcome::RemediationRequired {
            version: ADVERSARIAL_REVIEW_CONTRACT_VERSION,
            snapshot_sha256: "b".repeat(64),
            consensus,
        }
        .validate()
        .expect("outcome");
    }

    #[test]
    fn adversarial_review_contracts_reject_mixed_snapshot_and_conflicting_identity() {
        let mut report = review_report("reviewer-a", "finding-a");
        report.findings[0].snapshot_sha256 = "d".repeat(64);
        assert!(report.validate().is_err());

        let unordered = ReviewPanelAssignmentRequest {
            version: ADVERSARIAL_REVIEW_CONTRACT_VERSION,
            round_id: "round-1".to_string(),
            snapshot: review_snapshot(),
            reviewer_ids: vec!["reviewer-b".to_string(), "reviewer-a".to_string()],
            include_paths: Vec::new(),
            policy_id: "strict".to_string(),
        };
        assert!(unordered.materialize().is_err());

        let duplicate_report = review_report("reviewer-a", "finding-b");
        let panel = ReviewPanelResult {
            version: ADVERSARIAL_REVIEW_CONTRACT_VERSION,
            snapshot_sha256: "b".repeat(64),
            reports: vec![review_report("reviewer-a", "finding-a"), duplicate_report],
        };
        assert!(panel.validate().is_err());

        let decision = ReviewConsensusDecision {
            finding_id: "finding-a".to_string(),
            disposition: ReviewConsensusDisposition::Duplicate,
            finding: None,
            duplicate_of: Some("finding-a".to_string()),
            rationale: "duplicate".to_string(),
        };
        assert!(
            ReviewConsensus {
                version: ADVERSARIAL_REVIEW_CONTRACT_VERSION,
                snapshot_sha256: "b".repeat(64),
                decisions: vec![decision],
            }
            .validate()
            .is_err()
        );

        let panel = ReviewPanelResult {
            version: ADVERSARIAL_REVIEW_CONTRACT_VERSION,
            snapshot_sha256: "b".repeat(64),
            reports: vec![
                review_report("reviewer-a", "finding-a"),
                review_report("reviewer-b", "finding-b"),
            ],
        };
        let finding = review_finding("finding-a");
        let incomplete = ReviewConsensus {
            version: ADVERSARIAL_REVIEW_CONTRACT_VERSION,
            snapshot_sha256: "b".repeat(64),
            decisions: vec![ReviewConsensusDecision {
                finding_id: finding.finding_id.clone(),
                disposition: ReviewConsensusDisposition::Advisory,
                finding: Some(finding),
                duplicate_of: None,
                rationale: "downgraded".to_string(),
            }],
        };
        assert!(incomplete.validate_against_panel(&panel).is_err());
    }

    #[test]
    fn external_review_import_models_round_trip_json() {
        let response = ExternalReviewImportResponse {
            importer_id: "github_pr_review".to_string(),
            threads: vec![ExternalReviewThread {
                identity: ExternalReviewIdentity {
                    provider_id: "github".to_string(),
                    external_id: "thread-1".to_string(),
                    url: Some("https://github.com/owner/repo/pull/1#discussion_r1".to_string()),
                },
                state: ExternalReviewThreadState::Outdated,
                mapping: ExternalReviewAnchorMapping {
                    status: ExternalAnchorMappingStatus::Unmappable,
                    anchor: None,
                    message: Some("diff context is outdated".to_string()),
                },
                comments: vec![ExternalReviewComment {
                    identity: ExternalReviewIdentity {
                        provider_id: "github".to_string(),
                        external_id: "comment-1".to_string(),
                        url: None,
                    },
                    author: None,
                    author_label: Some("reviewer".to_string()),
                    body: "Please handle this case.".to_string(),
                    created_at_ms: Some(10),
                    updated_at_ms: Some(20),
                }],
            }],
            warnings: vec!["one thread was unmappable".to_string()],
        };

        let json = serde_json::to_string(&response).expect("serialize import response");
        let decoded: ExternalReviewImportResponse =
            serde_json::from_str(&json).expect("deserialize import response");

        assert_eq!(decoded, response);
    }

    #[test]
    fn review_ai_exchange_models_round_trip_json() {
        let exchange = ReviewAiExchange {
            schema_version: REVIEW_AI_EXCHANGE_SCHEMA_VERSION,
            exchange_id: "exchange-1".to_string(),
            anchor: DraftAnchor {
                group: None,
                kind: ReviewAnchorKind::Range,
                file_path: "src/lib.rs".to_string(),
                diff_row: 3,
                start_diff_row: Some(3),
                end_diff_row: Some(4),
                old_start: Some(2),
                old_end: Some(2),
                new_start: Some(3),
                new_end: Some(4),
                old_line: None,
                new_line: None,
                line_kind: ReviewLineKind::Added,
                is_file_anchor: false,
                surface_id: Some("surface-1".to_string()),
                source_id: Some("source-1".to_string()),
                head_oid: None,
                blob_oid: None,
                other_blob_oid: None,
                reply_to: None,
            },
            thread_id: None,
            question: "Why is this safe?".to_string(),
            session_id: Some("session-1".to_string()),
            status: ReviewAiExchangeStatus::Linked,
            error: None,
            created_at_ms: 10,
            updated_at_ms: 20,
        };

        let json = serde_json::to_string(&exchange).expect("serialize exchange");
        assert!(
            !json.contains("thread_id"),
            "an absent owner is omitted: {json}"
        );
        let round_trip: ReviewAiExchange =
            serde_json::from_str(&json).expect("deserialize exchange");
        assert_eq!(round_trip, exchange);

        let owned = ReviewAiExchange {
            thread_id: Some("remote:fake/repo#102\u{1}thread-1".to_string()),
            ..exchange
        };
        let json = serde_json::to_string(&owned).expect("serialize owned exchange");
        let round_trip: ReviewAiExchange =
            serde_json::from_str(&json).expect("deserialize owned exchange");
        assert_eq!(round_trip, owned);
        assert_eq!(
            serde_json::to_value(ReviewAiExchangeStatus::Failed).expect("status json"),
            serde_json::json!("failed")
        );
    }

    #[test]
    fn review_suggestion_models_round_trip_json() {
        let suggestion = ReviewSuggestion {
            suggestion_id: "suggestion-1".to_string(),
            anchor: DraftAnchor {
                group: None,
                kind: ReviewAnchorKind::Range,
                file_path: "src/lib.rs".to_string(),
                diff_row: 3,
                start_diff_row: Some(3),
                end_diff_row: Some(4),
                old_start: Some(2),
                old_end: Some(2),
                new_start: Some(3),
                new_end: Some(4),
                old_line: None,
                new_line: None,
                line_kind: ReviewLineKind::Added,
                is_file_anchor: false,
                surface_id: Some("surface-1".to_string()),
                source_id: Some("source-1".to_string()),
                head_oid: None,
                blob_oid: None,
                other_blob_oid: None,
                reply_to: None,
            },
            body: "Handle the error explicitly.".to_string(),
            session_id: Some("session-1".to_string()),
            status: ReviewSuggestionStatus::Rejected,
            rationale: Some("AI review".to_string()),
            created_at_ms: 10,
            updated_at_ms: 20,
        };

        let json = serde_json::to_string(&suggestion).expect("serialize suggestion");
        let decoded: ReviewSuggestion =
            serde_json::from_str(&json).expect("deserialize suggestion");

        assert_eq!(decoded, suggestion);
    }

    #[test]
    fn review_suggestion_status_uses_provider_neutral_wire_values() {
        assert_eq!(
            serde_json::to_string(&ReviewSuggestionStatus::Refining)
                .expect("serialize suggestion status"),
            "\"refining\""
        );
        assert_eq!(
            serde_json::from_str::<ReviewSuggestionStatus>("\"accepted\"")
                .expect("deserialize suggestion status"),
            ReviewSuggestionStatus::Accepted
        );
    }
}

#[cfg(test)]
mod workspace_compat_tests {
    use super::*;

    #[test]
    fn workspace_json_without_viewed_marks_or_presentation_reads_with_empty_fields() {
        let json = r#"{
            "id": "w", "title": "t", "repo_root": "/repo",
            "sources": [{"id": "s", "kind": {"kind": "working_tree_unstaged"}, "label": "u", "included": true}],
            "viewed_files": ["a.rs"]
        }"#;
        let workspace: ReviewWorkspace = serde_json::from_str(json).unwrap();
        assert!(workspace.group_viewed_marks.is_empty());
        assert!(sorted_set::contains(&workspace.viewed_files, "a.rs"));
        assert_eq!(workspace.viewed_marks, Vec::new());
        assert_eq!(workspace.reviewed_revisions, BTreeMap::new());
        assert!(workspace.presentation.is_none());
        let encoded = serde_json::to_value(&workspace).unwrap();
        assert_eq!(encoded["group_viewed_marks"], serde_json::json!({}));
        assert_eq!(encoded["viewed_marks"], serde_json::json!([]));
    }

    #[test]
    fn legacy_anchor_round_trips_without_group() {
        let mut anchor: DraftAnchor =
            serde_json::from_str(r#"{"file_path":"a.rs","diff_row":1,"line_kind":"added"}"#)
                .unwrap();
        assert!(anchor.group.is_none());
        assert!(
            serde_json::to_value(&anchor)
                .unwrap()
                .get("group")
                .is_none()
        );
        anchor.group = Some(ReviewGroupKey::Member {
            source_id: "source-1".into(),
            member: "8dfce61a83e6c65e7b4d6a5ce0aa59e84ee3acfb".into(),
        });
        let saved = serde_json::to_value(&anchor).unwrap();
        assert_eq!(
            serde_json::from_value::<DraftAnchor>(saved).unwrap(),
            anchor
        );
    }

    #[test]
    fn series_preference_round_trips_without_changing_legacy_stack_view() {
        let mut state: ReviewPresentationState =
            serde_json::from_str(r#"{"schema_version":2,"all_stack_layers":true}"#).unwrap();
        assert!(state.series_views.is_empty());
        state.series_views.insert(
            "source-1".into(),
            ReviewSeriesPresentation {
                view: ReviewSeriesView::Combined,
                last_member: Some("source-2".into()),
            },
        );
        let saved = serde_json::to_value(&state).unwrap();
        assert_eq!(saved["series_views"]["source-1"]["view"], "combined");
        let loaded: ReviewPresentationState = serde_json::from_value(saved).unwrap();
        assert_eq!(loaded, state);
        assert_eq!(loaded.stack_view(), ReviewStackView::AllLayers);
    }

    #[test]
    fn group_selectors_preserve_source_ids_and_member_boundaries() {
        let member = |source_id: &str, member: &str| {
            ReviewGroupKey::Member {
                source_id: source_id.into(),
                member: member.into(),
            }
            .selector()
        };
        assert_eq!(
            ReviewGroupKey::Standalone {
                source_id: "s".into()
            }
            .selector(),
            "s"
        );
        assert_eq!(
            ReviewGroupKey::Combined {
                source_id: "s".into()
            }
            .selector(),
            "series:combined:s"
        );
        assert_eq!(member("s", "a:b"), "series:member:1:s:a:b");
        assert_ne!(member("s", "a:b"), member("s:a", "b"));
    }

    #[test]
    fn labels_shorten_full_object_ids_only() {
        let oid = "8dfce61a83e6c65e7b4d6a5ce0aa59e84ee3acfb";
        let commits = ReviewSourceKind::Commits {
            revs: vec![oid.into(), "HEAD~1".into(), "abc1234".into()],
        };
        assert_eq!(commits.label(), "Commits 8dfce61 +2");
        let commit = ReviewSourceKind::Commit { rev: oid.into() };
        assert_eq!(commit.label(), "Commit 8dfce61");
        let range = ReviewSourceKind::CommitRange {
            base: "main".into(),
            head: oid.into(),
            merge_base: true,
        };
        assert_eq!(range.label(), "Range main...8dfce61");
        let branch = ReviewSourceKind::Commit {
            rev: "feature/abcdefabcdefabcdefabcdefabcdefabcdefabcd".into(),
        };
        assert!(branch.label().ends_with("abcd"));
    }

    #[test]
    fn new_source_kinds_round_trip_with_labels() {
        let kinds = [
            ReviewSourceKind::Commits {
                revs: vec!["a".into(), "b".into()],
            },
            ReviewSourceKind::PullRequest {
                provider: "github".into(),
                repository: "o/r".into(),
                number: 7,
            },
            ReviewSourceKind::StackLayer {
                provider: "github".into(),
                repository: "o/r".into(),
                number: 8,
            },
            ReviewSourceKind::Stack {
                provider: "github".into(),
                repository: "o/r".into(),
                top: 9,
            },
            ReviewSourceKind::CurrentBranch { base: None },
            ReviewSourceKind::CurrentBranch {
                base: Some("main".into()),
            },
        ];
        let labels: Vec<String> = kinds.iter().map(ReviewSourceKind::label).collect();
        assert_eq!(
            labels,
            [
                "Commits a +1",
                "Pull request o/r#7",
                "Stack layer o/r#8",
                "Stack o/r#9",
                "Current branch",
                "Current branch vs main"
            ]
        );
        for kind in kinds {
            let json = serde_json::to_string(&kind).unwrap();
            let decoded: ReviewSourceKind = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded, kind, "{json}");
        }
        assert_eq!(
            serde_json::to_string(&ReviewSourceKind::CurrentBranch { base: None }).unwrap(),
            r#"{"kind":"current_branch"}"#
        );
    }

    #[test]
    fn unknown_source_kind_is_preserved_verbatim() {
        let json = r#"{"kind":"future_kind","extra":{"n":1}}"#;
        let kind = stored_sources::kind(serde_json::from_str(json).unwrap());
        assert!(kind.is_unsupported());
        assert_eq!(kind.label(), "Unsupported source (future_kind)");
        let stored = format!(r#"[{{"id":"s","kind":{json},"label":"x","included":true}}]"#);
        let sources = stored_sources::from_str(&stored).unwrap();
        assert!(sources[0].kind.is_unsupported());
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(
                &stored_sources::to_string(&sources).unwrap()
            )
            .unwrap(),
            serde_json::from_str::<serde_json::Value>(&stored).unwrap()
        );
    }

    #[test]
    fn file_set_round_trips_and_an_older_build_preserves_it() {
        let kind = ReviewSourceKind::FileSet {
            include: vec![
                PathSelector::Folder {
                    path: "examples/hello-plugin".into(),
                },
                PathSelector::Glob {
                    pattern: "src/**/*.rs".into(),
                },
                PathSelector::FileRange {
                    path: "src/lib.rs".into(),
                    start: 10,
                    end: 40,
                },
            ],
            exclude: vec![PathSelector::Folder {
                path: "examples/hello-plugin/tmp".into(),
            }],
        };
        let json = serde_json::to_string(&kind).unwrap();
        assert_eq!(
            serde_json::from_str::<ReviewSourceKind>(&json).unwrap(),
            kind
        );
        assert_eq!(
            kind.label(),
            "Files: examples/hello-plugin/, src/**/*.rs +1 (1 excluded)"
        );
        let folder = ReviewSourceKind::FileSet {
            include: vec![PathSelector::Folder {
                path: "examples/hello-plugin".into(),
            }],
            exclude: Vec::new(),
        };
        assert_eq!(folder.label(), "Files in examples/hello-plugin/");
        assert_eq!(
            serde_json::to_string(&folder).unwrap(),
            r#"{"kind":"file_set","include":[{"kind":"folder","path":"examples/hello-plugin"}],"exclude":[]}"#
        );
        // A build that knows no selectors of a newer kind keeps the source unchanged.
        let newer = r#"{"kind":"file_set","include":[{"kind":"symbol","name":"f"}]}"#;
        let preserved = stored_sources::kind(serde_json::from_str(newer).unwrap());
        assert!(preserved.is_unsupported());
        assert!(
            matches!(&preserved, ReviewSourceKind::Unsupported { raw, .. } if *raw == serde_json::from_str::<serde_json::Value>(newer).unwrap())
        );
    }

    #[test]
    fn existing_source_kinds_keep_their_wire_format() {
        let kind = ReviewSourceKind::BranchCompare {
            base_branch: "a".into(),
            head_branch: "b".into(),
            merge_base: true,
        };
        assert_eq!(
            serde_json::to_string(&kind).unwrap(),
            r#"{"kind":"branch_compare","base_branch":"a","head_branch":"b","merge_base":true}"#
        );
        let defaulted: ReviewSourceKind = serde_json::from_str(
            r#"{"kind":"branch_compare","base_branch":"a","head_branch":"b"}"#,
        )
        .unwrap();
        assert_eq!(defaulted, kind);
    }

    #[test]
    fn panel_state_saved_in_cells_still_reads() {
        let legacy: ReviewPanelState = serde_json::from_str(
            r#"{"file_panel_visible":true,"file_panel_width":40,"threads_panel_visible":null,"threads_panel_size":12}"#,
        )
        .unwrap();
        assert_eq!(
            legacy,
            ReviewPanelState {
                file_panel_visible: Some(true),
                file_panel_width: Some(40),
                threads_panel_size: Some(12),
                ..ReviewPanelState::default()
            }
        );
        // Proportional state writes no cell counts.
        let proportional = ReviewPanelState {
            file_panel_share: Some(2_500),
            ..ReviewPanelState::default()
        };
        let json = serde_json::to_string(&proportional).unwrap();
        assert!(!json.contains("file_panel_width"), "{json}");
        assert_eq!(
            serde_json::from_str::<ReviewPanelState>(&json).unwrap(),
            proportional
        );
    }

    #[test]
    fn panel_state_of_every_schema_reads() {
        // Schema 1: shares per place and minimized flags.
        let v1: ReviewPanelState = serde_json::from_str(
            r#"{"file_panel_share":2500,"threads_bottom_share":3000,"file_panel_minimized":true}"#,
        )
        .unwrap();
        assert_eq!(v1.file_panel_share, Some(2_500));
        assert_eq!(v1.file_panel_minimized, Some(true));
        assert_eq!((v1.layout.as_ref(), v1.panel_save.as_ref()), (None, None));
        // Schema 2: a layout snapshot of places.
        let v2: ReviewPanelState =
            serde_json::from_str(r#"{"layout":{"root":{"Panel":"Review"},"minimized":[]}}"#)
                .unwrap();
        assert!(v2.layout.is_some() && v2.panel_save.is_none());
        // Schema 3: a layout save, kept as it is.
        let v3 = ReviewPanelState {
            panel_save: Some(serde_json::json!({"root": {"Panel": "Review"}, "kept_shown": []})),
            ..ReviewPanelState::default()
        };
        let json = serde_json::to_string(&v3).unwrap();
        assert_eq!(serde_json::from_str::<ReviewPanelState>(&json).unwrap(), v3);
        // A presentation state of schema 2 still reads.
        let presentation: ReviewPresentationState =
            serde_json::from_str(r#"{"schema_version":2,"panels":{"file_panel_visible":true}}"#)
                .unwrap();
        assert!(presentation.schema_version <= REVIEW_PRESENTATION_SCHEMA_VERSION);
        assert_eq!(presentation.panels.file_panel_visible, Some(true));
    }

    #[test]
    fn presentation_state_round_trips() {
        let state = ReviewPresentationState {
            scroll_anchor: Some(ReviewScrollAnchor {
                item: ReviewItemKey::Line {
                    source_id: "s".into(),
                    path: "a.rs".into(),
                    side: ReviewLineSide::New,
                    line: 12,
                    part: Some(1),
                },
                row_offset: 1,
            }),
            layout_mode: Some(ReviewLayoutMode::SideBySide),
            panels: ReviewPanelState {
                file_panel_visible: Some(true),
                threads_panel_visible: Some(false),
                file_panel_share: Some(2_500),
                threads_bottom_share: Some(3_000),
                ..ReviewPanelState::default()
            },
            expansions: vec![ReviewFileExpansion {
                source_id: "s".into(),
                path: "a.rs".into(),
                part: None,
                revealed_new_lines: vec![ReviewLineInterval { start: 1, end: 20 }],
            }],
            ..ReviewPresentationState::default()
        };
        let json = serde_json::to_string(&state).unwrap();
        assert_eq!(
            serde_json::from_str::<ReviewPresentationState>(&json).unwrap(),
            state
        );
    }
}
