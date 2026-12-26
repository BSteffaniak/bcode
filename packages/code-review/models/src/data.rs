//! Lazy, revision-pinned review data contracts (Code Review V2 data layer).
//!
//! These operations are additive to `code-review/v1`. Each one is bounded: none returns
//! the whole review. A client resolves a workspace's sources to [`ResolvedSource`] values once
//! (`sources-resolve`), lists each source's files (`index-get`), and then loads
//! hunks per file (`file-hunks-get`) and context lines per range
//! (`blob-lines-get`) on demand.
//!
//! Paged operations take an opaque `cursor` returned by the previous page and a `limit` that the
//! service clamps to the operation's maximum page size. A cursor is only valid for the same
//! request parameters; when the underlying listing changed between pages, the service rejects the
//! cursor with the `cursor_stale` error code and the client restarts from the first page.

use crate::ReviewSourceKind;
use crate::{
    ResolvedSource, ReviewBlobRef, ReviewChangeCount, ReviewIndexEntry, ReviewIndexFlag,
    RevisionRef,
};
use serde::{Deserialize, Serialize};

/// Default page size for `index-get`.
pub const REVIEW_INDEX_DEFAULT_PAGE_SIZE: u32 = 1_000;
/// Maximum page size for `index-get`.
pub const REVIEW_INDEX_MAX_PAGE_SIZE: u32 = 5_000;
/// Default page size for the search and log operations.
pub const REVIEW_SEARCH_DEFAULT_PAGE_SIZE: u32 = 50;
/// Maximum page size for the search and log operations.
pub const REVIEW_SEARCH_MAX_PAGE_SIZE: u32 = 500;
/// Default context lines around each hunk for `file-hunks-get`.
pub const REVIEW_HUNKS_DEFAULT_CONTEXT: u32 = 3;
/// Maximum context lines around each hunk for `file-hunks-get`.
pub const REVIEW_HUNKS_MAX_CONTEXT: u32 = 1_000;
/// Default diff-line budget for `file-hunks-get` before the response is truncated.
pub const REVIEW_HUNKS_DEFAULT_MAX_LINES: u32 = 20_000;
/// Maximum diff-line budget for `file-hunks-get`.
pub const REVIEW_HUNKS_MAX_LINES: u32 = 200_000;
/// Maximum line count for one `blob-lines-get` request.
pub const REVIEW_BLOB_LINES_MAX_COUNT: u32 = 5_000;

/// Error code: a paged cursor no longer matches the listing it was issued for.
pub const REVIEW_ERROR_CURSOR_STALE: &str = "cursor_stale";
/// Error code: a repository-relative path was rejected by path confinement.
pub const REVIEW_ERROR_PATH_REJECTED: &str = "path_rejected";
/// Error code: the requested object, revision, or path does not exist.
pub const REVIEW_ERROR_NOT_FOUND: &str = "not_found";
/// Error code: the requested content exceeds a service bound.
pub const REVIEW_ERROR_TOO_LARGE: &str = "too_large";
/// Error code: the request was malformed or used an unsupported combination.
pub const REVIEW_ERROR_INVALID_REQUEST: &str = "invalid_request";
/// Error code: a git command failed.
pub const REVIEW_ERROR_GIT_FAILED: &str = "git_failed";
/// Diagnostic code: the source needs a review-source provider answer that the request did not
/// carry (no provider plugin is enabled, or the client did not ask one).
pub const REVIEW_DIAGNOSTIC_PROVIDER_REQUIRED: &str = "provider_required";
/// Diagnostic code: the source kind is unknown to this version and was preserved unchanged.
pub const REVIEW_DIAGNOSTIC_UNSUPPORTED_SOURCE: &str = "unsupported_source_kind";
/// Diagnostic code: a source could not be resolved, for example because a revision does not exist
/// locally or the source names no commits or paths.
pub const REVIEW_DIAGNOSTIC_UNRESOLVED_REVISION: &str = "unresolved_revision";

impl RevisionRef {
    /// Build a commit revision from a full object id.
    #[must_use]
    pub fn commit(oid: impl Into<String>) -> Self {
        Self::Commit { oid: oid.into() }
    }

    /// Return the commit object id, when this side is a commit.
    #[must_use]
    pub fn commit_oid(&self) -> Option<&str> {
        match self {
            Self::Commit { oid } => Some(oid),
            Self::EmptyTree | Self::Index | Self::WorkingTree => None,
        }
    }

    /// Whether this side's content can change without a new commit (index or working tree).
    #[must_use]
    pub const fn is_live(&self) -> bool {
        matches!(self, Self::Index | Self::WorkingTree)
    }
}

/// Ordered description of a selected-commit source and, when requested, its exact aggregate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitSeriesResolution {
    /// Members in selection order; each has a part position and its commit as head.
    pub members: Vec<ResolvedSource>,
    /// Exact combined diff, with no part position. Absent if unavailable, or if not requested
    /// for a selection that is not contiguous.
    pub combined: Option<ResolvedSource>,
    /// Why an exact combined diff could not be produced, when known.
    pub unavailable: Option<String>,
    /// Whether the selection is a contiguous chain.
    pub contiguous: bool,
}

/// Upper bound on the commit count reported by
/// [`ReviewRepoStateResponse::ahead`](crate::ReviewRepoStateResponse::ahead).
pub const REVIEW_REPO_STATE_MAX_AHEAD: u32 = 10_000;

impl ReviewChangeCount {
    /// Whether nothing changed.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.files == 0
    }
}

/// Viewed-mark identity recorded for an absent side.
pub const VIEWED_ABSENT_SIDE: &str = "absent";

impl ReviewBlobRef {
    /// Return the object id, when this side is an object.
    #[must_use]
    pub fn oid(&self) -> Option<&str> {
        match self {
            Self::Object { oid } => Some(oid),
            Self::WorkingTree | Self::Absent => None,
        }
    }

    /// Return the identity recorded by a viewed mark: the object id, [`VIEWED_ABSENT_SIDE`] for
    /// an absent side, and `None` for working-tree content (whose identity is not pinned).
    #[must_use]
    pub fn viewed_identity(&self) -> Option<String> {
        match self {
            Self::Object { oid } => Some(oid.clone()),
            Self::Absent => Some(VIEWED_ABSENT_SIDE.to_string()),
            Self::WorkingTree => None,
        }
    }
}

impl ReviewIndexEntry {
    /// Whether the entry carries `flag`.
    #[must_use]
    pub fn has(&self, flag: ReviewIndexFlag) -> bool {
        self.flags.contains(&flag)
    }
}

/// Maximum paths one `patch-ids-get` request may name.
pub const REVIEW_PATCH_IDS_MAX_PATHS: usize = 500;
/// Maximum comments one `comments-follow` request may name.
pub const REVIEW_FOLLOW_MAX_COMMENTS: usize = 2_000;
/// Maximum original lines `comments-follow` returns per comment.
pub const REVIEW_FOLLOW_MAX_LINES: usize = 20;
/// Maximum characters of each original line `comments-follow` returns.
pub const REVIEW_FOLLOW_MAX_LINE_CHARS: usize = 400;
/// Upper bound on [`crate::ReviewRevisionsCompareResponse::commits_ahead`].
pub const REVIEW_REVISIONS_MAX_AHEAD: u32 = 10_000;

/// Whether a source kind is resolved by a review-source provider plugin.
#[must_use]
pub const fn source_kind_requires_provider(kind: &ReviewSourceKind) -> bool {
    matches!(
        kind,
        ReviewSourceKind::PullRequest { .. }
            | ReviewSourceKind::StackLayer { .. }
            | ReviewSourceKind::Stack { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ResolvedSourceMode;

    #[test]
    fn revision_refs_round_trip_with_kind_tags() {
        let refs = [
            RevisionRef::commit("abc"),
            RevisionRef::EmptyTree,
            RevisionRef::Index,
            RevisionRef::WorkingTree,
        ];
        let json = serde_json::to_string(&refs).unwrap();
        assert_eq!(
            json,
            r#"[{"kind":"commit","oid":"abc"},{"kind":"empty_tree"},{"kind":"index"},{"kind":"working_tree"}]"#
        );
        let decoded: Vec<RevisionRef> = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, refs);
        assert!(RevisionRef::Index.is_live() && !RevisionRef::commit("a").is_live());
    }

    #[test]
    fn resolved_source_defaults_optional_fields() {
        let decoded: ResolvedSource = serde_json::from_str(
            r#"{"source_id":"s","base":{"kind":"index"},"head":{"kind":"working_tree"}}"#,
        )
        .unwrap();
        assert_eq!(decoded.mode, ResolvedSourceMode::Diff);
        assert!(decoded.paths.is_empty() && decoded.part.is_none());
    }

    #[test]
    fn blob_viewed_identity_distinguishes_absent_from_unknown() {
        assert_eq!(
            ReviewBlobRef::Object { oid: "o".into() }.viewed_identity(),
            Some("o".to_string())
        );
        assert_eq!(
            ReviewBlobRef::Absent.viewed_identity(),
            Some(VIEWED_ABSENT_SIDE.to_string())
        );
        assert_eq!(ReviewBlobRef::WorkingTree.viewed_identity(), None);
    }
}
