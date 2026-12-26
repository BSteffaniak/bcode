//! Comparisons across a pull request's versions: looks (what a reviewer saw), layer deltas (what
//! changed in a layer between two versions, rebase taken out), and line marks (which lines of the
//! current diff are new since a baseline). See `docs/review-stack-history.md`.

use crate::{DeltaKind, FileSince, LayerDelta, ReviewCompareChoice};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Store operation that records looks (upserting by pull request, head, and kind).
pub const OP_REVIEW_LOOKS_RECORD: &str = "review.looks.record";
/// Store operation that lists the looks of some pull requests.
pub const OP_REVIEW_LOOKS_LIST: &str = "review.looks.list";

/// Reference namespace under which version heads are kept, so git does not collect them after a
/// force push drops them from their branch.
pub const VERSION_REF_NAMESPACE: &str = "refs/bcode-review/version";

/// Reference namespace under which the heads of looks are kept (apart from
/// [`VERSION_REF_NAMESPACE`], which fetched versions use, so releasing a pruned look never drops
/// a fetched version's ref).
pub const LOOK_REF_NAMESPACE: &str = "refs/bcode-review/looked";

/// Most distinct heads whose looks are kept per pull request; older heads are pruned.
pub const MAX_LOOK_HEADS_PER_PULL: usize = 32;

/// Most layers one [`ReviewCompareLayersRequest`](crate::ReviewCompareLayersRequest) compares.
pub const REVIEW_COMPARE_MAX_LAYERS: usize = 256;

impl ReviewCompareChoice {
    /// Whether nothing was chosen.
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// How a reviewer looked at a version of a pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LookKind {
    /// The layer was the current layer, with the screen focused, for the dwell time.
    Opened,
    /// A file of the layer was marked viewed.
    Viewed,
    /// A draft comment or reply was made on the layer.
    Commented,
    /// An AI ask was made on the layer.
    Asked,
    /// A review pass was completed, or the review was published.
    Pass,
    /// The forge reports a review (a verdict) by the reviewer on that commit.
    Reviewed,
}

impl LookKind {
    /// Every kind.
    pub const ALL: [Self; 6] = [
        Self::Opened,
        Self::Viewed,
        Self::Commented,
        Self::Asked,
        Self::Pass,
        Self::Reviewed,
    ];

    /// Whether the look shows engagement with the version (anything but opening it).
    #[must_use]
    pub const fn engaged(self) -> bool {
        !matches!(self, Self::Opened)
    }

    /// Stable name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Opened => "opened",
            Self::Viewed => "viewed",
            Self::Commented => "commented",
            Self::Asked => "asked",
            Self::Pass => "pass",
            Self::Reviewed => "reviewed",
        }
    }

    /// The kind named `name`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == name)
    }
}

/// One look: the reviewer saw this version of this pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerLook {
    /// Provider id.
    pub provider: String,
    /// Provider repository.
    pub repository: String,
    /// Pull request number.
    pub number: u64,
    /// The head the review showed.
    pub head_oid: String,
    /// Where that version's own change starts, when known.
    #[serde(default)]
    pub fork_oid: Option<String>,
    /// How.
    pub kind: LookKind,
    /// When, in milliseconds since the Unix epoch (the latest time for this head and kind).
    pub looked_at_ms: u64,
    /// The review it happened in, when durable.
    #[serde(default)]
    pub review_id: Option<String>,
}

/// Request payload for [`OP_REVIEW_LOOKS_RECORD`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordLayerLooksRequest {
    /// Absolute repository path.
    pub repo_path: PathBuf,
    /// Looks to record: a known look (same pull request, head, and kind) moves its time forward
    /// and gains what it did not know.
    pub looks: Vec<LayerLook>,
}

/// Response payload for [`OP_REVIEW_LOOKS_RECORD`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordLayerLooksResponse {
    /// Looks added or changed.
    pub recorded: usize,
    /// Heads no longer looked at after pruning (their kept refs can go).
    #[serde(default)]
    pub pruned_heads: Vec<String>,
}

/// Request payload for [`OP_REVIEW_LOOKS_LIST`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListLayerLooksRequest {
    /// Absolute repository path.
    pub repo_path: PathBuf,
    /// Provider id.
    pub provider: String,
    /// Provider repository.
    pub repository: String,
    /// Pull requests whose looks to list.
    pub numbers: Vec<u64>,
}

/// Response payload for [`OP_REVIEW_LOOKS_LIST`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListLayerLooksResponse {
    /// Their looks, oldest first per pull request.
    pub looks: Vec<LayerLook>,
}

impl DeltaKind {
    /// Whether the layer has something to review again.
    #[must_use]
    pub const fn has_changes(self) -> bool {
        matches!(
            self,
            Self::Changed | Self::NewToYou | Self::WithRebase | Self::Unavailable
        )
    }
}

impl FileSince {
    /// Whether the file is known to differ from the baseline: `false` for
    /// [`Self::ReplayConflict`] and [`Self::Unknown`] too.
    #[must_use]
    pub const fn changed(&self) -> bool {
        matches!(
            self,
            Self::Changed { .. } | Self::New { .. } | Self::Dropped
        )
    }
}

impl LayerDelta {
    /// How `path` changed: unchanged when not listed, so also for every path of a
    /// [`DeltaKind::NewToYou`] or [`DeltaKind::Unavailable`] delta, which list no files.
    #[must_use]
    pub fn file(&self, path: &str) -> FileSince {
        self.files
            .binary_search_by(|file| file.path.as_str().cmp(path))
            .map_or(FileSince::Unchanged, |index| {
                self.files[index].since.clone()
            })
    }

    /// Lines added and removed since the baseline, over every file.
    #[must_use]
    pub fn totals(&self) -> (u64, u64) {
        self.files
            .iter()
            .fold((0, 0), |(added, removed), file| match file.since {
                FileSince::Changed {
                    added: a,
                    removed: r,
                }
                | FileSince::New {
                    added: a,
                    removed: r,
                } => (added + u64::from(a), removed + u64::from(r)),
                _ => (added, removed),
            })
    }
}

/// An inclusive range of lines.
pub type LineSpan = (u32, u32);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DeltaFile, LayerPair, VersionPoint};

    #[test]
    fn a_delta_reports_unlisted_files_as_unchanged_and_sums_its_lines() {
        let delta = LayerDelta {
            pair: LayerPair {
                number: 1,
                from: None,
                to: VersionPoint {
                    head_oid: "b".into(),
                    fork_oid: None,
                },
            },
            kind: DeltaKind::Changed,
            replay_oid: Some("r".into()),
            files: vec![
                DeltaFile {
                    path: "a.rs".into(),
                    since: FileSince::Changed {
                        added: 3,
                        removed: 1,
                    },
                },
                DeltaFile {
                    path: "c.rs".into(),
                    since: FileSince::New {
                        added: 2,
                        removed: 0,
                    },
                },
                DeltaFile {
                    path: "d.rs".into(),
                    since: FileSince::Dropped,
                },
            ],
        };
        assert_eq!(delta.file("b.rs"), FileSince::Unchanged);
        assert!(delta.file("d.rs").changed());
        assert_eq!(delta.totals(), (5, 1));
        assert_eq!(LookKind::parse("pass"), Some(LookKind::Pass));
        assert!(!LookKind::Opened.engaged() && LookKind::Reviewed.engaged());
    }
}
