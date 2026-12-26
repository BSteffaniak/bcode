//! Where comments are now, for callers without an open document: publishing and the agent
//! tools. The review app takes the same from [`crate::document::ReviewDocument::place_of`].
//!
//! A place is derived from the stored anchor and the resolved sources each time and never
//! written back. Both ways go through `crate::placement`, so they give the same places.

use crate::data::{DataError, ReviewData};
use crate::document::{AnchorLines, AnchorTarget, target_of};
use crate::placement::{Asked, FileNow, LinesNow, lines_now, needs_answer, without_file};
use crate::publish_plan::{PlannedThread, PublishThread, bundle_thread};
use bcode_code_review_models::{
    DraftAnchor, REVIEW_FOLLOW_MAX_COMMENTS, ResolvedSource, ReviewAnchorKind, ReviewBundle,
    ReviewCommentsFollowRequest, ReviewFileHunksRequest, ReviewFileStatus, ReviewFollowComment,
    ReviewFollowedComment, ReviewIndexEntry, ReviewIndexRequest, ReviewOriginalLine, ReviewSource,
    ReviewSourceKind, source_kind_requires_provider,
};
use std::collections::BTreeMap;

/// Most files of one source looked at for a comment's file; one beyond them is found by its
/// path in the version under review.
const MAX_ENTRIES: usize = 50_000;

/// Where a comment is in the version under review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentPlace {
    /// Its anchor there. An outdated comment has no lines any more: its anchor names the file.
    /// One that moved names no content; it is followed from its stored anchor, never from here.
    pub anchor: DraftAnchor,
    /// Whether the commented lines are not there any more, or not found for certain.
    pub outdated: bool,
    /// Whether the place is not known, since content could not be read. `anchor` is the stored
    /// one then, and nothing says that it is outdated.
    pub unknown: bool,
    /// The commented lines as they were (the first of them), when they are known.
    pub original: Vec<ReviewOriginalLine>,
    /// Commented lines left out of `original`.
    pub omitted: u32,
}

impl CurrentPlace {
    /// The place of a comment made at `anchor` that could not be looked for.
    #[must_use]
    pub fn unknown(anchor: &DraftAnchor) -> Self {
        Self {
            anchor: anchor.clone(),
            outdated: false,
            unknown: true,
            original: Vec::new(),
            omitted: 0,
        }
    }

    /// The place of a comment made at `anchor` whose lines are gone.
    #[must_use]
    pub fn outdated(anchor: &DraftAnchor, original: Vec<ReviewOriginalLine>, omitted: u32) -> Self {
        Self {
            anchor: DraftAnchor {
                kind: ReviewAnchorKind::File,
                diff_row: 0,
                start_diff_row: None,
                end_diff_row: None,
                old_start: None,
                old_end: None,
                old_line: None,
                new_start: None,
                new_end: None,
                new_line: None,
                ..anchor.clone()
            },
            outdated: true,
            unknown: false,
            original,
            omitted,
        }
    }

    /// The commented lines as they were, marked as in a diff, with a last line that counts
    /// those left out.
    #[must_use]
    pub fn original_text(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .original
            .iter()
            .map(crate::follow::marked_line)
            .collect();
        if self.omitted > 0 {
            lines.push(format!(
                " … {} more line{}",
                self.omitted,
                if self.omitted == 1 { "" } else { "s" }
            ));
        }
        lines
    }
}

/// `lines` written into `anchor`, which names the file at `path`.
pub(crate) fn set_lines(anchor: &mut DraftAnchor, path: &str, lines: &AnchorLines) {
    path.clone_into(&mut anchor.file_path);
    anchor.diff_row = u64::from(lines.end_line());
    (anchor.start_diff_row, anchor.end_diff_row) = (None, None);
    anchor.old_start = lines.old.map(|(start, _)| start);
    anchor.old_end = lines.old.map(|(_, end)| end);
    anchor.old_line = anchor.old_end;
    anchor.new_start = lines.new.map(|(start, _)| start);
    anchor.new_end = lines.new.map(|(_, end)| end);
    anchor.new_line = anchor.new_end;
}

/// The files of one resolved source, by current path.
#[derive(Default)]
struct Entries {
    by_path: BTreeMap<String, ReviewIndexEntry>,
    /// Current paths of renamed files, by the old one.
    renamed: BTreeMap<String, String>,
    /// More than [`MAX_ENTRIES`] files: one that is not here may still be in the review.
    cut: bool,
}

impl Entries {
    fn read(
        data: &ReviewData,
        repo_path: &str,
        source: &ResolvedSource,
    ) -> Result<Self, DataError> {
        let mut entries = Self::default();
        let mut cursor = None;
        loop {
            let page = data.index_get(&ReviewIndexRequest {
                repo_path: repo_path.to_owned(),
                source: source.clone(),
                cursor: cursor.take(),
                limit: None,
            })?;
            for entry in page.entries {
                if entry.status == ReviewFileStatus::Renamed
                    && let Some(old_path) = &entry.old_path
                {
                    entries.renamed.insert(old_path.clone(), entry.path.clone());
                }
                entries.by_path.insert(entry.path.clone(), entry);
            }
            match page.next_cursor {
                Some(next) if entries.by_path.len() < MAX_ENTRIES => cursor = Some(next),
                next => {
                    entries.cut = next.is_some();
                    return Ok(entries);
                }
            }
        }
    }

    /// The file an anchor on `path` names.
    fn named(&self, path: &str) -> Option<&ReviewIndexEntry> {
        self.by_path
            .get(path)
            .or_else(|| self.by_path.get(self.renamed.get(path)?))
    }
}

/// A comment's place and the group it is in.
struct Placed {
    place: CurrentPlace,
    group: usize,
    /// The file's older path in the group's diff, when it was renamed.
    old_path: Option<String>,
}

/// Where each of `anchors` is in the versions `resolved` names.
///
/// `groups_of` gives the indices in `resolved` an anchor may belong to; the first one with the
/// anchor's file is taken. A comment on the review, one without a group, and one that records no
/// version and whose file is not there have no answer.
///
/// Content that cannot be read makes the comments on it [`CurrentPlace::unknown`], no others.
pub fn current_places(
    data: &ReviewData,
    repo_path: &str,
    resolved: &[ResolvedSource],
    groups_of: impl Fn(&DraftAnchor) -> Vec<usize>,
    anchors: &[&DraftAnchor],
) -> Vec<Option<CurrentPlace>> {
    placed(data, repo_path, resolved, groups_of, anchors)
        .into_iter()
        .map(|placed| Some(placed?.place))
        .collect()
}

fn placed(
    data: &ReviewData,
    repo_path: &str,
    resolved: &[ResolvedSource],
    groups_of: impl Fn(&DraftAnchor) -> Vec<usize>,
    anchors: &[&DraftAnchor],
) -> Vec<Option<Placed>> {
    let mut entries: BTreeMap<usize, Option<Entries>> = BTreeMap::new();
    let mut chosen: Vec<Option<usize>> = vec![None; anchors.len()];
    let mut questions = Vec::new();
    for (index, anchor) in anchors.iter().enumerate() {
        if target_of(anchor) == AnchorTarget::Review {
            continue;
        }
        let groups = groups_of(anchor);
        // The files of a group that cannot be listed may be the comment's.
        let holding = groups.iter().find(|&&group| {
            entries
                .entry(group)
                .or_insert_with(|| Entries::read(data, repo_path, &resolved[group]).ok())
                .as_ref()
                .is_none_or(|files| files.named(&anchor.file_path).is_some())
        });
        let Some(&group) = holding.or_else(|| groups.first()) else {
            continue;
        };
        let files = entries[&group].as_ref();
        let entry = files.and_then(|files| files.named(&anchor.file_path));
        chosen[index] = Some(group);
        let source = &resolved[group];
        let ask = match (entry, target_of(anchor)) {
            (Some(entry), AnchorTarget::Lines(lines)) => {
                needs_answer(anchor, &lines, &file_now(source, entry))
            }
            (Some(_), _) => false,
            (None, _) => anchor.blob_oid.is_some() || anchor.head_oid.is_some(),
        };
        if ask && files.is_some() {
            questions.push((
                index,
                ReviewFollowComment {
                    anchor: (*anchor).clone(),
                    base: source.base.clone(),
                    head: source.head.clone(),
                    path: entry.map(|entry| entry.path.clone()),
                    old_path: entry.and_then(|entry| entry.old_path.clone()),
                },
            ));
        }
    }
    let answers = answers(data, repo_path, &questions);
    anchors
        .iter()
        .zip(chosen)
        .enumerate()
        .map(|(index, (anchor, group))| {
            let group = group?;
            let asked = match answers.get(&index) {
                Some(Some(answer)) => Asked::Answered(answer),
                Some(None) => Asked::Failed,
                None => Asked::No,
            };
            let Some(files) = &entries[&group] else {
                return Some(Placed {
                    place: CurrentPlace::unknown(anchor),
                    group,
                    old_path: None,
                });
            };
            let recorded = anchor.blob_oid.is_some() || anchor.head_oid.is_some();
            // The file the answer found, else the one the anchor names.
            let followed = match asked {
                Asked::Answered(answer) => answer.path.as_ref(),
                _ => None,
            };
            let entry = followed
                .and_then(|path| files.by_path.get(path))
                .or_else(|| files.named(&anchor.file_path));
            if entry.is_none() && !recorded {
                return None;
            }
            let file = entry
                .map(|entry| file_now(&resolved[group], entry))
                .or_else(|| {
                    let path = followed.filter(|_| files.cut)?;
                    Some(FileNow {
                        path,
                        old_blob: None,
                        new_blob: None,
                        head: None,
                    })
                });
            Some(Placed {
                place: place(anchor, file.as_ref(), asked),
                group,
                old_path: entry.and_then(|entry| entry.old_path.clone()),
            })
        })
        .collect()
}

/// `entry` of `source` as the shared placement rule takes it.
fn file_now<'a>(source: &'a ResolvedSource, entry: &'a ReviewIndexEntry) -> FileNow<'a> {
    FileNow {
        path: &entry.path,
        old_blob: entry.old_blob.oid(),
        new_blob: entry.new_blob.oid(),
        head: source.head.commit_oid(),
    }
}

/// The answers to `questions` by their index; `None` for one that could not be asked.
fn answers(
    data: &ReviewData,
    repo_path: &str,
    questions: &[(usize, ReviewFollowComment)],
) -> BTreeMap<usize, Option<ReviewFollowedComment>> {
    let mut answers = BTreeMap::new();
    for chunk in questions.chunks(REVIEW_FOLLOW_MAX_COMMENTS) {
        let mut given = data
            .comments_follow(&ReviewCommentsFollowRequest {
                repo_path: repo_path.to_owned(),
                comments: chunk.iter().map(|(_, question)| question.clone()).collect(),
            })
            .map_or_default(|response| response.comments)
            .into_iter();
        for (index, _) in chunk {
            answers.insert(*index, given.next());
        }
    }
    answers
}

fn place(anchor: &DraftAnchor, file: Option<&FileNow<'_>>, asked: Asked<'_>) -> CurrentPlace {
    let (original, omitted) = match asked {
        Asked::Answered(answer) => (answer.original.clone(), answer.omitted),
        _ => (Vec::new(), 0),
    };
    let mut now = anchor.clone();
    if let Some(file) = file {
        file.path.clone_into(&mut now.file_path);
    }
    let target = target_of(anchor);
    let decided = match (file, &target) {
        (None, _) => without_file(asked),
        (Some(file), AnchorTarget::Lines(lines)) => lines_now(anchor, lines, file, asked),
        (Some(_), _) => LinesNow::Own { exact: true },
    };
    match (decided, target) {
        (LinesNow::Outdated(_), _) => return CurrentPlace::outdated(&now, original, omitted),
        (LinesNow::Following | LinesNow::Unknown, _) => return CurrentPlace::unknown(anchor),
        (LinesNow::At(at), AnchorTarget::Lines(lines)) => {
            if at != lines {
                let path = now.file_path.clone();
                set_lines(&mut now, &path, &at);
            }
        }
        (LinesNow::At(_) | LinesNow::Own { .. }, _) => {}
    }
    if now != *anchor {
        (now.head_oid, now.blob_oid, now.other_blob_oid) = (None, None, None);
    }
    CurrentPlace {
        anchor: now,
        outdated: false,
        unknown: false,
        original,
        omitted,
    }
}

/// Where some comments are now could not be read, so nothing can be published: they would go to
/// the lines they were made on in an older version.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "where {count} comment{} now could not be read (on {path}); try again",
    if *count == 1 { " is" } else { "s are" }
)]
pub struct PlacesUnknown {
    /// How many comments.
    pub count: usize,
    /// The file of the first one.
    pub path: String,
}

/// A source with unresolved comments does not resolve, so where they are now is not known and
/// nothing can be published.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "source \"{label}\" does not resolve, so where its comments are now is not known \
     (unresolved threads: {count}); correct the source, try again, or resolve the threads"
)]
pub struct SourceUnresolved {
    /// The source's label, or its id without one.
    pub label: String,
    /// How many unresolved threads it has.
    pub count: usize,
}

/// Check that every included source with unresolved threads in `bundle` is in `resolved`.
///
/// A source that Git alone cannot resolve, such as a pull request, may be missing: its threads
/// stay as they were made.
///
/// # Errors
///
/// * [`SourceUnresolved`] for the first source that is missing.
pub fn check_sources(
    sources: &[ReviewSource],
    resolved: &[ResolvedSource],
    bundle: &ReviewBundle,
) -> Result<(), SourceUnresolved> {
    let missing = sources.iter().filter(|source| {
        source.included
            && !source_kind_requires_provider(&source.kind)
            && !matches!(source.kind, ReviewSourceKind::Unsupported { .. })
            && !resolved.iter().any(|part| part.source_id == source.id)
    });
    for source in missing {
        let count = bundle
            .threads
            .iter()
            .filter(|thread| thread.resolved_at_ms.is_none())
            .map(|thread| {
                thread
                    .comments
                    .first()
                    .map_or(&thread.anchor, |comment| &comment.anchor)
            })
            // One that names no source may be on any of them.
            .filter(|anchor| {
                target_of(anchor) != AnchorTarget::Review
                    && anchor.source_id.as_ref().is_none_or(|id| *id == source.id)
            })
            .count();
        if count > 0 {
            let label = if source.label.is_empty() {
                &source.id
            } else {
                &source.label
            };
            return Err(SourceUnresolved {
                label: label.clone(),
                count,
            });
        }
    }
    Ok(())
}

/// Put the threads of `bundle` where their code is now.
///
/// Their lines are read from the diffs of `resolved`. Outdated ones keep their old lines and are
/// for the summary. A thread without an answer (see [`current_places`]) stays as it is.
///
/// # Errors
///
/// * [`PlacesUnknown`] when the place of an unresolved thread could not be read. The bundle is
///   unchanged then.
pub fn place_bundle(
    data: &ReviewData,
    repo_path: &str,
    resolved: &[ResolvedSource],
    groups_of: impl Fn(&DraftAnchor) -> Vec<usize>,
    bundle: &mut ReviewBundle,
) -> Result<(), PlacesUnknown> {
    // The comments keep the anchors they were made with, also in a bundle placed before.
    let anchors: Vec<&DraftAnchor> = bundle
        .threads
        .iter()
        .map(|thread| {
            thread
                .comments
                .first()
                .map_or(&thread.anchor, |comment| &comment.anchor)
        })
        .collect();
    let places = placed(data, repo_path, resolved, &groups_of, &anchors);
    let mut unknown = bundle
        .threads
        .iter()
        .zip(&places)
        .filter(|(thread, placed)| {
            thread.resolved_at_ms.is_none() && placed.as_ref().is_some_and(|it| it.place.unknown)
        });
    if let Some((first, _)) = unknown.next() {
        return Err(PlacesUnknown {
            count: 1 + unknown.count(),
            path: first.anchor.file_path.clone(),
        });
    }
    for (thread, placed) in bundle.threads.iter_mut().zip(places) {
        let Some(Placed {
            place,
            group,
            old_path,
        }) = placed
        else {
            continue;
        };
        let made = thread
            .comments
            .first()
            .map_or(&thread.anchor, |comment| &comment.anchor);
        let versionless = made.blob_oid.is_none() && made.head_oid.is_none();
        if place.unknown || (versionless && !place.outdated && place.anchor == *made) {
            continue;
        }
        // Lines the diff does not show, and files without one, have no lines to give.
        let hunks = (!place.outdated && target_of(&place.anchor) != AnchorTarget::File)
            .then(|| {
                data.file_hunks_get(&ReviewFileHunksRequest {
                    repo_path: repo_path.to_owned(),
                    source: resolved[group].clone(),
                    path: place.anchor.file_path.clone(),
                    old_path,
                    context_lines: None,
                    ignore_whitespace: false,
                    max_lines: None,
                })
                .ok()
            })
            .flatten();
        let planned = PlannedThread {
            anchor: place.anchor.clone(),
            summary_only: place.outdated,
            diff: None,
            thread: PublishThread {
                thread_id: thread.thread_id.clone(),
                comments: thread.comments.clone(),
                place: Some(place),
            },
        };
        *thread = bundle_thread(&planned, hunks.as_ref());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
