//! Following comments (`comments-follow`) and pinning working-tree content (`content-pin`).
//!
//! A comment's original place is a range of lines of one blob (of two for a selection over both
//! sides of a diff). Its place now comes from comparing that blob with the same side of the
//! version under review, whatever versions lie between them, so rebases and reverts need no
//! history. Comments with the same two contents share one comparison.
//!
//! A comment on a removed line is about its removal, so its line must also still be removed by
//! the diff under review. Content that cannot be read is an answer for its own comments only.

use super::blob::{BlobService, BlobText};
use super::index::{DIFF_COMMON, revision_args};
use super::{DataError, git, lock};
use crate::document::{AnchorLines, AnchorTarget, target_of};
use crate::follow::{Followed, Follower};
use bcode_code_review_models::{
    DraftAnchor, REVIEW_FOLLOW_MAX_COMMENTS, REVIEW_FOLLOW_MAX_LINE_CHARS, REVIEW_FOLLOW_MAX_LINES,
    ReviewBlobSelector, ReviewCommentsFollowRequest, ReviewCommentsFollowResponse,
    ReviewContentPinRequest, ReviewContentPinResponse, ReviewFollowComment, ReviewFollowOutcome,
    ReviewFollowedComment, ReviewLineKind, ReviewLineSide, ReviewOriginalLine, RevisionRef,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Most original commits one request looks for renames from; each takes a `git diff`.
const MAX_RENAME_SCANS: usize = 32;
/// Most files one `git diff` for removed lines names.
const MAX_DIFF_PATHS: usize = 500;
/// Most lines of a selection over both sides compared to tell its unchanged lines apart.
const MAX_SELECTION_LINES: usize = 2_000;

/// Where a file's text is read from, comparable so equal places are read once.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Place {
    Blob(String),
    /// A revision (commit id, or a word for the index and the working tree) and a path.
    Path(String, String),
}

impl Place {
    fn new(revision: &RevisionRef, path: &str) -> Option<Self> {
        let revision = match revision {
            RevisionRef::Commit { oid } => oid.clone(),
            RevisionRef::Index => "index".to_owned(),
            RevisionRef::WorkingTree => "working-tree".to_owned(),
            RevisionRef::EmptyTree => return None,
        };
        Some(Self::Path(revision, path.to_owned()))
    }

    fn selector(&self) -> ReviewBlobSelector {
        match self {
            Self::Blob(oid) => ReviewBlobSelector::Object { oid: oid.clone() },
            Self::Path(revision, path) => ReviewBlobSelector::Revision {
                revision: match revision.as_str() {
                    "index" => RevisionRef::Index,
                    "working-tree" => RevisionRef::WorkingTree,
                    oid => RevisionRef::Commit {
                        oid: oid.to_owned(),
                    },
                },
                path: path.clone(),
            },
        }
    }
}

/// Reads texts for one request; the blob service is locked only while one is read.
struct Texts<'a> {
    blobs: &'a Mutex<BlobService>,
    root: &'a Path,
}

/// A text, or why there is none.
enum Text {
    Here(Arc<BlobText>),
    Missing,
    /// Too large, or not text.
    Opaque,
    /// Reading failed; another try may work.
    Failed,
}

impl Texts<'_> {
    fn read(&self, place: &Place) -> Text {
        let text = lock(self.blobs).text(self.root, &place.selector());
        match text {
            Ok(text) if text.is_binary() => Text::Opaque,
            Ok(text) => Text::Here(text),
            Err(DataError::TooLarge(_)) => Text::Opaque,
            Err(DataError::Git(_) | DataError::Io(_)) => Text::Failed,
            Err(_) => Text::Missing,
        }
    }

    fn first_present(&self, mut places: impl Iterator<Item = Place>) -> Option<Place> {
        places.find(|place| !matches!(self.read(place), Text::Missing))
    }

    /// The original content at `place`. A recorded object that Git pruned is still known while
    /// the file has the same bytes: `current` is it then.
    fn original(&self, place: &Place, current: Option<&Text>) -> Text {
        let text = self.read(place);
        let (Text::Missing, Place::Blob(oid), Some(Text::Here(current))) = (&text, place, current)
        else {
            return text;
        };
        let args = ["hash-object", "--no-filters", "--stdin"];
        match git::output_with_bytes(self.root, &args, current.bytes()) {
            Ok(id) if String::from_utf8_lossy(&id).trim() == oid => Text::Here(Arc::clone(current)),
            Ok(_) => Text::Missing,
            Err(_) => Text::Failed,
        }
    }
}

/// One side of one comment to follow.
struct Task {
    comment: usize,
    /// Whether this is the side the comment ends on (else the other side of a selection).
    end: bool,
    range: (u32, u32),
}

/// What following one side gave.
struct Side {
    followed: Option<Followed>,
    range: (u32, u32),
    /// The original lines: all of a selection's side up to [`MAX_SELECTION_LINES`], else the
    /// first [`REVIEW_FOLLOW_MAX_LINES`].
    lines: Vec<String>,
}

/// Where every comment's lines are.
pub fn follow(
    blobs: &Mutex<BlobService>,
    root: &Path,
    request: &ReviewCommentsFollowRequest,
) -> Result<ReviewCommentsFollowResponse, DataError> {
    if request.comments.len() > REVIEW_FOLLOW_MAX_COMMENTS {
        return Err(DataError::InvalidRequest(format!(
            "at most {REVIEW_FOLLOW_MAX_COMMENTS} comments per request"
        )));
    }
    let texts = Texts { blobs, root };
    let paths = current_paths(&texts, &request.comments);
    let mut tasks: BTreeMap<(Place, Option<Place>), Vec<Task>> = BTreeMap::new();
    for (index, comment) in request.comments.iter().enumerate() {
        let AnchorTarget::Lines(lines) = target_of(&comment.anchor) else {
            continue;
        };
        for (side, range) in followed_sides(&lines) {
            let Some(original) = original_place(&comment.anchor, &lines, side) else {
                continue;
            };
            let current = paths[index]
                .as_ref()
                .and_then(|path| current_place(&texts, comment, path, side));
            tasks.entry((original, current)).or_default().push(Task {
                comment: index,
                end: side == lines.end_side,
                range,
            });
        }
    }
    let mut sides: Vec<[Option<Side>; 2]> = request.comments.iter().map(|_| [None, None]).collect();
    let mut failed = BTreeSet::new();
    for ((original, current), tasks) in tasks {
        let current = current.map(|place| texts.read(&place));
        let original = texts.original(&original, current.as_ref());
        if matches!(current, Some(Text::Failed)) || matches!(original, Text::Failed) {
            failed.extend(tasks.iter().map(|task| task.comment));
        }
        let Text::Here(original) = original else {
            continue;
        };
        let original = original.raw_lines();
        let ranges: Vec<(u32, u32)> = tasks.iter().map(|task| task.range).collect();
        let answers = match current {
            Some(Text::Here(current)) => Follower::new(&original, &current.raw_lines())
                .follow(&ranges)
                .into_iter()
                .map(Some)
                .collect(),
            Some(Text::Opaque) => vec![Some(Followed::Unclear); ranges.len()],
            Some(Text::Missing | Text::Failed) | None => vec![None; ranges.len()],
        };
        for (task, followed) in tasks.into_iter().zip(answers) {
            let (start, end) = task.range;
            let first = usize::try_from(start.max(1) - 1).unwrap_or(usize::MAX);
            let last = usize::try_from(end)
                .unwrap_or(usize::MAX)
                .min(original.len());
            let Some(lines) = original.get(first..last).filter(|_| start > 0) else {
                continue;
            };
            sides[task.comment][usize::from(!task.end)] = Some(Side {
                followed,
                range: task.range,
                lines: lines
                    .iter()
                    .take(MAX_SELECTION_LINES)
                    .map(|line| {
                        String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(line))
                            .into_owned()
                    })
                    .collect(),
            });
        }
    }
    let removed = still_removed(&texts, &request.comments, &paths, &sides);
    Ok(ReviewCommentsFollowResponse {
        comments: request
            .comments
            .iter()
            .enumerate()
            .zip(paths)
            .zip(sides)
            .map(|(((index, comment), path), sides)| {
                let mut answer = answer(&comment.anchor, path, sides);
                match removed.get(&index) {
                    Some(Removal::Removed) => keep_removed(&comment.anchor, &mut answer),
                    Some(Removal::Back) => without_place(&mut answer, ReviewFollowOutcome::Changed),
                    Some(Removal::Unknown) => {
                        failed.insert(index);
                    }
                    None => {}
                }
                if failed.contains(&index) {
                    without_place(&mut answer, ReviewFollowOutcome::Unreadable);
                }
                answer
            })
            .collect(),
    })
}

/// Whether a removed line that was commented on is still removed.
#[derive(Clone, Copy)]
enum Removal {
    Removed,
    Back,
    Unknown,
}

/// The base file and line of a comment on a removed line, when its line is known there: where it
/// was followed to, or its own number for an anchor that does not say it was made elsewhere.
fn removed_line(
    texts: &Texts<'_>,
    comment: &ReviewFollowComment,
    path: &str,
    [end, _]: &[Option<Side>; 2],
) -> Option<(String, u32)> {
    let AnchorTarget::Lines(lines) = target_of(&comment.anchor) else {
        return None;
    };
    if lines.end_side != ReviewLineSide::Old {
        return None;
    }
    let line = match end {
        Some(Side {
            followed: Some(Followed::At(at)),
            range,
            ..
        }) => at + (range.1 - range.0),
        None if names_no_other_content(&comment.anchor, &comment.head) => lines.end_line(),
        Some(_) | None => return None,
    };
    match current_place(texts, comment, path, ReviewLineSide::Old)? {
        Place::Path(_, base_path) => Some((base_path, line)),
        Place::Blob(_) => None,
    }
}

/// Whether `anchor` records no content, or only the commit under review.
fn names_no_other_content(anchor: &DraftAnchor, head: &RevisionRef) -> bool {
    anchor.blob_oid.is_none()
        && anchor
            .head_oid
            .as_deref()
            .zip(head.commit_oid())
            .is_none_or(|(made, head)| made == head)
}

/// Whether each comment on a removed line whose line is known in the base is on a line the diff
/// under review still removes. One `git diff` per pair of versions and [`MAX_DIFF_PATHS`] files.
fn still_removed(
    texts: &Texts<'_>,
    comments: &[ReviewFollowComment],
    paths: &[Option<String>],
    sides: &[[Option<Side>; 2]],
) -> BTreeMap<usize, Removal> {
    type Asked = Vec<(usize, u32)>;
    /// By the file's names in the two versions.
    type Files = BTreeMap<(String, String), Asked>;
    // By pair of versions, with the first comment that names it.
    let mut pairs: BTreeMap<String, (usize, Files)> = BTreeMap::new();
    for (index, comment) in comments.iter().enumerate() {
        let Some(path) = &paths[index] else { continue };
        let Some((base_path, line)) = removed_line(texts, comment, path, &sides[index]) else {
            continue;
        };
        pairs
            .entry(format!("{:?} {:?}", comment.base, comment.head))
            .or_insert_with(|| (index, BTreeMap::new()))
            .1
            .entry((base_path, path.clone()))
            .or_default()
            .push((index, line));
    }
    let mut answers = BTreeMap::new();
    for (first, files) in pairs.into_values() {
        let (base, head) = (&comments[first].base, &comments[first].head);
        let files: Vec<_> = files.into_iter().collect();
        let removed_in = |files: &[((String, String), Asked)]| {
            let names: BTreeSet<&str> = files
                .iter()
                .flat_map(|((base_path, path), _)| [base_path.as_str(), path.as_str()])
                .collect();
            removed_lines(texts.root, base, head, &names)
        };
        for files in files.chunks(MAX_DIFF_PATHS / 2) {
            let together = removed_in(files);
            for (at, ((base_path, _), asked)) in files.iter().enumerate() {
                // One file that cannot be read fails the diff of all of them.
                let alone =
                    (together.is_err() && files.len() > 1).then(|| removed_in(&files[at..=at]));
                let removed = alone.as_ref().unwrap_or(&together);
                for (index, line) in asked {
                    let answer = match removed {
                        Err(_) => Removal::Unknown,
                        Ok(removed) if removed.contains(&(base_path.clone(), *line)) => {
                            Removal::Removed
                        }
                        Ok(_) => Removal::Back,
                    };
                    answers.insert(*index, answer);
                }
            }
        }
    }
    answers
}

/// The removed lines of the files `names`, by the path they have in `base`.
fn removed_lines(
    root: &Path,
    base: &RevisionRef,
    head: &RevisionRef,
    names: &BTreeSet<&str>,
) -> Result<BTreeSet<(String, u32)>, DataError> {
    for name in names {
        git::validate_relative_path(name)?;
    }
    let mut args: Vec<String> = ["diff", "--src-prefix=a/", "--dst-prefix=b/", "--unified=0"]
        .into_iter()
        .chain(DIFF_COMMON)
        .map(str::to_owned)
        .collect();
    args.extend(revision_args(root, base, head)?);
    args.push("--".to_owned());
    args.extend(names.iter().map(|name| (*name).to_owned()));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = git::output(root, &args)?;
    let files = bcode_git::diff::parse_unified_diff(&String::from_utf8_lossy(&output))
        .map_err(|error| DataError::Git(format!("failed to parse diff: {error}")))?;
    let mut removed = BTreeSet::new();
    for file in files {
        let Some(path) = file.old_path else { continue };
        removed.extend(
            file.hunks
                .iter()
                .flat_map(|hunk| &hunk.lines)
                .filter(|line| line.kind == bcode_git::models::DiffLineKind::Removed)
                .filter_map(|line| Some((path.clone(), line.old_line?))),
        );
    }
    Ok(removed)
}

/// An anchor that names no other content keeps its lines while its line is still removed.
fn keep_removed(anchor: &DraftAnchor, answer: &mut ReviewFollowedComment) {
    let AnchorTarget::Lines(lines) = target_of(anchor) else {
        return;
    };
    if answer.outcome == ReviewFollowOutcome::Unavailable && anchor.blob_oid.is_none() {
        answer.outcome = ReviewFollowOutcome::Found;
        (answer.old_start, answer.old_end) = lines.old.unzip();
        (answer.new_start, answer.new_end) = lines.new.unzip();
    }
}

/// `answer` with `outcome` and no lines.
const fn without_place(answer: &mut ReviewFollowedComment, outcome: ReviewFollowOutcome) {
    answer.outcome = outcome;
    (answer.old_start, answer.old_end) = (None, None);
    (answer.new_start, answer.new_end) = (None, None);
}

/// The sides of `lines` to follow with their ranges: the side the comment ends on, and for a
/// selection over both sides the other one. A single unchanged line is the same on both.
fn followed_sides(lines: &AnchorLines) -> Vec<(ReviewLineSide, (u32, u32))> {
    let other = match lines.end_side {
        ReviewLineSide::Old => ReviewLineSide::New,
        ReviewLineSide::New => ReviewLineSide::Old,
    };
    let range = |side| match side {
        ReviewLineSide::Old => lines.old,
        ReviewLineSide::New => lines.new,
    };
    [
        (lines.end_side, range(lines.end_side)),
        (other, range(other).filter(|_| lines.is_range)),
    ]
    .into_iter()
    .filter_map(|(side, range)| Some((side, range?)))
    .collect()
}

/// Where `side`'s original content is: the recorded blob, or for the new side of an anchor
/// without one, the file at the recorded head.
fn original_place(
    anchor: &DraftAnchor,
    lines: &AnchorLines,
    side: ReviewLineSide,
) -> Option<Place> {
    let recorded = if side == lines.end_side {
        &anchor.blob_oid
    } else {
        &anchor.other_blob_oid
    };
    if let Some(oid) = recorded {
        return Some(Place::Blob(oid.clone()));
    }
    let head = anchor.head_oid.as_ref()?;
    (side == ReviewLineSide::New).then(|| Place::Path(head.clone(), anchor.file_path.clone()))
}

/// Where `side`'s content under review is; the old side may still have an older name.
fn current_place(
    texts: &Texts<'_>,
    comment: &ReviewFollowComment,
    path: &str,
    side: ReviewLineSide,
) -> Option<Place> {
    match side {
        ReviewLineSide::New => Place::new(&comment.head, path),
        ReviewLineSide::Old => {
            if let Some(old_path) = &comment.old_path {
                return Place::new(&comment.base, old_path);
            }
            texts.first_present(
                [path, comment.anchor.file_path.as_str()]
                    .into_iter()
                    .filter_map(|path| Place::new(&comment.base, path)),
            )
        }
    }
}

/// Every comment's file in the version under review: the path given or the original path while
/// the file is there, or the path it was renamed to since the original commit. A file renamed
/// and changed a lot since the review's base is listed as one deleted and one added file, so a
/// given path may name the deleted one.
fn current_paths(texts: &Texts<'_>, comments: &[ReviewFollowComment]) -> Vec<Option<String>> {
    let mut present: BTreeMap<Place, bool> = BTreeMap::new();
    let mut renames: BTreeMap<(String, String), BTreeMap<String, String>> = BTreeMap::new();
    let mut paths = Vec::with_capacity(comments.len());
    for comment in comments {
        let original = &comment.anchor.file_path;
        let listed = comment.path.as_ref().unwrap_or(original);
        match target_of(&comment.anchor) {
            AnchorTarget::Review => {
                paths.push(None);
                continue;
            }
            // Removed lines are in the base, whether or not the file still is.
            AnchorTarget::Lines(lines)
                if comment.path.is_some() && lines.end_side == ReviewLineSide::Old =>
            {
                paths.push(comment.path.clone());
                continue;
            }
            AnchorTarget::File | AnchorTarget::Lines(_) => {}
        }
        let here = Place::new(&comment.head, listed).is_some_and(|place| {
            *present
                .entry(place.clone())
                .or_insert_with(|| !matches!(texts.read(&place), Text::Missing))
        });
        if here {
            paths.push(Some(listed.clone()));
            continue;
        }
        let Some(made) = &comment.anchor.head_oid else {
            paths.push(comment.path.clone());
            continue;
        };
        let key = (made.clone(), format!("{:?}", comment.head));
        if !renames.contains_key(&key) && renames.len() < MAX_RENAME_SCANS {
            renames.insert(
                key.clone(),
                renamed_since(texts.root, made, &comment.head).unwrap_or_default(),
            );
        }
        paths.push(
            renames
                .get(&key)
                .and_then(|renames| renames.get(original))
                .or(comment.path.as_ref())
                .cloned(),
        );
    }
    paths
}

/// The new path of every file renamed between commit `made` and `head`, by old path.
fn renamed_since(
    root: &Path,
    made: &str,
    head: &RevisionRef,
) -> Result<BTreeMap<String, String>, DataError> {
    git::validate_oid(made)?;
    let mut args = ["diff", "--raw", "-z", "--diff-filter=R", "-l1000"]
        .into_iter()
        .chain(DIFF_COMMON)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let made = RevisionRef::Commit {
        oid: made.to_owned(),
    };
    args.extend(revision_args(root, &made, head)?);
    args.push("--".to_owned());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let tokens = git::split_nul(&git::output(root, &args)?);
    // Each record is `:modes ids R<score>`, the old path, and the new path.
    Ok(tokens
        .as_chunks::<3>()
        .0
        .iter()
        .map(|[_, old, new]| (old.clone(), new.clone()))
        .collect())
}

/// Put the followed sides of one comment together.
fn answer(
    anchor: &DraftAnchor,
    path: Option<String>,
    [end, other]: [Option<Side>; 2],
) -> ReviewFollowedComment {
    let mut answer = ReviewFollowedComment {
        outcome: ReviewFollowOutcome::Unavailable,
        path,
        old_start: None,
        old_end: None,
        new_start: None,
        new_end: None,
        original: Vec::new(),
        omitted: 0,
    };
    let AnchorTarget::Lines(lines) = target_of(anchor) else {
        answer.outcome = if answer.path.is_some() {
            ReviewFollowOutcome::Found
        } else {
            ReviewFollowOutcome::FileMissing
        };
        return answer;
    };
    let selection = followed_sides(&lines).len() > 1;
    let file_missing = answer.path.is_none();
    let Some(end) = end else {
        if file_missing {
            answer.outcome = ReviewFollowOutcome::FileMissing;
        }
        return answer;
    };
    let original = original_lines(anchor, &lines, &end, other.as_ref());
    let total = original
        .len()
        .max(usize::try_from(end.range.1.saturating_sub(end.range.0) + 1).unwrap_or(usize::MAX));
    answer.original = original;
    answer.original.truncate(REVIEW_FOLLOW_MAX_LINES);
    answer.omitted = u32::try_from(total - answer.original.len()).unwrap_or(u32::MAX);
    if file_missing {
        answer.outcome = ReviewFollowOutcome::FileMissing;
        return answer;
    }
    let mut sides = vec![(lines.end_side, &end)];
    if selection {
        let Some(other) = &other else {
            // Lines of the other side may have changed: nothing says where they were.
            return answer;
        };
        sides.push((
            match lines.end_side {
                ReviewLineSide::Old => ReviewLineSide::New,
                ReviewLineSide::New => ReviewLineSide::Old,
            },
            other,
        ));
    }
    answer.outcome = ReviewFollowOutcome::Found;
    for (side, followed) in sides {
        let at = match followed.followed {
            Some(Followed::At(at)) => at,
            // Lines the selection has on its other side as well are followed there.
            _ if side != lines.end_side && is_part_of(&followed.lines, &end.lines) => continue,
            Some(Followed::Unclear) => {
                answer.outcome = ReviewFollowOutcome::Unclear;
                break;
            }
            Some(Followed::Changed) | None => {
                answer.outcome = ReviewFollowOutcome::Changed;
                break;
            }
        };
        let last = at + (followed.range.1 - followed.range.0);
        match side {
            ReviewLineSide::Old => (answer.old_start, answer.old_end) = (Some(at), Some(last)),
            ReviewLineSide::New => (answer.new_start, answer.new_end) = (Some(at), Some(last)),
        }
    }
    if answer.outcome != ReviewFollowOutcome::Found {
        let outcome = answer.outcome;
        without_place(&mut answer, outcome);
    }
    answer
}

/// Whether `part`'s lines are all in `whole`, in order.
fn is_part_of(part: &[String], whole: &[String]) -> bool {
    let mut whole = whole.iter();
    part.len() < MAX_SELECTION_LINES && part.iter().all(|line| whole.any(|other| other == line))
}

/// The commented lines as they were: one side's, or both sides' with the lines they share at
/// the start and the end told once.
fn original_lines(
    anchor: &DraftAnchor,
    lines: &AnchorLines,
    end: &Side,
    other: Option<&Side>,
) -> Vec<ReviewOriginalLine> {
    let number = |side: &Side, at: usize| {
        side.range
            .0
            .saturating_add(u32::try_from(at).unwrap_or(u32::MAX))
    };
    let line = |kind, side: &Side, at: usize| ReviewOriginalLine {
        kind,
        line: number(side, at),
        text: side.lines[at]
            .chars()
            .take(REVIEW_FOLLOW_MAX_LINE_CHARS)
            .collect(),
    };
    let Some(other) = other else {
        let kind = if lines.is_range && lines.end_side == ReviewLineSide::New {
            ReviewLineKind::Context
        } else {
            anchor.line_kind
        };
        return (0..end.lines.len()).map(|at| line(kind, end, at)).collect();
    };
    let (old, new) = match lines.end_side {
        ReviewLineSide::Old => (end, other),
        ReviewLineSide::New => (other, end),
    };
    let shared = |pairs: &mut dyn Iterator<Item = (&String, &String)>| {
        pairs.take_while(|(old, new)| old == new).count()
    };
    let head = shared(&mut old.lines.iter().zip(&new.lines));
    let tail = shared(
        &mut old.lines[head..]
            .iter()
            .rev()
            .zip(new.lines[head..].iter().rev()),
    );
    let (old_end, new_end) = (old.lines.len() - tail, new.lines.len() - tail);
    (0..head)
        .map(|at| line(ReviewLineKind::Context, new, at))
        .chain((head..old_end).map(|at| line(ReviewLineKind::Removed, old, at)))
        .chain((head..new_end).map(|at| line(ReviewLineKind::Added, new, at)))
        .chain((new_end..new.lines.len()).map(|at| line(ReviewLineKind::Context, new, at)))
        .collect()
}

/// Write the working-tree file as a blob, when it still has the lines that were commented on.
pub fn pin(
    blobs: &Mutex<BlobService>,
    root: &Path,
    request: &ReviewContentPinRequest,
) -> Result<ReviewContentPinResponse, DataError> {
    git::validate_relative_path(&request.path)?;
    let texts = Texts { blobs, root };
    let place = Place::Path("working-tree".to_owned(), request.path.clone());
    let Text::Here(text) = texts.read(&place) else {
        return Ok(ReviewContentPinResponse { blob_oid: None });
    };
    let lines = text.raw_lines();
    let kept = request.lines.iter().all(|expected| {
        usize::try_from(expected.line)
            .ok()
            .and_then(|line| lines.get(line.checked_sub(1)?))
            .is_some_and(|line| {
                String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(line)) == expected.text
            })
    });
    if !kept {
        return Ok(ReviewContentPinResponse { blob_oid: None });
    }
    // The bytes read are the bytes written: no filter runs, so line numbers stay as shown.
    let oid = git::output_with_bytes(
        root,
        &["hash-object", "-w", "--no-filters", "--stdin"],
        text.bytes(),
    )?;
    Ok(ReviewContentPinResponse {
        blob_oid: Some(String::from_utf8_lossy(&oid).trim().to_owned()),
    })
}

#[cfg(test)]
mod tests;
