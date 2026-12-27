//! Review operations for agents: what the code review plugin's tools read and change.
//!
//! An agent works on one review, found through the session's binding (a review app binds the
//! sessions it starts, see [`bcode_code_review_models::ReviewAssistantBinding`]) or named by a
//! saved review's id. [`ReviewTools::open`] loads it with the revisions its sources resolved to;
//! the other operations read it (summary, files, diffs, file content, threads) or change it
//! (draft comments, replies, resolution, viewed marks, suggestions) through the same store the
//! review app uses, so the app shows every change as if the reviewer had made it.
//!
//! Every read is bounded: file lists, diff lines, content lines, and thread bodies have limits,
//! thread listings and full threads fit [`MAX_THREADS_OUTPUT_BYTES`] (see [`fit`]), and the
//! result says when it was cut.
//!
//! Threads are the review's own (local drafts) and its pull requests' threads on their forge,
//! read from the snapshot the review app keeps of them (see [`pull_threads`]); the operations
//! that change threads change local ones only.

pub mod code;
pub mod create;
pub mod fit;
pub mod guide;
pub mod guide_pages;
pub mod guide_status;
pub mod manage;
pub mod offline;
pub mod pull_threads;
mod series;

pub use fit::MAX_THREADS_OUTPUT_BYTES;
pub use pull_threads::{PullThreadQuery, PullThreadView, PullThreadsView, ThreadOrigin};

use crate::data::DataError;
use crate::document::{AnchorTarget, REVIEW_LEVEL_PATH, target_of};
use crate::places::CurrentPlace;
use crate::store::StoreError;
use crate::viewed::{EntryIdentity, ViewedReset, ViewedState};
use crate::{ReviewData, ReviewStore};
use bcode_code_review_models::{
    DraftAnchor, DraftComment, GetReviewAssistantRequest, GetReviewConversationRequest,
    GetReviewWorkspaceRequest, ListDraftsRequest, ListReviewSuggestionsRequest,
    ListReviewWorkspacesRequest, PublishBundleRequest, PublishReviewRequest,
    ResolveReviewSourcesRequest, ResolveThreadRequest, ResolvedReviewStack, ResolvedSource,
    ResolvedSourceMode, ReviewAnchorKind, ReviewAssistantLookup, ReviewBlobLinesRequest,
    ReviewBlobRef, ReviewBlobSelector, ReviewContentPinRequest, ReviewConversationSnapshot,
    ReviewFileHunksRequest, ReviewFileStatus, ReviewIndexEntry, ReviewIndexRequest, ReviewLineKind,
    ReviewLineSide, ReviewPatchIdsRequest, ReviewPinnedLine, ReviewScope, ReviewSourceKind,
    ReviewSuggestion, ReviewSuggestionStatus, ReviewTarget, ReviewThreadKind, ReviewThreadSeverity,
    ReviewWorkspace, RevisionRef, SaveDraftRequest, SavePublishRecordRequest,
    SaveReviewSuggestionRequest, UpdateReviewWorkspaceRequest,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// Diff fingerprint and working-tree content id per `(source index, path)`.
type Fingerprints = BTreeMap<(usize, String), (Option<String>, Option<String>)>;

/// Files listed at most.
pub const MAX_FILES: usize = 2_000;
/// Diff lines returned at most by one call.
pub const MAX_DIFF_LINES: u32 = 2_000;
/// Diff lines returned when the caller does not say.
pub const DEFAULT_DIFF_LINES: u32 = 600;
/// Content lines returned at most by one call.
pub const MAX_CONTENT_LINES: u32 = 2_000;
/// Content lines returned when the caller does not say.
pub const DEFAULT_CONTENT_LINES: u32 = 400;
/// Threads listed at most.
pub const MAX_THREADS: usize = 200;
/// Bytes of one local comment or suggestion body a listing returns at most, and of a suggestion's
/// rationale when it is saved.
pub const MAX_BODY_BYTES: usize = 4 * 1024;
/// Bytes of a comment, reply, or suggestion an agent may write.
pub const MAX_WRITE_BYTES: usize = 64 * 1024;
/// Index entries read per source at most.
const MAX_INDEX_ENTRIES: usize = 20_000;

/// Error code: the session has no review and none was named.
pub const ERROR_NOT_BOUND: &str = "review_not_bound";
/// Error code: the named review, file, line, or thread does not exist.
pub const ERROR_NOT_FOUND: &str = "not_found";
/// Error code: the arguments cannot be used.
pub const ERROR_INVALID: &str = "invalid_arguments";
/// Error code: the permission rules do not let the caller read a file.
pub const ERROR_NOT_READABLE: &str = "not_readable";

/// Why a review tool called without `review` fails while the session's app shows no review.
pub const DETACHED_MESSAGE: &str = "no review is on screen; pass `review` with a saved review's \
id (code_review.list_reviews lists them)";

/// A failed review operation.
#[derive(Debug, thiserror::Error)]
pub enum AssistantError {
    /// The session is not bound to a review and no review was named.
    #[error("{0}")]
    NotBound(String),
    /// A named review, file, line, or thread does not exist.
    #[error("{0}")]
    NotFound(String),
    /// The arguments cannot be used.
    #[error("{0}")]
    Invalid(String),
    /// The operation is refused, with a code saying why (a guide grant that does not allow it).
    #[error("{message}")]
    Refused {
        /// Machine-readable code.
        code: &'static str,
        /// One actionable sentence.
        message: String,
    },
    /// Stored review state could not be read or written.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The repository could not be read.
    #[error(transparent)]
    Data(#[from] DataError),
}

impl AssistantError {
    /// Stable error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NotBound(_) => ERROR_NOT_BOUND,
            Self::NotFound(_) => ERROR_NOT_FOUND,
            Self::Invalid(_) => ERROR_INVALID,
            Self::Refused { code, .. } => code,
            Self::Store(_) => "store_failed",
            Self::Data(error) => error.code(),
        }
    }
}

/// Which review an operation acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewRef {
    /// The review a session is bound to.
    Session(String),
    /// A saved review, by id.
    Workspace(String),
}

/// A review opened for agent operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenReview {
    /// Repository root.
    pub repo_root: PathBuf,
    /// The review's workspace (with its current viewed state).
    pub workspace: ReviewWorkspace,
    /// Every group it resolved, in review order: each stack layer and whole-stack diff, and
    /// each member and combined diff of a commit series that resolves without replay (or
    /// that its view shows), whether or not the current view shows it.
    pub resolved: Vec<ResolvedSource>,
    /// Stacks its sources resolved into.
    pub stacks: Vec<ResolvedReviewStack>,
    /// The session the review was opened for, when it came from a binding.
    pub session_id: Option<String>,
    /// What the session's binding lets it change in a guided-review guide.
    pub guide_grant: Option<bcode_code_review_models::GuideGrant>,
    /// Commit series by source id: the commits sources that resolved to more than one
    /// distinct commit. The only source of series-ness for [`Self::group_key`].
    pub series: BTreeMap<String, crate::session::CommitSeriesState>,
    /// Groups of `resolved` the review's view leaves out: still addressable by selector, but
    /// not counted in totals or listed by default.
    pub hidden: std::collections::BTreeSet<bcode_code_review_models::ReviewGroupKey>,
}

/// What resolving a review's sources gives an [`OpenReview`].
struct Resolution {
    resolved: Vec<ResolvedSource>,
    stacks: Vec<ResolvedReviewStack>,
    series: BTreeMap<String, crate::session::CommitSeriesState>,
    hidden: std::collections::BTreeSet<bcode_code_review_models::ReviewGroupKey>,
}

impl OpenReview {
    /// Carry viewed marks saved before a commit source was a series into its groups (see
    /// [`crate::session::CommitSeriesState::adopt_legacy_marks`]).
    pub(crate) fn adopt_legacy_marks(&self, workspace: &mut ReviewWorkspace) {
        for state in self.series.values() {
            state.adopt_legacy_marks(workspace);
        }
    }

    /// Whether the review is unsaved.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        crate::scope::is_transient(&self.workspace)
    }

    fn scope(&self) -> (ReviewTarget, ReviewScope) {
        crate::scope::annotation_scope(&self.workspace)
    }

    /// The record the viewed state is stored in: the workspace itself, or for an unsaved review
    /// its viewed files and marks under its annotation scope id.
    fn viewed_record(&self) -> ReviewWorkspace {
        if !self.is_transient() {
            return self.workspace.clone();
        }
        ReviewWorkspace {
            id: crate::scope::annotation_workspace_id(&self.workspace),
            title: self.workspace.title.clone(),
            repo_root: self.workspace.repo_root.clone(),
            sources: self.workspace.sources.clone(),
            created_at_ms: None,
            updated_at_ms: None,
            viewed_files: self.workspace.viewed_files.clone(),
            archived_at_ms: None,
            viewed_marks: self.workspace.viewed_marks.clone(),
            group_viewed_marks: self.workspace.group_viewed_marks.clone(),
            viewed_threads: self.workspace.viewed_threads.clone(),
            reviewed_revisions: BTreeMap::new(),
            presentation: None,
            stack_snapshots: Vec::new(),
        }
    }
}

/// A saved review of the repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewListing {
    /// Review id (pass it as `review`).
    pub id: String,
    /// Title.
    pub title: String,
    /// Source labels.
    pub sources: Vec<String>,
    /// Viewed files.
    pub viewed_files: usize,
    /// Last update, in milliseconds since the Unix epoch.
    pub updated_at_ms: Option<u64>,
}

/// One source of a review summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSummary {
    /// Source id.
    pub id: String,
    /// Stable selector of the group (pass it as `source`).
    pub selector: String,
    /// Whether the review's current view shows the group; other groups are not counted in
    /// totals but stay addressable by their selector.
    pub active: bool,
    /// Label.
    pub label: String,
    /// Base side (`index`, `working_tree`, `empty_tree`, or a commit id).
    pub base: String,
    /// Head side.
    pub head: String,
    /// Whether the source shows files rather than a diff.
    pub browse: bool,
}

/// One stack of a review summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackSummary {
    /// Source id of the stack.
    pub source_id: String,
    /// Trunk branch.
    pub trunk: String,
    /// Layer labels from the trunk up.
    pub layers: Vec<String>,
}

/// What a review is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSummaryView {
    /// Review id (`None` while the review is unsaved).
    pub id: Option<String>,
    /// Title.
    pub title: String,
    /// Repository root.
    pub repo_root: PathBuf,
    /// Sources.
    pub sources: Vec<SourceSummary>,
    /// Stacks.
    pub stacks: Vec<StackSummary>,
    /// Changed files.
    pub files: usize,
    /// Added lines.
    pub additions: u64,
    /// Removed lines.
    pub deletions: u64,
    /// Files marked viewed.
    pub viewed: usize,
    /// Comment threads.
    pub threads: usize,
    /// Threads not resolved.
    pub open_threads: usize,
    /// Pull request threads (as the review app last read them).
    #[serde(default)]
    pub pull_request_threads: usize,
    /// Pull request threads not resolved.
    #[serde(default)]
    pub open_pull_request_threads: usize,
    /// Pending suggestions.
    pub suggestions: usize,
}

/// One file of a review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileView {
    /// Path.
    pub path: String,
    /// The path it was renamed from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    /// Status.
    pub status: ReviewFileStatus,
    /// Added lines.
    pub additions: u32,
    /// Removed lines.
    pub deletions: u32,
    /// Whether the reviewer marked it viewed (at its current content).
    pub viewed: bool,
    /// Its group's [`SourceSummary::selector`], when the review has several groups.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// A review's entries (with their source's index) and its cut-listing messages.
type Listed = (Vec<(usize, ReviewIndexEntry)>, Vec<String>);

/// Files of a review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilesView {
    /// Sources whose listing was cut to their file limit, and by how much (see
    /// [`bcode_code_review_models::listing_truncated_message`]). First, so a long answer cut to
    /// the output limit still says it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub truncated: Vec<String>,
    /// Files in review order.
    pub files: Vec<FileView>,
    /// Files left out by the limit.
    pub omitted: usize,
}

/// One group of a review in brief, for a writer to start reading it at once: its pull request
/// (for a stack layer) and its changed files with their sizes and where their hunks are.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupBrief {
    /// The selector the review tools take as `source` for this group.
    pub selector: String,
    /// The layer's pull request number, for a stack layer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub number: Option<u64>,
    /// The pull request's title, when the stack knows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The branch the changes come from, and the one they go into, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branches: Option<(String, String)>,
    /// Changed files in review order, at most the limit asked for.
    pub files: Vec<BriefFile>,
    /// Files left out by the limit.
    pub omitted: usize,
}

/// One changed file of a [`GroupBrief`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BriefFile {
    /// Path.
    pub path: String,
    /// The path it was renamed from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    /// Status.
    pub status: ReviewFileStatus,
    /// Added lines.
    pub additions: u32,
    /// Removed lines.
    pub deletions: u32,
    /// The first hunks as `+start,count heading` (new-side lines and the enclosing
    /// definition git names), at most the limit asked for.
    pub hunks: Vec<String>,
    /// Hunks left out by the limit.
    pub more_hunks: usize,
}

/// Which side of a diff a line number is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    /// The new side (added and unchanged lines).
    #[default]
    New,
    /// The old side (removed lines).
    Old,
}

/// A place in a review: the whole review, a file, or lines of a file.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Location {
    /// File path; the whole review when absent.
    #[serde(default)]
    pub path: Option<String>,
    /// First line; the whole file when absent.
    #[serde(default)]
    pub line: Option<u32>,
    /// Last line of a range; ignored without `line`.
    #[serde(default)]
    pub end_line: Option<u32>,
    /// Side the lines are on.
    #[serde(default)]
    pub side: Side,
    /// Source id, for a file in several sources.
    #[serde(default)]
    pub source: Option<String>,
}

/// A thread of a review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadView {
    /// Thread id.
    pub thread_id: String,
    /// Always [`ThreadOrigin::Local`].
    #[serde(default)]
    pub origin: ThreadOrigin,
    /// Where it is now (see [`location_label`]); its file when it is outdated.
    pub location: String,
    /// Where it was made, when that is another place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub made_at: Option<String>,
    /// Whether the commented lines changed since, or were not found for certain.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub outdated: bool,
    /// Whether the content it is about could not be read now: `location` is where it was made.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub place_unknown: bool,
    /// The commented lines as they were, for an outdated thread, marked as in a diff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original: Option<String>,
    /// Kind.
    pub kind: ReviewThreadKind,
    /// Severity.
    pub severity: ReviewThreadSeverity,
    /// Whether it is resolved.
    pub resolved: bool,
    /// Comment bodies, oldest first (the first and the latest when some are left out).
    pub comments: Vec<String>,
    /// Comments left out of `comments` (the oldest replies) to fit the output.
    #[serde(default, skip_serializing_if = "pull_threads::is_zero")]
    pub comments_omitted: usize,
}

/// A pending suggestion of a review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuggestionView {
    /// Suggestion id.
    pub suggestion_id: String,
    /// Where it is now; its file when it is outdated.
    pub location: String,
    /// Whether the lines it is about changed since, or were not found for certain.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub outdated: bool,
    /// Whether the content it is about could not be read now: `location` is where it was made.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub place_unknown: bool,
    /// Body.
    pub body: String,
}

/// Threads and pending suggestions of a review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadsView {
    /// Threads in creation order.
    pub threads: Vec<ThreadView>,
    /// Pending suggestions.
    pub suggestions: Vec<SuggestionView>,
    /// Threads left out (resolved ones when not asked for, and those past the limit or the
    /// output's size).
    pub omitted: usize,
    /// Pending suggestions left out (past the output's size).
    #[serde(default, skip_serializing_if = "pull_threads::is_zero")]
    pub suggestions_omitted: usize,
    /// The pull requests' threads on their forge.
    #[serde(default)]
    pub pull_request_threads: PullThreadsView,
}

/// One thread in full: a local one, or a pull request's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ThreadDetail {
    /// A pull request thread.
    PullRequest(Box<PullThreadView>),
    /// A local thread.
    Local(ThreadView),
}

/// A change an operation made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Written {
    /// What changed, in words.
    pub message: String,
    /// Thread id, for comments and resolutions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    /// Comment or suggestion id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

/// Review operations over the repository reads and the stored state of one configuration.
pub struct ReviewTools<'a> {
    data: &'a ReviewData,
    store: &'a ReviewStore,
    providers: Option<&'a crate::provider::ProviderRegistry>,
    readable: Option<&'a ReadCheck<'a>>,
}

/// Tells for each absolute path whether the caller may read it, or why nobody can say.
pub type ReadCheck<'a> = dyn Fn(&[PathBuf]) -> Result<Vec<bool>, String> + Sync + 'a;

/// Why a file is not read.
pub(crate) const NOT_READABLE: &str = "the permission rules do not let this call read this file";

/// Ask `check` about `files` of the repository at `root`; without a check every file may be read.
/// The answers have the order of `files`.
pub(crate) fn may_read(
    check: Option<&ReadCheck<'_>>,
    root: &Path,
    files: &[&str],
) -> Result<Vec<bool>, String> {
    let Some(check) = check.filter(|_| !files.is_empty()) else {
        return Ok(vec![true; files.len()]);
    };
    let paths: Vec<PathBuf> = files.iter().map(|file| root.join(file)).collect();
    let mut answers = check(&paths)?;
    // A file without an answer may not be read.
    answers.resize(files.len(), false);
    Ok(answers)
}

const fn not_readable(message: String) -> AssistantError {
    AssistantError::Refused {
        code: ERROR_NOT_READABLE,
        message,
    }
}

/// The repository path that `path` names in a review operation: without spaces around it and
/// without `./` before it.
#[must_use]
pub fn review_path(path: &str) -> &str {
    path.trim().trim_start_matches("./")
}

/// The binding of `session_id` to the review it shows.
fn shown_binding(
    store: &ReviewStore,
    repo_path: &Path,
    session_id: &str,
) -> Result<bcode_code_review_models::ReviewAssistantBinding, AssistantError> {
    let binding = store
        .assistant_binding(&GetReviewAssistantRequest {
            repo_path: repo_path.to_path_buf(),
            lookup: ReviewAssistantLookup::Session {
                session_id: session_id.to_owned(),
            },
        })?
        .binding
        .ok_or_else(|| {
            AssistantError::NotBound(
                "this session is not attached to a review; pass `review` with a saved \
                 review's id (code_review.list_reviews lists them)"
                    .to_owned(),
            )
        })?;
    if binding.is_detached() {
        return Err(AssistantError::NotBound(DETACHED_MESSAGE.to_owned()));
    }
    Ok(binding)
}

/// The file [`ReviewTools::publish`] of `review` with a built-in publisher is given when the
/// caller names none: `.bcode/reviews/<review>.<extension>` in the review's repository.
///
/// # Errors
///
/// * [`AssistantError::NotBound`] or [`AssistantError::NotFound`] when there is no such review.
/// * [`AssistantError::Store`] for an unknown publisher, or when stored state cannot be read.
pub fn default_publish_file(
    store: &ReviewStore,
    repo_path: &Path,
    review: &ReviewRef,
    publisher_id: &str,
) -> Result<crate::store::ConfinedFile, AssistantError> {
    let workspace = stored_workspace(store, repo_path, review)?;
    Ok(crate::store::default_publish_file(
        &workspace,
        publisher_id,
    )?)
}

/// The workspace that `review` names, as it is stored.
fn stored_workspace(
    store: &ReviewStore,
    repo_path: &Path,
    review: &ReviewRef,
) -> Result<ReviewWorkspace, AssistantError> {
    match review {
        ReviewRef::Session(session_id) => {
            Ok(shown_binding(store, repo_path, session_id)?.workspace)
        }
        ReviewRef::Workspace(id) => saved_review(store, repo_path, id),
    }
}

/// The saved review `id`.
fn saved_review(
    store: &ReviewStore,
    repo_path: &Path,
    id: &str,
) -> Result<ReviewWorkspace, AssistantError> {
    store
        .get_workspace(GetReviewWorkspaceRequest {
            repo_path: repo_path.display().to_string(),
            workspace_id: id.to_owned(),
        })?
        .workspace
        .ok_or_else(|| AssistantError::NotFound(format!("no saved review has id {id}")))
}

/// The root of the repository whose files the operations on `review` read, which may be another
/// one than that of `repo_path`.
///
/// # Errors
///
/// * [`AssistantError::NotBound`] or [`AssistantError::NotFound`] when there is no such review.
/// * [`AssistantError::Store`] when stored state cannot be read.
pub fn review_repository(
    store: &ReviewStore,
    repo_path: &Path,
    review: &ReviewRef,
) -> Result<PathBuf, AssistantError> {
    stored_workspace(store, repo_path, review).map(|workspace| PathBuf::from(workspace.repo_root))
}

/// The files that the diff of `entry` shows.
fn entry_files(entry: &ReviewIndexEntry) -> Vec<&str> {
    std::iter::once(entry.path.as_str())
        .chain(entry.old_path.as_deref())
        .collect()
}

impl<'a> ReviewTools<'a> {
    /// Operations reading with `data` and storing with `store`.
    pub const fn new(data: &'a ReviewData, store: &'a ReviewStore) -> Self {
        Self {
            data,
            store,
            providers: None,
            readable: None,
        }
    }

    /// Ask `readable` about each file, by its path in the review's repository, before its content
    /// is read or its matches are given. Without a check every file may be read.
    #[must_use]
    pub const fn with_read_check(mut self, readable: &'a ReadCheck<'a>) -> Self {
        self.readable = Some(readable);
        self
    }

    /// Refuse to read one of `files` for a caller who named `named` when the read check does
    /// not let them.
    fn check_read(
        &self,
        review: &OpenReview,
        named: &str,
        files: &[&str],
    ) -> Result<(), AssistantError> {
        let named = review_path(named);
        let answers = self.readable_files(review, files)?;
        files
            .iter()
            .zip(answers)
            .find(|(_, readable)| !readable)
            .map_or(Ok(()), |(file, _)| {
                Err(not_readable(if *file == named {
                    format!("{named}: {NOT_READABLE}")
                } else {
                    format!(
                        "{named} is also {file} in this review, which the permission rules do not \
                         let this call read"
                    )
                }))
            })
    }

    /// Which of the review's `files` the caller may read, in their order.
    fn readable_files(
        &self,
        review: &OpenReview,
        files: &[&str],
    ) -> Result<Vec<bool>, AssistantError> {
        may_read(self.readable, &review.repo_root, files).map_err(not_readable)
    }

    /// Drop the `items` whose file the caller may not read, asking once about all files.
    /// Returns how many files that were.
    fn retain_readable<T>(
        &self,
        review: &OpenReview,
        items: &mut Vec<T>,
        path: impl Fn(&T) -> &str,
    ) -> Result<usize, AssistantError> {
        let refused: BTreeSet<String> = {
            let files: Vec<&str> = items
                .iter()
                .map(&path)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let answers = self.readable_files(review, &files)?;
            files
                .iter()
                .zip(answers)
                .filter(|(_, readable)| !readable)
                .map(|(file, _)| (*file).to_owned())
                .collect()
        };
        items.retain(|item| !refused.contains(path(item)));
        Ok(refused.len())
    }

    /// Resolve saved reviews' pull request and stack sources also from what `providers`
    /// remember (see [`offline`]), besides the stacks the reviews last opened with.
    #[must_use]
    pub const fn with_providers(
        mut self,
        providers: &'a crate::provider::ProviderRegistry,
    ) -> Self {
        self.providers = Some(providers);
        self
    }

    /// Saved reviews of the repository at `repo_path`, most recently updated first.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Store`] when stored state cannot be read.
    pub fn list_reviews(&self, repo_path: &Path) -> Result<Vec<ReviewListing>, AssistantError> {
        let response = self.store.list_workspaces(&ListReviewWorkspacesRequest {
            repo_path: repo_path.display().to_string(),
            include_archived: false,
        })?;
        Ok(response
            .workspaces
            .into_iter()
            .map(|workspace| ReviewListing {
                id: workspace.id.clone(),
                title: workspace.title.clone(),
                sources: workspace
                    .sources
                    .iter()
                    .map(|source| source.label.clone())
                    .collect(),
                viewed_files: workspace.viewed_files.len(),
                updated_at_ms: workspace.updated_at_ms,
            })
            .collect())
    }

    /// Open `review` of the repository at `repo_path`.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::NotBound`] when a session has no binding, or its binding is
    ///   detached (its app shows no review; see [`DETACHED_MESSAGE`]).
    /// * [`AssistantError::NotFound`] when a named review does not exist.
    /// * [`AssistantError::Invalid`] when the review's sources do not resolve, such as pull
    ///   requests that cannot be resolved from what is known locally.
    /// * [`AssistantError::Store`] / [`AssistantError::Data`] when state or the repository
    ///   cannot be read.
    pub fn open(
        &mut self,
        repo_path: &Path,
        review: &ReviewRef,
    ) -> Result<OpenReview, AssistantError> {
        self.open_with_series(repo_path, review, None)
    }

    /// Open a review with a request-local grouping for one canonical series. The override
    /// is used only for resolution, never written into the saved workspace or binding.
    ///
    /// # Errors
    /// Returns the same errors as [`Self::open`], or an invalid series or member diagnostic.
    pub fn open_with_series(
        &mut self,
        repo_path: &Path,
        review: &ReviewRef,
        selection: Option<(&str, bcode_code_review_models::ReviewSeriesPresentation)>,
    ) -> Result<OpenReview, AssistantError> {
        let (mut workspace, resolved, stacks, session_id, guide_grant) = match review {
            ReviewRef::Session(session_id) => {
                let binding = shown_binding(self.store, repo_path, session_id)?;
                (
                    binding.workspace,
                    binding.resolved,
                    binding.stacks.to_stacks(),
                    Some(session_id.clone()),
                    binding.guide_grant,
                )
            }
            ReviewRef::Workspace(id) => {
                let workspace = saved_review(self.store, repo_path, id)?;
                (workspace, Vec::new(), Vec::new(), None, None)
            }
        };
        // Durable reviews are read again (their viewed state may have changed); unsaved ones
        // keep their viewed state under their annotation scope id.
        let stored_id = crate::scope::annotation_workspace_id(&workspace);
        if let Some(stored) = self.saved(repo_path, &stored_id)? {
            if crate::scope::is_transient(&workspace) {
                workspace.viewed_files = stored.viewed_files;
                workspace.viewed_marks = stored.viewed_marks;
                workspace.group_viewed_marks = stored.group_viewed_marks;
            } else {
                workspace = stored;
            }
        }
        if selection.is_some() && session_id.is_some() && !resolved.is_empty() {
            return Err(AssistantError::Invalid("the attached session uses the on-screen grouping; use set_comparison, or name the saved review for a request-local grouping".into()));
        }
        let requested = selection
            .map(|(series, preference)| Self::series_projection(&workspace, series, preference))
            .transpose()?;
        let projection = requested.as_ref().unwrap_or(&workspace);
        let resolution = if resolved.is_empty() || requested.is_some() {
            self.resolve_sources(projection)?
        } else {
            self.complete_binding(projection, &resolved, stacks)
        };
        for state in resolution.series.values() {
            state.adopt_legacy_marks(&mut workspace);
        }
        Ok(OpenReview {
            repo_root: std::path::PathBuf::from(&workspace.repo_root),
            workspace,
            resolved: resolution.resolved,
            stacks: resolution.stacks,
            session_id,
            guide_grant,
            series: resolution.series,
            hidden: resolution.hidden,
        })
    }

    fn series_projection(
        workspace: &ReviewWorkspace,
        series: &str,
        preference: bcode_code_review_models::ReviewSeriesPresentation,
    ) -> Result<ReviewWorkspace, AssistantError> {
        let source = workspace
            .sources
            .iter()
            .find(|source| source.id == series && source.included)
            .ok_or_else(|| AssistantError::Invalid(format!("unknown series {series}")))?;
        if !crate::session::may_be_commit_series(source) && !series::is_stack(source) {
            return Err(AssistantError::Invalid(format!("{series} is not a series")));
        }
        let owner = match &source.kind {
            ReviewSourceKind::StackLayer { provider, repository, .. } => workspace.sources.iter().filter(|s| s.included)
                .find(|s| matches!(&s.kind, ReviewSourceKind::Stack { provider: p, repository: r, .. } if p == provider && r == repository))
                .or_else(|| workspace.sources.iter().filter(|s| s.included).find(|s| matches!(&s.kind, ReviewSourceKind::StackLayer { provider: p, repository: r, .. } if p == provider && r == repository)))
                .unwrap_or(source),
            _ => source,
        };
        let mut requested = workspace.clone();
        requested
            .presentation
            .get_or_insert_with(Default::default)
            .series_views
            .insert(owner.id.clone(), preference);
        Ok(requested)
    }

    /// The guide grant `session_id`'s binding records, whether or not the binding shows a
    /// review: a review opened by name for a session is still written under its grant.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Store`] when the binding cannot be read.
    pub fn session_grant(
        &self,
        repo_path: &Path,
        session_id: &str,
    ) -> Result<Option<bcode_code_review_models::GuideGrant>, AssistantError> {
        Ok(self
            .store
            .assistant_binding(&GetReviewAssistantRequest {
                repo_path: repo_path.to_path_buf(),
                lookup: ReviewAssistantLookup::Session {
                    session_id: session_id.to_owned(),
                },
            })?
            .binding
            .and_then(|binding| binding.guide_grant))
    }

    fn saved(&self, repo_path: &Path, id: &str) -> Result<Option<ReviewWorkspace>, AssistantError> {
        Ok(self
            .store
            .get_workspace(GetReviewWorkspaceRequest {
                repo_path: repo_path.display().to_string(),
                workspace_id: id.to_owned(),
            })?
            .workspace)
    }

    /// Resolve every included source of `workspace` into all the groups the assistant can
    /// address, and the groups its view leaves out.
    fn resolve_sources(&self, workspace: &ReviewWorkspace) -> Result<Resolution, AssistantError> {
        let needs_provider = workspace.sources.iter().any(|source| {
            source.included && bcode_code_review_models::source_kind_requires_provider(&source.kind)
        });
        let provider_resolutions = if needs_provider {
            offline::resolutions(workspace, self.providers)
        } else {
            Vec::new()
        };
        let response = self.data.resolve_sources(&ResolveReviewSourcesRequest {
            browse: Self::browse_options(workspace),
            repo_path: workspace.repo_root.clone(),
            sources: workspace
                .sources
                .iter()
                .filter(|source| !crate::session::may_be_commit_series(source))
                .cloned()
                .collect(),
            provider_resolutions,
        })?;
        if needs_provider
            && let Some(diagnostic) = response.diagnostics.iter().find(|diagnostic| {
                diagnostic.severity
                    == bcode_code_review_models::ReviewSourceDiagnosticSeverity::Error
            })
        {
            return Err(AssistantError::Invalid(format!(
                "this review's pull requests cannot be resolved from what is known locally ({}); \
                 open it in the review app once (bcode.code-review.open_review) so its pull \
                 requests are fetched",
                diagnostic.message
            )));
        }
        let mut resolution = Resolution {
            resolved: Vec::new(),
            stacks: response.stacks,
            series: BTreeMap::new(),
            hidden: std::collections::BTreeSet::new(),
        };
        for source in workspace.sources.iter().filter(|source| source.included) {
            if crate::session::may_be_commit_series(source) {
                self.add_commit_series(workspace, source, &mut resolution, None)?;
            } else {
                resolution.resolved.extend(
                    response
                        .sources
                        .iter()
                        .filter(|part| part.source_id == source.id)
                        .cloned(),
                );
            }
        }
        if resolution.resolved.is_empty()
            && let Some(diagnostic) = response.diagnostics.first()
        {
            return Err(AssistantError::Invalid(format!(
                "the review's sources do not resolve: {}",
                diagnostic.message
            )));
        }
        resolution
            .hidden
            .extend(series::stack_hidden(workspace, &resolution.resolved));
        Ok(resolution)
    }

    /// Ignored files are listed as the review lists them in the app.
    fn browse_options(workspace: &ReviewWorkspace) -> bcode_code_review_models::BrowseOptions {
        bcode_code_review_models::BrowseOptions {
            include_ignored: workspace
                .presentation
                .as_ref()
                .and_then(|presentation| presentation.show_ignored)
                .unwrap_or(false),
            ..bcode_code_review_models::BrowseOptions::default()
        }
    }

    /// Resolve one commits source with the shared series policy
    /// ([`crate::session::resolve_commit_series`]) and add its groups. With `bound`, groups the
    /// binding already pinned are kept as they are and only the others are added.
    fn add_commit_series(
        &self,
        workspace: &ReviewWorkspace,
        source: &bcode_code_review_models::ReviewSource,
        resolution: &mut Resolution,
        bound: Option<&[ResolvedSource]>,
    ) -> Result<(), AssistantError> {
        let saved = workspace
            .presentation
            .as_ref()
            .and_then(|state| state.series_views.get(&source.id));
        let resolved = crate::session::resolve_commit_series(
            self.data,
            std::path::Path::new(&workspace.repo_root),
            source,
            saved,
        )?;
        let (groups, hidden) = series::commit_groups(&resolved);
        if let Some(state) = resolved.state {
            resolution.series.insert(source.id.clone(), state);
        }
        resolution.hidden.extend(hidden);
        let key = |group: &ResolvedSource| {
            bcode_code_review_models::ReviewGroupKey::for_resolved(
                group,
                resolution.series.contains_key(&group.source_id),
            )
        };
        let pinned: std::collections::BTreeSet<_> = bound
            .unwrap_or_default()
            .iter()
            .filter(|group| group.source_id == source.id)
            .map(key)
            .collect();
        let missing: Vec<ResolvedSource> = groups
            .into_iter()
            .filter(|group| !pinned.contains(&key(group)))
            .collect();
        resolution.resolved.extend(missing);
        Ok(())
    }

    /// A binding's pinned groups, completed with the groups the review can also address but
    /// the binding did not record (commit series members and combined diffs, stack layers or
    /// whole-stack diffs the view left out). Completion is best effort: a source that cannot
    /// be resolved now keeps only what the binding recorded.
    fn complete_binding(
        &self,
        workspace: &ReviewWorkspace,
        bound: &[ResolvedSource],
        stacks: Vec<ResolvedReviewStack>,
    ) -> Resolution {
        let mut resolution = Resolution {
            resolved: bound.to_vec(),
            stacks,
            series: BTreeMap::new(),
            hidden: std::collections::BTreeSet::new(),
        };
        for source in workspace.sources.iter().filter(|source| source.included) {
            if crate::session::may_be_commit_series(source) {
                // An unresolvable selection keeps the binding's groups, as standalone ones.
                let _ = self.add_commit_series(workspace, source, &mut resolution, Some(bound));
            }
        }
        let missing: Vec<_> = workspace
            .sources
            .iter()
            .filter(|source| source.included && series::is_stack(source))
            .filter(|source| !bound.iter().any(|group| group.source_id == source.id))
            .cloned()
            .collect();
        if !missing.is_empty() {
            let provider_resolutions = offline::resolutions(workspace, self.providers);
            if let Ok(response) = self.data.resolve_sources(&ResolveReviewSourcesRequest {
                browse: Self::browse_options(workspace),
                repo_path: workspace.repo_root.clone(),
                sources: missing,
                provider_resolutions,
            }) {
                resolution.resolved.extend(response.sources);
                for stack in response.stacks {
                    if !resolution
                        .stacks
                        .iter()
                        .any(|known| known.source_id == stack.source_id)
                    {
                        resolution.stacks.push(stack);
                    }
                }
            }
        }
        resolution
            .hidden
            .extend(series::stack_hidden(workspace, &resolution.resolved));
        resolution
    }

    /// Index entries of every active group, in review order, with their group's index.
    fn entries(
        &self,
        review: &OpenReview,
    ) -> Result<Vec<(usize, ReviewIndexEntry)>, AssistantError> {
        self.listed(review).map(|(entries, _)| entries)
    }

    /// [`Self::entries`], and what each group cut to its file limit says.
    fn listed(&self, review: &OpenReview) -> Result<Listed, AssistantError> {
        self.listed_where(review, |index| review.is_active(index))
    }

    /// Index entries of the groups whose index `wanted` accepts, active or not.
    fn entries_where(
        &self,
        review: &OpenReview,
        wanted: impl Fn(usize) -> bool,
    ) -> Result<Vec<(usize, ReviewIndexEntry)>, AssistantError> {
        self.listed_where(review, wanted)
            .map(|(entries, _)| entries)
    }

    fn listed_where(
        &self,
        review: &OpenReview,
        wanted: impl Fn(usize) -> bool,
    ) -> Result<Listed, AssistantError> {
        let mut entries = Vec::new();
        let mut truncated = Vec::new();
        for (index, source) in review.resolved.iter().enumerate() {
            if !wanted(index) {
                continue;
            }
            let mut cursor = None;
            let mut read = 0;
            loop {
                let page = self.data.index_get(&ReviewIndexRequest {
                    repo_path: review.repo_root.display().to_string(),
                    source: source.clone(),
                    cursor: cursor.take(),
                    limit: None,
                })?;
                if read == 0
                    && let Some(total) = page.untruncated_entries
                {
                    let label = review
                        .workspace
                        .sources
                        .iter()
                        .find(|candidate| candidate.id == source.source_id)
                        .map_or(source.source_id.as_str(), |candidate| {
                            candidate.label.as_str()
                        });
                    truncated.push(bcode_code_review_models::listing_truncated_message(
                        label,
                        total,
                        page.total_entries,
                    ));
                }
                read += page.entries.len();
                entries.extend(page.entries.into_iter().map(|entry| (index, entry)));
                match page.next_cursor {
                    Some(next) if read < MAX_INDEX_ENTRIES => cursor = Some(next),
                    _ => break,
                }
            }
        }
        Ok((entries, truncated))
    }

    /// What `review` is: its sources, size, and annotation counts.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Store`] / [`AssistantError::Data`] when state or the repository
    ///   cannot be read.
    pub fn summary(
        &mut self,
        review: &OpenReview,
        reset: ViewedReset,
    ) -> Result<ReviewSummaryView, AssistantError> {
        let entries = self.entries(review)?;
        let threads = self.threads(
            review,
            &PullThreadQuery {
                include_resolved: true,
                ..PullThreadQuery::default()
            },
        )?;
        let pull_threads = self.conversation(review)?;
        let pull_threads = pull_threads
            .as_ref()
            .map_or(&[][..], |snapshot| snapshot.threads.as_slice());
        let sources = review
            .resolved
            .iter()
            .enumerate()
            .map(|(index, source)| SourceSummary {
                id: source.source_id.clone(),
                selector: review.group_key(source).selector(),
                active: review.is_active(index),
                label: review
                    .workspace
                    .sources
                    .iter()
                    .find(|candidate| candidate.id == source.source_id)
                    .map_or_else(
                        || source.source_id.clone(),
                        |candidate| candidate.label.clone(),
                    ),
                base: revision_label(&source.base),
                head: revision_label(&source.head),
                browse: source.mode == ResolvedSourceMode::Browse,
            })
            .collect();
        let stacks = review
            .stacks
            .iter()
            .map(|stack| StackSummary {
                source_id: stack.source_id.clone(),
                trunk: stack.trunk.clone(),
                layers: stack
                    .layers
                    .iter()
                    .map(|layer| format!("#{} {}", layer.number, layer.title))
                    .collect(),
            })
            .collect();
        Ok(ReviewSummaryView {
            id: (!review.is_transient()).then(|| review.workspace.id.clone()),
            title: review.workspace.title.clone(),
            repo_root: review.repo_root.clone(),
            sources,
            stacks,
            files: entries.len(),
            additions: entries
                .iter()
                .map(|(_, entry)| u64::from(entry.additions))
                .sum(),
            deletions: entries
                .iter()
                .map(|(_, entry)| u64::from(entry.deletions))
                .sum(),
            viewed: self
                .viewed_flags(review, &entries, reset)
                .into_iter()
                .filter(|viewed| *viewed)
                .count(),
            open_threads: threads
                .threads
                .iter()
                .filter(|thread| !thread.resolved)
                .count(),
            threads: threads.threads.len() + threads.omitted,
            pull_request_threads: pull_threads.len(),
            open_pull_request_threads: pull_threads
                .iter()
                .filter(|record| !record.thread.resolved)
                .count(),
            suggestions: threads.suggestions.len(),
        })
    }

    /// Files of `review` with their status and viewed state.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Data`] when the repository cannot be read.
    pub fn files(
        &mut self,
        review: &OpenReview,
        reset: ViewedReset,
    ) -> Result<FilesView, AssistantError> {
        self.files_in(review, None, reset)
    }

    /// Files of `review` (only the group `source` names, shown or not, when given) with their
    /// status and viewed state.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::NotFound`] when `source` names no group of the review.
    /// * [`AssistantError::Data`] when the repository cannot be read.
    pub fn files_in(
        &mut self,
        review: &OpenReview,
        source: Option<&str>,
        reset: ViewedReset,
    ) -> Result<FilesView, AssistantError> {
        let (entries, truncated) = match source.map(str::trim).filter(|name| !name.is_empty()) {
            Some(name) => {
                let groups = review.narrow(
                    (0..review.resolved.len())
                        .filter(|&index| review.matches_selector(&review.resolved[index], name))
                        .collect(),
                    name,
                );
                if groups.is_empty() {
                    return Err(AssistantError::NotFound(format!(
                        "no group of this review is {name:?}; code_review.summary lists the sources and their selectors"
                    )));
                }
                self.listed_where(review, |index| groups.contains(&index))?
            }
            None => self.listed(review)?,
        };
        let several = (0..review.resolved.len())
            .filter(|&index| review.is_active(index))
            .nth(1)
            .is_some();
        let omitted = entries.len().saturating_sub(MAX_FILES);
        let shown = &entries[..entries.len().min(MAX_FILES)];
        let viewed = self.viewed_flags(review, shown, reset);
        let files = shown
            .iter()
            .zip(viewed)
            .map(|((source, entry), viewed)| FileView {
                path: entry.path.clone(),
                old_path: entry.old_path.clone().filter(|old| old != &entry.path),
                status: entry.status,
                additions: entry.additions,
                deletions: entry.deletions,
                viewed,
                source: (several
                    || review.group_key(&review.resolved[*source]).selector()
                        != review.resolved[*source].source_id)
                    .then(|| review.group_key(&review.resolved[*source]).selector()),
            })
            .collect();
        Ok(FilesView {
            truncated,
            files,
            omitted,
        })
    }

    /// The group `source` names (every active group without one) in brief, only the files at or
    /// under `paths` when not empty: at most `max_files` files, each with at most `max_hunks`
    /// hunk headings.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::NotFound`] when `source` names no group of the review.
    /// * [`AssistantError::Data`] when the repository cannot be read.
    pub fn group_brief(
        &self,
        review: &OpenReview,
        source: Option<&str>,
        paths: &[String],
        (max_files, max_hunks): (usize, usize),
    ) -> Result<GroupBrief, AssistantError> {
        let name = source.map(str::trim).filter(|name| !name.is_empty());
        let groups: Vec<usize> = name.map_or_else(
            || {
                (0..review.resolved.len())
                    .filter(|&index| review.is_active(index))
                    .collect()
            },
            |name| {
                review.narrow(
                    (0..review.resolved.len())
                        .filter(|&index| review.matches_selector(&review.resolved[index], name))
                        .collect(),
                    name,
                )
            },
        );
        if let (Some(name), true) = (name, groups.is_empty()) {
            return Err(AssistantError::NotFound(format!(
                "no group of this review is {name:?}"
            )));
        }
        let mut entries = self.entries_where(review, |index| groups.contains(&index))?;
        if !paths.is_empty() {
            entries.retain(|(_, entry)| {
                paths.iter().any(|path| {
                    entry.path == *path
                        || entry
                            .path
                            .strip_prefix(path.trim_end_matches('/'))
                            .is_some_and(|rest| rest.starts_with('/'))
                })
            });
        }
        let mut brief = GroupBrief {
            selector: groups
                .first()
                .map_or_default(|&index| review.group_key(&review.resolved[index]).selector()),
            omitted: entries.len().saturating_sub(max_files),
            ..GroupBrief::default()
        };
        if let (Some(&index), true) = (groups.first(), groups.len() == 1) {
            let source_id = &review.resolved[index].source_id;
            let number = review
                .workspace
                .sources
                .iter()
                .find(|candidate| candidate.id == *source_id)
                .and_then(|candidate| match &candidate.kind {
                    ReviewSourceKind::StackLayer { number, .. } => Some(*number),
                    _ => None,
                });
            if let Some(number) = number {
                brief.number = Some(number);
                if let Some(layer) = review
                    .stacks
                    .iter()
                    .flat_map(|stack| &stack.layers)
                    .find(|layer| layer.number == number)
                {
                    brief.title = Some(layer.title.clone());
                    brief.branches = Some((layer.head_branch.clone(), layer.base_branch.clone()));
                }
            }
        }
        for (index, entry) in entries.into_iter().take(max_files) {
            let resolved = &review.resolved[index];
            let mut file = BriefFile {
                path: entry.path.clone(),
                old_path: entry.old_path.clone().filter(|old| *old != entry.path),
                status: entry.status,
                additions: entry.additions,
                deletions: entry.deletions,
                hunks: Vec::new(),
                more_hunks: 0,
            };
            if max_hunks > 0 && resolved.mode != ResolvedSourceMode::Browse {
                (file.hunks, file.more_hunks) =
                    self.hunk_headings(review, resolved, &entry, max_hunks);
            }
            brief.files.push(file);
        }
        Ok(brief)
    }

    /// The first `max` hunks of `entry` as `+start,count heading`, and how many more it has;
    /// none when its hunks cannot be read (a brief does without them).
    fn hunk_headings(
        &self,
        review: &OpenReview,
        resolved: &ResolvedSource,
        entry: &ReviewIndexEntry,
        max: usize,
    ) -> (Vec<String>, usize) {
        // Headings only matter here; a hunk is listed whatever its size.
        let Ok(hunks) = self.data.file_hunks_get(&ReviewFileHunksRequest {
            repo_path: review.repo_root.display().to_string(),
            source: resolved.clone(),
            path: entry.path.clone(),
            old_path: entry.old_path.clone(),
            context_lines: Some(0),
            ignore_whitespace: false,
            max_lines: None,
        }) else {
            return (Vec::new(), 0);
        };
        let headings = hunks
            .hunks
            .iter()
            .take(max)
            .map(|hunk| {
                let mut text = format!("+{},{}", hunk.new_start, hunk.new_count);
                if let Some(heading) = hunk
                    .heading
                    .as_deref()
                    .map(str::trim)
                    .filter(|heading| !heading.is_empty())
                {
                    text.push(' ');
                    text.push_str(heading);
                }
                text
            })
            .collect();
        (headings, hunks.hunks.len().saturating_sub(max))
    }

    /// Whether each of `entries` shows viewed in its group, with the same identities (and
    /// fingerprints) everywhere viewed state is reported.
    fn viewed_flags(
        &self,
        review: &OpenReview,
        entries: &[(usize, ReviewIndexEntry)],
        reset: ViewedReset,
    ) -> Vec<bool> {
        let fingerprints = self.fingerprints(review, entries);
        entries
            .iter()
            .map(|(source, entry)| {
                let (patch, content) = fingerprints
                    .get(&(*source, entry.path.clone()))
                    .cloned()
                    .unwrap_or_default();
                let identity = EntryIdentity::from_entry(entry).with_content(content.as_deref());
                crate::viewed::state_in_group(
                    &review.workspace,
                    &review.group_key(&review.resolved[*source]),
                    &identity.with_patch(patch.as_deref()),
                    reset,
                ) != ViewedState::Unviewed
            })
            .collect()
    }

    /// Diff fingerprints and working-tree content ids of the files that have viewed marks. Files
    /// whose fingerprints cannot be computed are left out (blob identities decide for them).
    fn fingerprints(
        &self,
        review: &OpenReview,
        entries: &[(usize, ReviewIndexEntry)],
    ) -> Fingerprints {
        let marked = |entry: &ReviewIndexEntry| {
            review.workspace.viewed_files.contains(&entry.path)
                || entry
                    .old_path
                    .as_ref()
                    .is_some_and(|old| review.workspace.viewed_files.contains(old))
        };
        let mut out = Fingerprints::new();
        for (index, source) in review.resolved.iter().enumerate() {
            if source.mode == ResolvedSourceMode::Browse {
                continue;
            }
            let paths: Vec<String> = entries
                .iter()
                .filter(|(owner, entry)| *owner == index && marked(entry))
                .map(|(_, entry)| entry.path.clone())
                .collect();
            for chunk in paths.chunks(bcode_code_review_models::REVIEW_PATCH_IDS_MAX_PATHS) {
                let Ok(response) = self.data.patch_ids_get(&ReviewPatchIdsRequest {
                    repo_path: review.repo_root.display().to_string(),
                    base: source.base.clone(),
                    head: source.head.clone(),
                    paths: chunk.to_vec(),
                }) else {
                    // Fingerprints refine viewed state; without them blob identities decide.
                    continue;
                };
                for path in chunk {
                    out.insert(
                        (index, path.clone()),
                        (
                            response.patch_ids.get(path).cloned(),
                            response.content_ids.get(path).cloned(),
                        ),
                    );
                }
            }
        }
        out
    }

    /// The entry of `path` (or a file renamed from it) and its source index.
    fn find_file(
        &self,
        review: &OpenReview,
        path: &str,
        source: Option<&str>,
    ) -> Result<(usize, ReviewIndexEntry), AssistantError> {
        let path = review_path(path);
        // A named group is found whether or not the view shows it; otherwise only the
        // active groups are searched.
        let entries = match source {
            Some(name) => {
                let groups = review.narrow(
                    (0..review.resolved.len())
                        .filter(|&index| review.matches_selector(&review.resolved[index], name))
                        .collect(),
                    name,
                );
                self.entries_where(review, |index| groups.contains(&index))?
            }
            None => self.entries(review)?,
        };
        let matches: Vec<(usize, ReviewIndexEntry)> = entries
            .into_iter()
            .filter(|(_, entry)| entry.path == path || entry.old_path.as_deref() == Some(path))
            .collect();
        match matches.len() {
            0 => Err(AssistantError::NotFound(format!(
                "{path} is not a file of this review (code_review.list_files lists them)"
            ))),
            1 => Ok(matches.into_iter().next().unwrap_or_else(|| unreachable!())),
            _ => {
                let indices: Vec<usize> = matches.iter().map(|(index, _)| *index).collect();
                Err(AssistantError::Invalid(format!(
                    "{path} occurs in multiple groups; pass one of these as `source`: {}",
                    review.selectors_of(&indices).join(", ")
                )))
            }
        }
    }

    /// The diff of one file as numbered lines: `old new marker content`, with hunk headers.
    ///
    /// `context` is 3 lines when `None`, at most 20. `max_lines` is [`DEFAULT_DIFF_LINES`]
    /// when `None`, at most [`MAX_DIFF_LINES`].
    ///
    /// # Errors
    ///
    /// * [`AssistantError::NotFound`] when the file is not in the review.
    /// * [`AssistantError::Invalid`] for a source that shows files rather than a diff, or a
    ///   path that occurs in multiple groups without a `source` that picks one.
    /// * [`AssistantError::Data`] when the repository cannot be read.
    pub fn file_diff(
        &mut self,
        review: &OpenReview,
        path: &str,
        source: Option<&str>,
        context: Option<u32>,
        max_lines: Option<u32>,
    ) -> Result<String, AssistantError> {
        let (index, entry) = self.find_file(review, path, source)?;
        let resolved = &review.resolved[index];
        if resolved.mode == ResolvedSourceMode::Browse {
            return Err(AssistantError::Invalid(format!(
                "{} is browsed, not diffed; read it with code_review.file_content",
                entry.path
            )));
        }
        self.check_read(review, path, &entry_files(&entry))?;
        let max_lines = max_lines
            .unwrap_or(DEFAULT_DIFF_LINES)
            .clamp(1, MAX_DIFF_LINES);
        let hunks = self.data.file_hunks_get(&ReviewFileHunksRequest {
            repo_path: review.repo_root.display().to_string(),
            source: resolved.clone(),
            path: entry.path.clone(),
            old_path: entry.old_path.clone(),
            context_lines: Some(context.unwrap_or(3).min(20)),
            ignore_whitespace: false,
            max_lines: Some(max_lines),
        })?;
        let mut out = format!(
            "{} ({}, +{} -{})\n",
            entry.path,
            status_label(entry.status),
            entry.additions,
            entry.deletions
        );
        if let Some(old) = entry.old_path.as_ref().filter(|old| **old != entry.path) {
            let _ = writeln!(out, "renamed from {old}");
        }
        if hunks.binary {
            out.push_str("binary file\n");
            return Ok(out);
        }
        out.push_str("columns: old line, new line, marker (+ added, - removed), text\n");
        write_hunks(&mut out, &hunks.hunks);
        if let Some(truncated) = hunks.truncated {
            let _ = writeln!(
                out,
                "… {} of {} diff lines shown; ask for more with max_lines",
                truncated.shown_lines, truncated.total_lines
            );
        }
        Ok(out)
    }

    /// Lines of one file at the review's base (`Side::Old`) or head (`Side::New`), numbered.
    ///
    /// `count` is [`DEFAULT_CONTENT_LINES`] when `None`, at most [`MAX_CONTENT_LINES`].
    ///
    /// # Errors
    ///
    /// * [`AssistantError::NotFound`] when the file is not in the review or has no such side.
    /// * [`AssistantError::Invalid`] for a path that occurs in multiple groups without a
    ///   `source` that picks one.
    /// * [`AssistantError::Data`] when the repository cannot be read.
    pub fn file_content(
        &mut self,
        review: &OpenReview,
        path: &str,
        source: Option<&str>,
        side: Side,
        start_line: Option<u32>,
        count: Option<u32>,
    ) -> Result<String, AssistantError> {
        let (index, entry) = self.find_file(review, path, source)?;
        let resolved = &review.resolved[index];
        let (blob, revision, file) = match side {
            Side::New => (&entry.new_blob, resolved.head.clone(), entry.path.clone()),
            Side::Old => (
                &entry.old_blob,
                resolved.base.clone(),
                entry.old_path.clone().unwrap_or_else(|| entry.path.clone()),
            ),
        };
        self.check_read(review, path, &[&file])?;
        let selector = match blob {
            ReviewBlobRef::Absent => {
                return Err(AssistantError::NotFound(format!(
                    "{} has no {} side",
                    entry.path,
                    if side == Side::New { "new" } else { "old" }
                )));
            }
            ReviewBlobRef::Object { oid } => ReviewBlobSelector::Object { oid: oid.clone() },
            ReviewBlobRef::WorkingTree => ReviewBlobSelector::Revision {
                revision,
                path: file,
            },
        };
        let start = start_line.unwrap_or(1).max(1);
        let count = count
            .unwrap_or(DEFAULT_CONTENT_LINES)
            .clamp(1, MAX_CONTENT_LINES);
        let lines = self.data.blob_lines_get(&ReviewBlobLinesRequest {
            repo_path: review.repo_root.display().to_string(),
            blob: selector,
            start_line: start,
            count,
        })?;
        if lines.binary {
            return Ok(format!("{} is binary\n", entry.path));
        }
        let mut out = format!(
            "{} ({} side), lines {}-{} of {}\n",
            entry.path,
            if side == Side::New { "new" } else { "old" },
            lines.start_line,
            lines.start_line
                + u32::try_from(lines.lines.len())
                    .unwrap_or(0)
                    .saturating_sub(1),
            lines.total_lines
        );
        for (offset, line) in lines.lines.iter().enumerate() {
            let number = lines.start_line + u32::try_from(offset).unwrap_or(u32::MAX);
            let _ = writeln!(out, "{number:>6} {line}");
        }
        Ok(out)
    }

    /// Threads (draft comments), pending suggestions, and a page of the pull request threads of
    /// `review`, as `query` selects them (its page applies to the pull request threads).
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Store`] when stored state cannot be read.
    pub fn threads(
        &self,
        review: &OpenReview,
        query: &PullThreadQuery,
    ) -> Result<ThreadsView, AssistantError> {
        let include_resolved = query.include_resolved;
        let drafts = self.drafts(review)?;
        let mut order: Vec<String> = Vec::new();
        let mut grouped: BTreeMap<String, Vec<DraftComment>> = BTreeMap::new();
        for draft in drafts {
            if !grouped.contains_key(&draft.thread_id) {
                order.push(draft.thread_id.clone());
            }
            grouped
                .entry(draft.thread_id.clone())
                .or_default()
                .push(draft);
        }
        let anchors: Vec<&DraftAnchor> = order
            .iter()
            .map(|thread_id| &first_comment(&grouped[thread_id]).anchor)
            .collect();
        let places = self.places(review, &anchors);
        let mut threads = Vec::new();
        let mut omitted = 0;
        for (thread_id, place) in order.into_iter().zip(places) {
            let Some(mut comments) = grouped.remove(&thread_id) else {
                continue;
            };
            comments.sort_by_key(|comment| (comment.created_at_ms, comment.comment_id.clone()));
            let at = ThreadAt::new(&comments[0].anchor, place.as_ref());
            if query
                .path
                .as_deref()
                .is_some_and(|path| at.path != path && comments[0].anchor.file_path != path)
            {
                continue;
            }
            let resolved = comments
                .iter()
                .all(|comment| comment.resolved_at_ms.is_some());
            if (resolved && !include_resolved) || threads.len() >= MAX_THREADS {
                omitted += 1;
                continue;
            }
            let first = &comments[0];
            threads.push(ThreadView {
                thread_id,
                origin: ThreadOrigin::Local,
                location: at.location,
                made_at: at.made_at,
                outdated: at.outdated,
                place_unknown: at.place_unknown,
                original: at.original,
                kind: first.thread_kind,
                severity: first.severity,
                resolved,
                comments: comments
                    .iter()
                    .map(|comment| bounded(&comment.body, MAX_BODY_BYTES))
                    .collect(),
                comments_omitted: 0,
            });
        }
        let suggestions = self.pending_suggestions(review)?;
        let snapshot = self.conversation(review)?;
        let mut pull_request_threads = pull_threads::page(snapshot.as_ref(), query);
        if snapshot.is_none() && has_pull_requests(review) {
            pull_request_threads.note = Some(pull_threads::UNREAD_NOTE.to_owned());
        }
        let mut view = ThreadsView {
            threads,
            suggestions,
            omitted,
            suggestions_omitted: 0,
            pull_request_threads,
        };
        fit::listing(&mut view, MAX_THREADS_OUTPUT_BYTES);
        Ok(view)
    }

    /// The pending suggestions of `review`, where their lines are now.
    fn pending_suggestions(
        &self,
        review: &OpenReview,
    ) -> Result<Vec<SuggestionView>, AssistantError> {
        let (target, scope) = review.scope();
        let suggested: Vec<ReviewSuggestion> = self
            .store
            .list_suggestions(&ListReviewSuggestionsRequest {
                repo_path: review.repo_root.display().to_string(),
                target,
                scope: Some(scope),
            })?
            .suggestions
            .into_iter()
            .filter(|suggestion| suggestion.status == ReviewSuggestionStatus::Suggested)
            .collect();
        let anchors: Vec<&DraftAnchor> = suggested
            .iter()
            .map(|suggestion| &suggestion.anchor)
            .collect();
        let places = self.places(review, &anchors);
        Ok(suggested
            .iter()
            .zip(places)
            .map(|(suggestion, place)| {
                let at = ThreadAt::new(&suggestion.anchor, place.as_ref());
                SuggestionView {
                    suggestion_id: suggestion.suggestion_id.clone(),
                    location: at.location,
                    outdated: at.outdated,
                    place_unknown: at.place_unknown,
                    body: bounded(&suggestion.body, MAX_BODY_BYTES),
                }
            })
            .collect())
    }

    /// One thread of `review` in full: a local thread (by its id), or a pull request thread
    /// (by the id `code_review.list_threads` gives it) with the diff hunk it was written on.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::NotFound`] for an unknown thread, or a pull request thread while the
    ///   review app has not read the review's pull request threads.
    /// * [`AssistantError::Store`] when stored state cannot be read.
    pub fn thread(
        &self,
        review: &OpenReview,
        thread_id: &str,
    ) -> Result<ThreadDetail, AssistantError> {
        if bcode_code_review_models::is_pull_thread_ref(thread_id) {
            if !has_pull_requests(review) {
                return Err(AssistantError::NotFound(format!(
                    "this review has no pull requests, so no pull request thread {thread_id}"
                )));
            }
            let snapshot = self
                .conversation(review)?
                .ok_or_else(|| AssistantError::NotFound(pull_threads::UNREAD_NOTE.to_owned()))?;
            return pull_threads::find(&snapshot, thread_id)
                .map(|mut view| {
                    fit::pull_thread(&mut view, MAX_THREADS_OUTPUT_BYTES);
                    ThreadDetail::PullRequest(Box::new(view))
                })
                .ok_or_else(|| {
                    AssistantError::NotFound(format!(
                        "no pull request thread {thread_id} in this review (code_review.list_threads lists them)"
                    ))
                });
        }
        let mut comments: Vec<DraftComment> = self
            .drafts(review)?
            .into_iter()
            .filter(|draft| draft.thread_id == thread_id)
            .collect();
        comments.sort_by_key(|comment| (comment.created_at_ms, comment.comment_id.clone()));
        let first = comments.first().ok_or_else(|| {
            AssistantError::NotFound(format!(
                "no thread {thread_id} in this review (code_review.list_threads lists them)"
            ))
        })?;
        let place = self.places(review, &[&first.anchor]).pop().flatten();
        let at = ThreadAt::new(&first.anchor, place.as_ref());
        let mut view = ThreadView {
            thread_id: thread_id.to_owned(),
            origin: ThreadOrigin::Local,
            location: at.location,
            made_at: at.made_at,
            outdated: at.outdated,
            place_unknown: at.place_unknown,
            original: at.original,
            kind: first.thread_kind,
            severity: first.severity,
            resolved: comments
                .iter()
                .all(|comment| comment.resolved_at_ms.is_some()),
            comments: comments
                .iter()
                .map(|comment| bounded(&comment.body, pull_threads::MAX_THREAD_BODY_BYTES))
                .collect(),
            comments_omitted: 0,
        };
        fit::local_thread(&mut view, MAX_THREADS_OUTPUT_BYTES);
        Ok(ThreadDetail::Local(view))
    }

    /// Where the code of `anchors` is in the versions under review (see
    /// [`crate::places::current_places`]).
    fn places(&self, review: &OpenReview, anchors: &[&DraftAnchor]) -> Vec<Option<CurrentPlace>> {
        crate::places::current_places(
            self.data,
            &review.repo_root.display().to_string(),
            &review.resolved,
            |anchor| review.groups_of(anchor),
            anchors,
        )
    }

    /// Where the thread made at `anchor` is now, for a message.
    fn place_label(&self, review: &OpenReview, anchor: &DraftAnchor) -> String {
        let place = self.places(review, &[anchor]).pop().flatten();
        let at = ThreadAt::new(anchor, place.as_ref());
        if at.outdated {
            format!("{} (outdated)", at.location)
        } else if at.place_unknown {
            format!("{} (where it was made)", at.location)
        } else {
            at.location
        }
    }

    /// [`Self::anchor`] for something that is saved: uncommitted content it is on is kept as a
    /// Git object, so it can be followed once the file changes. Where that is not possible, such
    /// as in a repository that cannot be written, the comment records no content.
    fn kept_anchor(
        &self,
        review: &OpenReview,
        location: &Location,
    ) -> Result<DraftAnchor, AssistantError> {
        let (mut anchor, mapped) = self.anchor_and_lines(review, location)?;
        let AnchorTarget::Lines(lines) = target_of(&anchor) else {
            return Ok(anchor);
        };
        let path = anchor.file_path.clone();
        let (_, entry) = self.find_file(review, &path, location.source.as_deref())?;
        let blob = |side| -> Option<String> {
            let blob = match side {
                ReviewLineSide::Old => &entry.old_blob,
                ReviewLineSide::New => &entry.new_blob,
            };
            if *blob != ReviewBlobRef::WorkingTree {
                return blob.oid().map(str::to_owned);
            }
            // The line numbers are of the content read above; a file saved since is not pinned
            // when they name other text in it.
            self.data
                .content_pin(&ReviewContentPinRequest {
                    repo_path: review.repo_root.display().to_string(),
                    path: path.clone(),
                    lines: self.new_texts(review, &entry, &mapped)?,
                })
                .ok()?
                .blob_oid
        };
        let (other, both) = match lines.end_side {
            ReviewLineSide::Old => (ReviewLineSide::New, lines.new.is_some()),
            ReviewLineSide::New => (ReviewLineSide::Old, lines.old.is_some()),
        };
        anchor.blob_oid = blob(lines.end_side);
        if lines.is_range && both {
            anchor.other_blob_oid = blob(other);
        }
        Ok(anchor)
    }

    /// The new-side lines among `mapped` with their text: an added line's from the diff, an
    /// unchanged one's from the base. `None` when the base cannot be read.
    fn new_texts(
        &self,
        review: &OpenReview,
        entry: &ReviewIndexEntry,
        mapped: &[MappedText],
    ) -> Option<Vec<ReviewPinnedLine>> {
        let unread: Vec<u32> = mapped
            .iter()
            .filter(|(at, text)| at.new.is_some() && text.is_none())
            .filter_map(|(at, _)| at.old)
            .collect();
        let mut base = BTreeMap::new();
        if let (Some(&first), Some(&last)) = (unread.iter().min(), unread.iter().max()) {
            let mut next = first;
            while next <= last {
                let page = self
                    .data
                    .blob_lines_get(&ReviewBlobLinesRequest {
                        repo_path: review.repo_root.display().to_string(),
                        blob: ReviewBlobSelector::Object {
                            oid: entry.old_blob.oid()?.to_owned(),
                        },
                        start_line: next,
                        count: (last - next + 1).min(MAX_CONTENT_LINES),
                    })
                    .ok()?;
                if page.lines.is_empty() {
                    return None;
                }
                for text in page.lines {
                    base.insert(next, text);
                    next += 1;
                }
            }
        }
        mapped
            .iter()
            .filter_map(|(at, text)| Some((at.new?, at.old, text)))
            .map(|(line, old, text)| {
                let text = text.as_ref().or_else(|| base.get(&old?))?;
                Some(ReviewPinnedLine {
                    line,
                    text: text.strip_suffix('\r').unwrap_or(text).to_owned(),
                })
            })
            .collect()
    }

    /// The review's pull request threads as the review app last read them; none for a review
    /// without pull requests (a snapshot kept while it had some is not its own any more).
    fn conversation(
        &self,
        review: &OpenReview,
    ) -> Result<Option<ReviewConversationSnapshot>, AssistantError> {
        if !has_pull_requests(review) {
            return Ok(None);
        }
        let (target, scope) = review.scope();
        Ok(self
            .store
            .conversation(&GetReviewConversationRequest {
                repo_path: review.repo_root.display().to_string(),
                target,
                scope: Some(scope),
            })?
            .snapshot)
    }

    fn drafts(&self, review: &OpenReview) -> Result<Vec<DraftComment>, AssistantError> {
        let (target, scope) = review.scope();
        Ok(self
            .store
            .list_drafts(&ListDraftsRequest {
                repo_path: review.repo_root.display().to_string(),
                target,
                scope: Some(scope),
            })?
            .drafts)
    }

    /// The stored anchor of a comment at `location`: the whole review, a file, or lines, with
    /// the kind of the last line and the source's head and blob, as the review app records them.
    ///
    /// Only the first 10,001 lines of a longer range are recorded. A file shown without a diff
    /// takes no line location.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::NotFound`] when the file or a line is not in the review.
    /// * [`AssistantError::Invalid`] for an empty or reversed range, or a path that occurs in
    ///   multiple groups without a source that picks one.
    /// * [`AssistantError::Data`] when the repository cannot be read.
    pub fn anchor(
        &mut self,
        review: &OpenReview,
        location: &Location,
    ) -> Result<DraftAnchor, AssistantError> {
        Ok(self.anchor_and_lines(review, location)?.0)
    }

    /// [`Self::anchor`] with the lines it covers.
    fn anchor_and_lines(
        &self,
        review: &OpenReview,
        location: &Location,
    ) -> Result<(DraftAnchor, Vec<MappedText>), AssistantError> {
        let mut anchor = DraftAnchor {
            group: None,
            kind: ReviewAnchorKind::Review,
            file_path: REVIEW_LEVEL_PATH.to_owned(),
            diff_row: 0,
            start_diff_row: None,
            end_diff_row: None,
            old_start: None,
            old_end: None,
            new_start: None,
            new_end: None,
            old_line: None,
            new_line: None,
            line_kind: ReviewLineKind::Context,
            is_file_anchor: false,
            surface_id: None,
            source_id: None,
            head_oid: None,
            blob_oid: None,
            other_blob_oid: None,
            reply_to: None,
        };
        let Some(path) = location
            .path
            .as_deref()
            .filter(|path| !path.trim().is_empty())
        else {
            return Ok((anchor, Vec::new()));
        };
        let (index, entry) = self.find_file(review, path, location.source.as_deref())?;
        let resolved = &review.resolved[index];
        anchor.kind = ReviewAnchorKind::File;
        anchor.file_path.clone_from(&entry.path);
        anchor.source_id = Some(resolved.source_id.clone());
        let group = review.group_key(resolved);
        if group.selector() != resolved.source_id {
            anchor.group = Some(group);
        }
        anchor.head_oid = resolved.head.commit_oid().map(str::to_owned);
        let Some(start) = location.line else {
            return Ok((anchor, Vec::new()));
        };
        let end = location.end_line.unwrap_or(start);
        if start == 0 || end < start {
            return Err(AssistantError::Invalid(format!(
                "lines {start}-{end} are not a range of lines (lines start at 1)"
            )));
        }
        let map = self.line_map(review, index, &entry)?;
        let mut lines = Vec::new();
        for line in start..=end.min(start.saturating_add(10_000)) {
            let mapped = map.find(location.side, line).ok_or_else(|| {
                AssistantError::NotFound(format!(
                    "{}: line {line} is not on the file's {} side",
                    entry.path,
                    if location.side == Side::New {
                        "new"
                    } else {
                        "old"
                    }
                ))
            })?;
            lines.push(mapped);
        }
        let range = |pick: fn(&Mapped) -> Option<u32>| {
            let values: Vec<u32> = lines.iter().filter_map(pick).collect();
            Some((*values.iter().min()?, *values.iter().max()?))
        };
        let last = lines.last().copied().unwrap_or_default();
        anchor.kind = ReviewAnchorKind::Range;
        anchor.line_kind = last.kind;
        if let Some((first, last_old)) = range(|line| line.old) {
            anchor.old_start = Some(first);
            anchor.old_end = Some(last_old);
            anchor.old_line = Some(last_old);
        }
        if let Some((first, last_new)) = range(|line| line.new) {
            anchor.new_start = Some(first);
            anchor.new_end = Some(last_new);
            anchor.new_line = Some(last_new);
        }
        anchor.diff_row = u64::from(end);
        let blob = if last.kind == ReviewLineKind::Removed {
            &entry.old_blob
        } else {
            &entry.new_blob
        };
        anchor.blob_oid = blob.oid().map(str::to_owned);
        let lines = lines
            .into_iter()
            .map(|line| {
                let text = line.new.and_then(|new| map.added.get(&new)).cloned();
                (line, text)
            })
            .collect();
        Ok((anchor, lines))
    }

    /// Line numbers of one file on both sides, from its hunks.
    fn line_map(
        &self,
        review: &OpenReview,
        index: usize,
        entry: &ReviewIndexEntry,
    ) -> Result<LineMap, AssistantError> {
        let resolved = &review.resolved[index];
        if resolved.mode == ResolvedSourceMode::Browse {
            return Ok(LineMap::default());
        }
        let hunks = self.data.file_hunks_get(&ReviewFileHunksRequest {
            repo_path: review.repo_root.display().to_string(),
            source: resolved.clone(),
            path: entry.path.clone(),
            old_path: entry.old_path.clone(),
            context_lines: Some(0),
            ignore_whitespace: false,
            max_lines: None,
        })?;
        let mut map = LineMap {
            exists_old: entry.old_blob != ReviewBlobRef::Absent,
            exists_new: entry.new_blob != ReviewBlobRef::Absent,
            ..LineMap::default()
        };
        for hunk in hunks.hunks {
            map.hunks.push((
                hunk.old_start,
                hunk.old_count,
                hunk.new_start,
                hunk.new_count,
            ));
            for line in hunk.lines {
                if line.kind == ReviewLineKind::Added
                    && let Some(new) = line.new_line
                {
                    map.added.insert(new, line.content);
                }
                map.changed.push(Mapped {
                    old: line.old_line,
                    new: line.new_line,
                    kind: line.kind,
                });
            }
        }
        Ok(map)
    }

    /// Save a draft comment at `location`.
    ///
    /// # Errors
    ///
    /// * See [`Self::anchor`]; [`AssistantError::Invalid`] for an empty or oversized body;
    ///   [`AssistantError::Store`] when it cannot be saved.
    pub fn add_comment(
        &mut self,
        review: &OpenReview,
        location: &Location,
        body: &str,
        classification: Option<(ReviewThreadKind, ReviewThreadSeverity)>,
    ) -> Result<Written, AssistantError> {
        let body = checked_body(body)?;
        let anchor = self.kept_anchor(review, location)?;
        let label = location_label(&anchor);
        let saved = self.save_draft(review, anchor.clone(), None, body)?;
        if let Some((thread_kind, severity)) = classification {
            let (target, scope) = review.scope();
            self.store
                .classify_thread(bcode_code_review_models::ClassifyThreadRequest {
                    repo_path: review.repo_root.display().to_string(),
                    target,
                    scope: Some(scope),
                    anchor,
                    thread_id: Some(saved.thread_id.clone()),
                    thread_kind,
                    severity,
                })?;
        }
        Ok(Written {
            message: format!("drafted a comment at {label}"),
            thread_id: Some(saved.thread_id),
            id: Some(saved.comment_id),
        })
    }

    fn save_draft(
        &self,
        review: &OpenReview,
        anchor: DraftAnchor,
        thread_id: Option<&str>,
        body: String,
    ) -> Result<DraftComment, AssistantError> {
        let (target, scope) = review.scope();
        Ok(self
            .store
            .save_draft(SaveDraftRequest {
                repo_path: review.repo_root.display().to_string(),
                target,
                scope: Some(scope),
                anchor,
                thread_id: thread_id.map(str::to_owned),
                body,
            })?
            .draft)
    }

    fn thread_anchor(
        &self,
        review: &OpenReview,
        thread_id: &str,
    ) -> Result<DraftAnchor, AssistantError> {
        self.drafts(review)?
            .into_iter()
            .find(|draft| draft.thread_id == thread_id)
            .map(|draft| draft.anchor)
            .ok_or_else(|| {
                AssistantError::NotFound(format!(
                    "no thread {thread_id} in this review (code_review.list_threads lists them)"
                ))
            })
    }

    /// Reply to a thread with a draft comment.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::NotFound`] for an unknown thread; [`AssistantError::Invalid`] for a
    ///   pull request thread or an empty or oversized body; [`AssistantError::Store`] when it
    ///   cannot be saved.
    pub fn reply(
        &mut self,
        review: &OpenReview,
        thread_id: &str,
        body: &str,
    ) -> Result<Written, AssistantError> {
        refuse_pull_thread(thread_id, "reply to")?;
        let body = checked_body(body)?;
        let anchor = self.thread_anchor(review, thread_id)?;
        let label = self.place_label(review, &anchor);
        let saved = self.save_draft(review, anchor, Some(thread_id), body)?;
        Ok(Written {
            message: format!("replied in the thread at {label}"),
            thread_id: Some(saved.thread_id),
            id: Some(saved.comment_id),
        })
    }

    /// Resolve or reopen a thread.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::NotFound`] for an unknown thread; [`AssistantError::Invalid`] for a
    ///   pull request thread; [`AssistantError::Store`] when it cannot be saved.
    pub fn resolve(
        &mut self,
        review: &OpenReview,
        thread_id: &str,
        resolved: bool,
    ) -> Result<Written, AssistantError> {
        refuse_pull_thread(thread_id, if resolved { "resolve" } else { "reopen" })?;
        let anchor = self.thread_anchor(review, thread_id)?;
        let label = self.place_label(review, &anchor);
        let (target, scope) = review.scope();
        let response = self.store.resolve_thread(ResolveThreadRequest {
            repo_path: review.repo_root.display().to_string(),
            target,
            scope: Some(scope),
            anchor,
            thread_id: Some(thread_id.to_owned()),
            resolved,
        })?;
        Ok(Written {
            message: format!(
                "{} the thread at {label}",
                if resolved { "resolved" } else { "reopened" }
            ),
            thread_id: Some(response.thread_id),
            id: None,
        })
    }

    /// Mark files viewed (or not viewed) at their current content.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::NotFound`] when a file is not in the review;
    ///   [`AssistantError::Invalid`] without files or for a path that occurs in multiple groups;
    ///   [`AssistantError::Store`] / [`AssistantError::Data`] when state or the repository cannot
    ///   be read or written.
    pub fn mark_viewed(
        &mut self,
        review: &OpenReview,
        paths: &[String],
        viewed: bool,
    ) -> Result<Written, AssistantError> {
        if paths.is_empty() {
            return Err(AssistantError::Invalid("name at least one file".to_owned()));
        }
        let mut files = Vec::new();
        for path in paths {
            files.push(self.find_file(review, path, None)?);
        }
        let fingerprints = self.fingerprints_of(review, &files)?;
        let base = self.current_viewed_record(review)?;
        let mut record = base.clone();
        // Adopted legacy marks are part of this write, so they are adopted only once.
        review.adopt_legacy_marks(&mut record);
        let mut identities = Vec::new();
        for (index, entry) in &files {
            let (patch, content) = fingerprints
                .get(&(*index, entry.path.clone()))
                .cloned()
                .unwrap_or_default();
            identities.push((
                review.group_key(&review.resolved[*index]),
                EntryIdentity::from_entry(entry),
                patch,
                content,
            ));
        }
        for (group, entry, patch, content) in &identities {
            let identity = entry.clone().with_content(content.as_deref());
            let identity = identity.with_patch(patch.as_deref());
            crate::viewed::set_in_group(&mut record, group, &[identity], viewed);
        }
        let written = self
            .store
            .update_workspace(UpdateReviewWorkspaceRequest {
                repo_path: review.repo_root.display().to_string(),
                workspace: record,
                base: Some(base),
            })?
            .workspace;
        // Say what the store holds now, which another writer may have changed meanwhile.
        let (mut done, mut other) = (Vec::new(), Vec::new());
        for (group, entry, patch, content) in &identities {
            let identity = entry.clone().with_content(content.as_deref());
            let identity = identity.with_patch(patch.as_deref());
            let is_viewed =
                crate::viewed::state_in_group(&written, group, &identity, ViewedReset::Diff)
                    != ViewedState::Unviewed;
            let path = identity.path.to_string();
            if is_viewed == viewed {
                done.push(path);
            } else {
                other.push(path);
            }
        }
        let (state, opposite) = if viewed {
            ("viewed", "not viewed")
        } else {
            ("not viewed", "viewed")
        };
        let mut message = if done.is_empty() {
            String::new()
        } else {
            format!("marked {} {state}", done.join(", "))
        };
        if !other.is_empty() {
            if !message.is_empty() {
                message.push_str("; ");
            }
            let _ = write!(
                message,
                "{} {} {opposite}: another writer changed {} meanwhile",
                other.join(", "),
                if other.len() == 1 { "is" } else { "are" },
                if other.len() == 1 { "it" } else { "them" },
            );
        }
        Ok(Written {
            message,
            thread_id: None,
            id: None,
        })
    }

    /// The viewed record as stored now, read after the slow work so marks compare against what
    /// the reviewer and other writers left since the review was opened. A saved review deleted
    /// meanwhile gives its own copy, whose write then reports the deletion.
    fn current_viewed_record(
        &self,
        review: &OpenReview,
    ) -> Result<ReviewWorkspace, AssistantError> {
        let own = review.viewed_record();
        let stored = self.saved(&review.repo_root, &own.id)?;
        Ok(match stored {
            Some(stored) if review.is_transient() => ReviewWorkspace {
                viewed_files: stored.viewed_files,
                viewed_marks: stored.viewed_marks,
                group_viewed_marks: stored.group_viewed_marks,
                viewed_threads: stored.viewed_threads,
                ..own
            },
            Some(stored) => stored,
            None if review.is_transient() => ReviewWorkspace {
                viewed_files: Vec::new(),
                viewed_marks: Vec::new(),
                group_viewed_marks: BTreeMap::new(),
                viewed_threads: Vec::new(),
                ..own
            },
            None => own,
        })
    }

    fn fingerprints_of(
        &self,
        review: &OpenReview,
        files: &[(usize, ReviewIndexEntry)],
    ) -> Result<Fingerprints, AssistantError> {
        let mut out = BTreeMap::new();
        for (index, entry) in files {
            let source = &review.resolved[*index];
            if source.mode == ResolvedSourceMode::Browse {
                continue;
            }
            let response = self.data.patch_ids_get(&ReviewPatchIdsRequest {
                repo_path: review.repo_root.display().to_string(),
                base: source.base.clone(),
                head: source.head.clone(),
                paths: vec![entry.path.clone()],
            })?;
            out.insert(
                (*index, entry.path.clone()),
                (
                    response.patch_ids.get(&entry.path).cloned(),
                    response.content_ids.get(&entry.path).cloned(),
                ),
            );
        }
        Ok(out)
    }

    /// Suggest a change at `location`: a comment the reviewer can accept as a draft, with an
    /// optional replacement for the lines as a `suggestion` block.
    ///
    /// # Errors
    ///
    /// * See [`Self::anchor`]; [`AssistantError::Invalid`] for an empty or oversized suggestion
    ///   or a `replacement` without lines; [`AssistantError::Store`] when it cannot be saved.
    pub fn suggest(
        &mut self,
        review: &OpenReview,
        location: &Location,
        body: &str,
        replacement: Option<&str>,
        rationale: Option<&str>,
        now_ms: u64,
    ) -> Result<Written, AssistantError> {
        let mut text = body.trim().to_owned();
        if let Some(replacement) = replacement {
            if location.line.is_none() {
                return Err(AssistantError::Invalid(
                    "a replacement needs the lines it replaces (line, end_line)".to_owned(),
                ));
            }
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str("```suggestion\n");
            text.push_str(replacement.trim_end_matches('\n'));
            text.push_str("\n```");
        }
        let text = checked_body(&text)?;
        let anchor = self.kept_anchor(review, location)?;
        let label = location_label(&anchor);
        let suggestion_id = format!(
            "suggestion-{}-{}",
            crate::scope::annotation_workspace_id(&review.workspace)
                .chars()
                .rev()
                .take(8)
                .collect::<String>(),
            crate::store::unique_id_part(now_ms),
        );
        let (target, scope) = review.scope();
        let saved = self
            .store
            .save_suggestion(SaveReviewSuggestionRequest {
                repo_path: review.repo_root.display().to_string(),
                target,
                scope: Some(scope),
                suggestion: ReviewSuggestion {
                    suggestion_id,
                    anchor,
                    body: text,
                    session_id: review.session_id.clone(),
                    status: ReviewSuggestionStatus::Suggested,
                    rationale: rationale
                        .map(str::trim)
                        .filter(|rationale| !rationale.is_empty())
                        .map(|rationale| bounded(rationale, MAX_BODY_BYTES)),
                    created_at_ms: now_ms,
                    updated_at_ms: now_ms,
                },
            })?
            .suggestion;
        Ok(Written {
            message: format!("suggested a change at {label}; the reviewer accepts or rejects it"),
            thread_id: None,
            id: Some(saved.suggestion_id),
        })
    }

    /// Check that `location` exists in the review, for navigation. Returns its label.
    ///
    /// # Errors
    ///
    /// * See [`Self::anchor`].
    pub fn locate(
        &mut self,
        review: &OpenReview,
        location: &Location,
    ) -> Result<String, AssistantError> {
        let anchor = self.anchor(review, location)?;
        Ok(location_label(&anchor))
    }

    /// Preview the review with a built-in publisher (local markdown, a markdown or JSON file), or
    /// publish it to the file `submit_to`. Returns the publisher's output.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Store`] for an unknown publisher, or when the bundle cannot be built
    ///   or written, also because the place of an unresolved comment could not be read or the file
    ///   would leave its directory.
    pub fn publish(
        &mut self,
        review: &OpenReview,
        publisher_id: &str,
        submit_to: Option<crate::store::ConfinedFile>,
    ) -> Result<String, AssistantError> {
        let (target, _) = review.scope();
        let mut workspace = review.workspace.clone();
        // An unsaved review's comments are stored under its annotation scope id.
        workspace.id = crate::scope::annotation_workspace_id(&review.workspace);
        let request = PublishReviewRequest {
            repo_path: review.repo_root.display().to_string(),
            target,
            workspace: Some(workspace),
            excluded_thread_anchors: Vec::new(),
            publisher_id: publisher_id.to_owned(),
            options: serde_json::Value::Null,
        };
        let workspace = request.workspace.clone();
        let (publisher_id, options) = (request.publisher_id.clone(), request.options.clone());
        let mut bundle = self.store.unplaced_review_bundle(request)?;
        crate::places::check_sources(&review.workspace.sources, &review.resolved, &bundle)
            .map_err(StoreError::from)?;
        // The store cannot resolve pull requests; the open review has.
        crate::places::place_bundle(
            self.data,
            &bundle.repo_root.clone(),
            &review.resolved,
            |anchor| review.groups_of(anchor),
            &mut bundle,
        )
        .map_err(StoreError::from)?;
        let request = PublishBundleRequest {
            publisher_id,
            bundle,
            options,
        };
        if let Some(file) = submit_to {
            let response = crate::store::submit_bundle_to(&request, file)?;
            if let Some(workspace) = workspace {
                let (published_thread_ids, published_thread_anchors) =
                    crate::store::published_threads(&request.bundle);
                self.store.save_publish_record(SavePublishRecordRequest {
                    workspace,
                    review_id: request.bundle.review_id,
                    publisher_id: response.publisher_id.clone(),
                    submitted: response.submitted,
                    published_thread_anchors,
                    published_thread_ids,
                    output: response.output.clone(),
                    message: response.message.clone(),
                })?;
            }
            Ok(format!(
                "{}{}",
                response.message,
                response
                    .output
                    .map_or_default(|output| format!("\n{output}"))
            ))
        } else {
            Ok(crate::store::preview_bundle(&request)?.preview)
        }
    }
}

/// The first comment of a thread, which carries its anchor.
fn first_comment(comments: &[DraftComment]) -> &DraftComment {
    comments
        .iter()
        .min_by_key(|comment| (comment.created_at_ms, &comment.comment_id))
        .expect("a thread has a comment")
}

/// Where a thread is, as a [`ThreadView`] says it.
struct ThreadAt {
    path: String,
    location: String,
    made_at: Option<String>,
    outdated: bool,
    place_unknown: bool,
    original: Option<String>,
}

impl ThreadAt {
    fn new(made: &DraftAnchor, place: Option<&CurrentPlace>) -> Self {
        let now = place.map_or(made, |place| &place.anchor);
        let location = location_label(now);
        let made_at = location_label(made);
        Self {
            path: now.file_path.clone(),
            made_at: (made_at != location).then_some(made_at),
            location,
            outdated: place.is_some_and(|place| place.outdated),
            place_unknown: place.is_some_and(|place| place.unknown),
            original: place
                .filter(|place| place.outdated && !place.original.is_empty())
                .map(|place| place.original_text().join("\n")),
        }
    }
}

/// A line with its text when the diff shows it as added.
type MappedText = (Mapped, Option<String>);

/// A file line on both sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Mapped {
    old: Option<u32>,
    new: Option<u32>,
    kind: ReviewLineKind,
}

impl Default for Mapped {
    fn default() -> Self {
        Self {
            old: None,
            new: None,
            kind: ReviewLineKind::Context,
        }
    }
}

/// Line numbers of a file's sides: the changed lines from its hunks, and unchanged lines by
/// the offset the hunks before them leave.
#[derive(Debug, Default)]
struct LineMap {
    /// `(old_start, old_count, new_start, new_count)` of each hunk.
    hunks: Vec<(u32, u32, u32, u32)>,
    changed: Vec<Mapped>,
    /// Text of the added lines, by number.
    added: BTreeMap<u32, String>,
    exists_old: bool,
    exists_new: bool,
}

impl LineMap {
    fn find(&self, side: Side, line: u32) -> Option<Mapped> {
        let on_side = |mapped: &&Mapped| match side {
            Side::New => mapped.new == Some(line),
            Side::Old => mapped.old == Some(line),
        };
        if let Some(changed) = self.changed.iter().find(on_side) {
            return Some(*changed);
        }
        if !(match side {
            Side::New => self.exists_new,
            Side::Old => self.exists_old,
        }) {
            return None;
        }
        // An unchanged line: shift by the hunks that end before it on its side.
        let mut delta: i64 = 0;
        for (old_start, old_count, new_start, new_count) in &self.hunks {
            let (start, count) = match side {
                Side::New => (*new_start, *new_count),
                Side::Old => (*old_start, *old_count),
            };
            if count > 0 && (start..start + count).contains(&line) {
                return None;
            }
            // A hunk without lines on this side sits after its start line.
            let before = if count == 0 {
                start < line
            } else {
                start + count - 1 < line
            };
            if before {
                delta += i64::from(*new_count) - i64::from(*old_count);
            }
        }
        let (old, new) = match side {
            Side::New => (i64::from(line) - delta, i64::from(line)),
            Side::Old => (i64::from(line), i64::from(line) + delta),
        };
        let old = u32::try_from(old).ok().filter(|old| *old > 0)?;
        let new = u32::try_from(new).ok().filter(|new| *new > 0)?;
        Some(Mapped {
            old: Some(old),
            new: Some(new),
            kind: ReviewLineKind::Context,
        })
    }
}

/// Hunks as numbered lines: a `@@` header per hunk, then `old new marker text` per line.
fn write_hunks(out: &mut String, hunks: &[bcode_code_review_models::ReviewHunk]) {
    for hunk in hunks {
        let _ = writeln!(
            out,
            "@@ -{},{} +{},{} @@{}",
            hunk.old_start,
            hunk.old_count,
            hunk.new_start,
            hunk.new_count,
            hunk.heading
                .as_deref()
                .map_or_default(|heading| format!(" {heading}"))
        );
        for line in &hunk.lines {
            let number = |line: Option<u32>| line.map_or_else(String::new, |line| line.to_string());
            let marker = match line.kind {
                ReviewLineKind::Added => '+',
                ReviewLineKind::Removed => '-',
                ReviewLineKind::Context => ' ',
            };
            let _ = writeln!(
                out,
                "{:>6} {:>6} {marker}{}",
                number(line.old_line),
                number(line.new_line),
                line.content
            );
        }
    }
}

/// The workspace an assistant binding records for `workspace`.
///
/// A durable workspace is read again by id whenever its binding is used, so the binding keeps
/// only what names it (id, title, repository, sources, timestamps), not its viewed or
/// presentation state or stack snapshots. A transient workspace exists only in its binding and
/// is recorded whole.
#[must_use]
pub fn bound_workspace(workspace: &ReviewWorkspace) -> ReviewWorkspace {
    if crate::scope::is_transient(workspace) {
        return workspace.clone();
    }
    ReviewWorkspace {
        id: workspace.id.clone(),
        title: workspace.title.clone(),
        repo_root: workspace.repo_root.clone(),
        sources: workspace.sources.clone(),
        created_at_ms: workspace.created_at_ms,
        updated_at_ms: workspace.updated_at_ms,
        viewed_files: Vec::new(),
        archived_at_ms: workspace.archived_at_ms,
        viewed_marks: Vec::new(),
        group_viewed_marks: BTreeMap::new(),
        viewed_threads: Vec::new(),
        reviewed_revisions: BTreeMap::new(),
        presentation: None,
        stack_snapshots: Vec::new(),
    }
}

/// `path:line`, `path:start-end`, `path`, or `the review` for an anchor.
///
/// Lines on the old side are followed by ` (old)`.
#[must_use]
pub fn location_label(anchor: &DraftAnchor) -> String {
    match anchor.kind {
        ReviewAnchorKind::Review => "the review".to_owned(),
        ReviewAnchorKind::File => anchor.file_path.clone(),
        ReviewAnchorKind::Range => {
            let (start, end, side) =
                if anchor.line_kind == ReviewLineKind::Removed || anchor.new_line.is_none() {
                    (
                        anchor.old_start.or(anchor.old_line),
                        anchor.old_end.or(anchor.old_line),
                        " (old)",
                    )
                } else {
                    (
                        anchor.new_start.or(anchor.new_line),
                        anchor.new_end.or(anchor.new_line),
                        "",
                    )
                };
            match (start, end) {
                (Some(start), Some(end)) if start != end => {
                    format!("{}:{start}-{end}{side}", anchor.file_path)
                }
                (_, Some(line)) | (Some(line), None) => {
                    format!("{}:{line}{side}", anchor.file_path)
                }
                (None, None) => anchor.file_path.clone(),
            }
        }
    }
}

fn revision_label(revision: &RevisionRef) -> String {
    match revision {
        RevisionRef::Commit { oid } => oid.clone(),
        RevisionRef::EmptyTree => "empty_tree".to_owned(),
        RevisionRef::Index => "index".to_owned(),
        RevisionRef::WorkingTree => "working_tree".to_owned(),
    }
}

const fn status_label(status: ReviewFileStatus) -> &'static str {
    match status {
        ReviewFileStatus::Modified => "modified",
        ReviewFileStatus::Added => "added",
        ReviewFileStatus::Deleted => "deleted",
        ReviewFileStatus::Renamed => "renamed",
        ReviewFileStatus::Copied => "copied",
        ReviewFileStatus::Unknown => "changed",
    }
}

/// Whether `review` shows pull requests (whose threads the review app reads).
fn has_pull_requests(review: &OpenReview) -> bool {
    review.workspace.sources.iter().any(|source| {
        matches!(
            source.kind,
            ReviewSourceKind::PullRequest { .. }
                | ReviewSourceKind::StackLayer { .. }
                | ReviewSourceKind::Stack { .. }
        )
    })
}

/// Refuse to `act` on the pull request thread `thread_id`: the tools change local threads only.
fn refuse_pull_thread(thread_id: &str, act: &str) -> Result<(), AssistantError> {
    if bcode_code_review_models::is_pull_thread_ref(thread_id) {
        return Err(AssistantError::Invalid(format!(
            "{thread_id} is a pull request thread on its forge; the review tools cannot {act} it \
             (they change the review's local threads only). The reviewer can do it in the review \
             app (Reply / Resolve on the thread) or on the forge; to note something for them, \
             draft a comment with code_review.add_comment."
        )));
    }
    Ok(())
}

fn checked_body(body: &str) -> Result<String, AssistantError> {
    let body = body.trim();
    if body.is_empty() {
        return Err(AssistantError::Invalid("the text is empty".to_owned()));
    }
    if body.len() > MAX_WRITE_BYTES {
        return Err(AssistantError::Invalid(format!(
            "the text is longer than {MAX_WRITE_BYTES} bytes"
        )));
    }
    Ok(body.to_owned())
}

/// `text` cut to at most `max` bytes on a character boundary, marked when cut.
fn bounded(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}
