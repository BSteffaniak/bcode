//! What an answer of `comments-follow` means for a comment: one rule for the review app's
//! document and for [`crate::places`], so the card, the threads panel, the agent tools and
//! publishing never disagree about where a comment is.

use crate::document::{AnchorLines, OutdatedReason};
use crate::session::CommitSeriesState;
use bcode_code_review_models::{
    DraftAnchor, ResolvedSource, ReviewFollowOutcome, ReviewFollowedComment, ReviewGroupKey,
    ReviewLineSide,
};
use std::collections::BTreeMap;

/// The file of a comment in the version under review.
#[derive(Debug, Clone, Copy)]
pub struct FileNow<'a> {
    /// Its path.
    pub path: &'a str,
    /// The content of its old side, when that is a blob.
    pub old_blob: Option<&'a str>,
    /// The content of its new side, when that is a blob (or known otherwise).
    pub new_blob: Option<&'a str>,
    /// The commit under review, when the head is one.
    pub head: Option<&'a str>,
}

/// What is known from `comments-follow` about a comment.
#[derive(Debug, Clone, Copy)]
pub enum Asked<'a> {
    /// Nothing was asked: see [`needs_answer`].
    No,
    /// The answer is outstanding.
    Waiting,
    /// There is no answer after several tries.
    Failed,
    /// The answer.
    Answered(&'a ReviewFollowedComment),
}

/// Where a comment's lines are in the file under review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinesNow {
    /// At the anchor's own lines. `exact` when they are known to be the commented ones, else the
    /// diff must still show a line of that kind there.
    Own { exact: bool },
    /// Unchanged, at these lines.
    At(AnchorLines),
    /// Being looked for.
    Following,
    /// Not known, since content could not be read. This says nothing about the lines.
    Unknown,
    /// Not there.
    Outdated(OutdatedReason),
}

/// Whether the file under review still has the content `anchor` was made on, on every side whose
/// content the anchor records. Without a recorded blob, the head commit names the content.
fn is_own_content(anchor: &DraftAnchor, lines: &AnchorLines, file: &FileNow<'_>) -> bool {
    let (end, other) = match lines.end_side {
        ReviewLineSide::New => (file.new_blob, file.old_blob),
        ReviewLineSide::Old => (file.old_blob, file.new_blob),
    };
    if let Some(made) = &anchor.blob_oid {
        return end == Some(made)
            && anchor
                .other_blob_oid
                .as_deref()
                .is_none_or(|made| other == Some(made));
    }
    anchor
        .head_oid
        .as_deref()
        .zip(file.head)
        .is_none_or(|(made, head)| made == head)
}

/// Whether `comments-follow` must be asked where `lines` are: not while the file has the
/// content of the comment. A removed line is always asked for, since it can stand in the base
/// and not be removed any more.
pub fn needs_answer(anchor: &DraftAnchor, lines: &AnchorLines, file: &FileNow<'_>) -> bool {
    lines.end_side == ReviewLineSide::Old || !is_own_content(anchor, lines, file)
}

/// Where `lines` of `anchor` are in `file`.
pub fn lines_now(
    anchor: &DraftAnchor,
    lines: &AnchorLines,
    file: &FileNow<'_>,
    asked: Asked<'_>,
) -> LinesNow {
    let own = is_own_content(anchor, lines, file);
    if own && !needs_answer(anchor, lines, file) {
        return LinesNow::Own {
            exact: anchor.blob_oid.is_some(),
        };
    }
    let unknown = if anchor.blob_oid.is_some() {
        OutdatedReason::ContentChanged
    } else {
        OutdatedReason::RevisionChanged
    };
    let answer = match asked {
        Asked::Answered(answer) => answer,
        Asked::Waiting => return LinesNow::Following,
        Asked::No | Asked::Failed => return LinesNow::Unknown,
    };
    match answer.outcome {
        ReviewFollowOutcome::Unreadable => return LinesNow::Unknown,
        ReviewFollowOutcome::Changed => return LinesNow::Outdated(OutdatedReason::LineChanged),
        outcome if own => {
            return LinesNow::Own {
                exact: outcome == ReviewFollowOutcome::Found,
            };
        }
        _ => {}
    }
    if answer.path.as_deref().is_some_and(|path| path != file.path) {
        // The lines are in a file the review does not show.
        return LinesNow::Outdated(OutdatedReason::FileMissing);
    }
    match answer.outcome {
        ReviewFollowOutcome::Found => {
            let old = answer.old_start.zip(answer.old_end);
            let new = answer.new_start.zip(answer.new_end);
            let end = match lines.end_side {
                ReviewLineSide::Old => old,
                ReviewLineSide::New => new,
            };
            if end.is_some() {
                LinesNow::At(AnchorLines { old, new, ..*lines })
            } else {
                LinesNow::Outdated(unknown)
            }
        }
        ReviewFollowOutcome::Unclear => LinesNow::Outdated(OutdatedReason::PlaceUnclear),
        ReviewFollowOutcome::FileMissing => LinesNow::Outdated(OutdatedReason::FileMissing),
        _ => LinesNow::Outdated(unknown),
    }
}

/// What is said of a comment whose file the review does not show.
pub fn without_file(asked: Asked<'_>) -> LinesNow {
    match asked {
        Asked::Waiting => LinesNow::Following,
        Asked::Failed => LinesNow::Unknown,
        Asked::Answered(answer) if answer.outcome == ReviewFollowOutcome::Unreadable => {
            LinesNow::Unknown
        }
        Asked::No | Asked::Answered(_) => LinesNow::Outdated(OutdatedReason::FileMissing),
    }
}

/// The group of a series `anchor` belongs to: the one it names, or the one an anchor written
/// before its source was a series belongs to. `None` for an anchor outside every series.
pub fn series_group(
    anchor: &DraftAnchor,
    series: &BTreeMap<String, CommitSeriesState>,
) -> Option<ReviewGroupKey> {
    anchor.group.clone().or_else(|| {
        series
            .get(anchor.source_id.as_deref()?)?
            .legacy_group(anchor)
    })
}

/// The indices in `resolved` of the groups `anchor` may belong to: its own group, or those of
/// its source. An anchor of a series never belongs to another of its groups.
pub fn groups_of(
    anchor: &DraftAnchor,
    resolved: &[ResolvedSource],
    series: &BTreeMap<String, CommitSeriesState>,
) -> Vec<usize> {
    let group = series_group(anchor, series);
    let belongs = |source: &ResolvedSource| match (&group, &anchor.source_id) {
        (Some(group), _) => {
            ReviewGroupKey::for_resolved(source, series.contains_key(&source.source_id)) == *group
        }
        (None, Some(id)) => source.source_id == *id && !series.contains_key(id),
        (None, None) => true,
    };
    (0..resolved.len())
        .filter(|index| belongs(&resolved[*index]))
        .collect()
}
