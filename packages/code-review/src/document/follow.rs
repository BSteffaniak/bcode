//! Annotations follow their code.
//!
//! A persisted anchor names lines of the content it was made on and never changes. While the
//! file under review has that content, the anchor is exact. Otherwise the document asks where
//! the lines are now ([`ReviewDocument::take_follow`], answered by `comments-follow`) and shows
//! the annotation there, or as outdated with its old text. Answers are derived state: a new
//! version of the file asks again, from the original anchor.

use super::anchors::{AnchorLines, AnchorTarget, target_of};
use super::items::{AnchorPlacement, OriginalPlace, OutdatedReason, ReviewItem};
use super::keys::{FileRef, ItemKey};
use super::review::{FileState, ReviewDocument, Ticket};
use crate::placement::{Asked, FileNow, LinesNow, lines_now, needs_answer, without_file};
use crate::places::CurrentPlace;
use bcode_code_review_models::{
    DraftAnchor, ReviewBlobRef, ReviewCommentsFollowRequest, ReviewCommentsFollowResponse,
    ReviewContentPinRequest, ReviewFollowComment, ReviewFollowOutcome, ReviewFollowedComment,
    ReviewLineSide, ReviewPinnedLine,
};
use std::sync::Arc;

/// Most annotations one request asks about; the rest follow in the next ones.
const MAX_PER_REQUEST: usize = 500;
/// Times a question whose content could not be read is asked before the document gives up on it
/// until [`ReviewDocument::retry_follow`].
const MAX_TRIES: u8 = 3;

/// What the document knows about where an annotation's lines are.
#[derive(Debug, Clone)]
pub(super) struct Follow {
    /// The question asked. Another version of the file asks another one.
    pub question: ReviewFollowComment,
    pub state: FollowState,
    /// Times asked without an answer.
    pub tries: u8,
}

#[derive(Debug, Clone)]
pub(super) enum FollowState {
    Missing,
    Pending(Ticket),
    Done(Arc<ReviewFollowedComment>),
    Failed,
}

/// Where a persisted anchor is in the version under review (see
/// [`ReviewDocument::place_of`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnchorPlace {
    /// The file it is shown in, when that is part of the review.
    pub file: Option<FileRef>,
    /// The anchor at its current lines, naming the versions under review. Without a current
    /// place, the original anchor on the file's current path.
    pub anchor: DraftAnchor,
    /// Why it has no current place.
    pub outdated: Option<OutdatedReason>,
    /// Whether the place is still being looked for.
    pub following: bool,
    /// Whether the place is not known, since content could not be read. The comment is not
    /// outdated by that.
    pub unknown: bool,
    /// The original place, when `anchor` is another one or outdated.
    pub original: Option<Arc<OriginalPlace>>,
}

impl AnchorPlace {
    /// The same as a [`CurrentPlace`].
    #[must_use]
    pub fn into_current(self) -> CurrentPlace {
        let (original, omitted) = self
            .original
            .as_ref()
            .map_or_default(|original| (original.text.clone(), original.omitted));
        if self.unknown || self.following {
            CurrentPlace::unknown(&self.anchor)
        } else if self.outdated.is_some() {
            CurrentPlace::outdated(&self.anchor, original, omitted)
        } else {
            CurrentPlace {
                anchor: self.anchor,
                outdated: false,
                unknown: false,
                original,
                omitted,
            }
        }
    }
}

impl ReviewDocument {
    /// The next annotations whose lines must be looked for, as a `comments-follow` request.
    /// They are marked outstanding; pass the answer to [`Self::accept_follow`], or the failure
    /// to [`Self::fail_follow`]. Call again until it returns `None`: one request names a
    /// bounded number of annotations.
    pub fn take_follow(&mut self) -> Option<(Ticket, ReviewCommentsFollowRequest)> {
        let ticket = self.next_ticket;
        let comments: Vec<ReviewFollowComment> = self
            .follows
            .values_mut()
            .filter(|follow| matches!(follow.state, FollowState::Missing))
            .take(MAX_PER_REQUEST)
            .map(|follow| {
                follow.state = FollowState::Pending(ticket);
                follow.question.clone()
            })
            .collect();
        if comments.is_empty() {
            return None;
        }
        self.next_ticket += 1;
        Some((
            ticket,
            ReviewCommentsFollowRequest {
                repo_path: self.repo_path.display().to_string(),
                comments,
            },
        ))
    }

    /// Accept the answer to a request of [`Self::take_follow`] and show its annotations where
    /// they are. Annotations that changed meanwhile keep their newer question. One whose content
    /// could not be read is asked for again, a few times.
    pub fn accept_follow(
        &mut self,
        ticket: Ticket,
        request: &ReviewCommentsFollowRequest,
        response: ReviewCommentsFollowResponse,
    ) {
        let mut answers: Vec<_> = request
            .comments
            .iter()
            .zip(response.comments.into_iter().map(Arc::new))
            .collect();
        self.settle_follow(ticket, |question| {
            // Questions are kept in the annotations' order, so the first match is almost
            // always the first left.
            let at = answers.iter().position(|(asked, _)| *asked == question)?;
            Some(Arc::clone(&answers.remove(at).1))
        });
    }

    /// Record that a request of [`Self::take_follow`] failed. It is asked again a few times;
    /// after that the place of its annotations is not known, which does not make them outdated.
    pub fn fail_follow(&mut self, ticket: Ticket) {
        self.settle_follow(ticket, |_| None);
    }

    fn settle_follow(
        &mut self,
        ticket: Ticket,
        mut answer: impl FnMut(&ReviewFollowComment) -> Option<Arc<ReviewFollowedComment>>,
    ) {
        let mut settled = false;
        for follow in self.follows.values_mut() {
            if !matches!(follow.state, FollowState::Pending(asked) if asked == ticket) {
                continue;
            }
            let answer = answer(&follow.question)
                .filter(|answer| answer.outcome != ReviewFollowOutcome::Unreadable);
            follow.state = if let Some(answer) = answer {
                follow.tries = 0;
                FollowState::Done(answer)
            } else {
                follow.tries += 1;
                if follow.tries < MAX_TRIES {
                    FollowState::Missing
                } else {
                    FollowState::Failed
                }
            };
            settled = true;
        }
        if settled {
            self.place_annotations();
        }
    }

    /// How many annotations have no known place after several tries.
    #[must_use]
    pub fn follow_failures(&self) -> usize {
        self.follows
            .values()
            .filter(|follow| matches!(follow.state, FollowState::Failed))
            .count()
    }

    /// Ask again for every annotation counted by [`Self::follow_failures`].
    pub fn retry_follow(&mut self) {
        if self.follow_failures() == 0 {
            return;
        }
        for follow in self.follows.values_mut() {
            if matches!(follow.state, FollowState::Failed) {
                (follow.state, follow.tries) = (FollowState::Missing, 0);
            }
        }
        self.place_annotations();
    }

    /// Update the questions to the current annotations and files, keeping the answers of
    /// those that did not change.
    pub(super) fn update_follows(&mut self) {
        let mut before = std::mem::take(&mut self.follows);
        for (index, annotation) in self.annotations.iter().enumerate() {
            let Some(question) = self.question_of(index) else {
                continue;
            };
            let follow = before
                .remove(&annotation.key)
                .filter(|follow| follow.question == question)
                .unwrap_or(Follow {
                    question,
                    state: FollowState::Missing,
                    tries: 0,
                });
            self.follows.insert(annotation.key.clone(), follow);
        }
    }

    /// What to ask about an annotation: nothing while its content is the file's, or when the
    /// anchor does not say which content it was made on.
    fn question_of(&self, index: usize) -> Option<ReviewFollowComment> {
        let annotation = &self.annotations[index];
        let anchor = &annotation.anchor;
        if annotation.target == AnchorTarget::Review {
            return None;
        }
        // The file as the anchor names it, not as an earlier answer did.
        let file = self.match_file(anchor).map(|file| &self.files[file]);
        let group = match file {
            Some(file) => {
                let AnchorTarget::Lines(lines) = &annotation.target else {
                    return None;
                };
                if !needs_answer(anchor, lines, &self.file_now(file)) {
                    return None;
                }
                file.group
            }
            // Nothing says where a file nobody recorded a version of went.
            None if anchor.blob_oid.is_none() && anchor.head_oid.is_none() => return None,
            None => self
                .source_group(anchor)
                .or_else(|| (!self.groups.is_empty()).then_some(0))?,
        };
        let source = &self.groups[group].source;
        Some(ReviewFollowComment {
            anchor: anchor.clone(),
            base: source.base.clone(),
            head: source.head.clone(),
            path: file.map(|file| file.entry.path.clone()),
            old_path: file.and_then(|file| file.entry.old_path.clone()),
        })
    }

    /// `file` as the shared placement rule takes it.
    fn file_now<'a>(&'a self, file: &'a FileState) -> FileNow<'a> {
        FileNow {
            path: &file.entry.path,
            old_blob: file.entry.old_blob.oid(),
            new_blob: file.entry.new_blob.oid().or(file.content_oid.as_deref()),
            head: self.groups[file.group].source.head.commit_oid(),
        }
    }

    /// What was asked about an annotation, and the answer.
    fn asked(&self, key: &ItemKey) -> Asked<'_> {
        self.follows
            .get(key)
            .map_or(Asked::No, |follow| match &follow.state {
                FollowState::Missing | FollowState::Pending(_) => Asked::Waiting,
                FollowState::Failed => Asked::Failed,
                FollowState::Done(answer) => Asked::Answered(answer),
            })
    }

    /// The path an answer gives for the anchor's file.
    pub(super) fn followed_path(&self, key: &ItemKey) -> Option<&str> {
        match &self.follows.get(key)?.state {
            FollowState::Done(answer) => answer.path.as_deref(),
            _ => None,
        }
    }

    /// Where the lines of the annotation at `index` are in `file`.
    pub(super) fn lines_now(
        &self,
        index: usize,
        file: &FileState,
        lines: &AnchorLines,
    ) -> LinesNow {
        let annotation = &self.annotations[index];
        lines_now(
            &annotation.anchor,
            lines,
            &self.file_now(file),
            self.asked(&annotation.key),
        )
    }

    /// How an annotation that names a file is shown when the review does not show the file.
    pub(super) fn fileless_placement(&self, index: usize) -> AnchorPlacement {
        match without_file(self.asked(&self.annotations[index].key)) {
            LinesNow::Following => AnchorPlacement::Following,
            LinesNow::Unknown => AnchorPlacement::Unknown,
            _ => AnchorPlacement::Outdated(OutdatedReason::FileMissing),
        }
    }

    /// The working-tree content to keep for a comment about to be made at `anchor`
    /// (`content-pin`), so it can be followed: the lines it is on as they are shown. `None`
    /// when its new side is not a working-tree file or has no lines.
    #[must_use]
    pub fn pin_request(&self, anchor: &super::DocAnchor) -> Option<ReviewContentPinRequest> {
        let AnchorTarget::Lines(lines) = &anchor.target else {
            return None;
        };
        let (start, end) = lines.new?;
        let file = &self.files[*self.file_index.get(anchor.file.as_deref()?)?];
        if file.entry.new_blob != ReviewBlobRef::WorkingTree {
            return None;
        }
        let shown = self.blocks[file.block].items.iter().filter_map(|item| {
            let (line, content) = match item {
                ReviewItem::Line(item) => (item.new_line?, &item.content),
                ReviewItem::LinePair(item) => {
                    let side = item.new.as_ref()?;
                    (side.line, &side.content)
                }
                _ => return None,
            };
            (start..=end).contains(&line).then(|| {
                Some(ReviewPinnedLine {
                    line,
                    text: content.text()?.to_owned(),
                })
            })?
        });
        let lines: Vec<ReviewPinnedLine> = shown.collect();
        (!lines.is_empty()).then(|| ReviewContentPinRequest {
            repo_path: self.repo_path.display().to_string(),
            path: file.entry.path.clone(),
            lines,
        })
    }

    /// The original place of the annotation at `index`, with its text when that is known.
    pub(super) fn original_place(&self, index: usize) -> Arc<OriginalPlace> {
        let annotation = &self.annotations[index];
        let answer = match self
            .follows
            .get(&annotation.key)
            .map(|follow| &follow.state)
        {
            Some(FollowState::Done(answer)) => Some(answer),
            _ => None,
        };
        Arc::new(OriginalPlace {
            path: annotation.anchor.file_path.clone(),
            renamed: self
                .file_of(annotation)
                .is_some_and(|file| self.files[file].entry.path != annotation.anchor.file_path),
            lines: match &annotation.target {
                AnchorTarget::Lines(lines) => {
                    Some((lines.end_side, lines.start_line(), lines.end_line()))
                }
                AnchorTarget::Review | AnchorTarget::File => None,
            },
            text: answer.map_or_else(Vec::new, |answer| answer.original.clone()),
            omitted: answer.map_or(0, |answer| answer.omitted),
        })
    }

    /// Where the thread or AI answer `key` is in the version under review, from its content
    /// alone: whether the file's diff shows the lines is not looked at. `None` for a key that
    /// is not an annotation of the document.
    #[must_use]
    pub fn place_of(&self, key: &ItemKey) -> Option<AnchorPlace> {
        let index = self
            .annotations
            .iter()
            .position(|annotation| &annotation.key == key)?;
        Some(self.place_at(index))
    }

    /// [`Self::place_of`] of every annotation, by key.
    #[must_use]
    pub fn places(&self) -> std::collections::BTreeMap<ItemKey, AnchorPlace> {
        self.annotations
            .iter()
            .enumerate()
            .map(|(index, annotation)| (annotation.key.clone(), self.place_at(index)))
            .collect()
    }

    fn place_at(&self, index: usize) -> AnchorPlace {
        let annotation = &self.annotations[index];
        let file = self.file_of(annotation).map(|file| &self.files[file]);
        let mut place = AnchorPlace {
            file: file.map(|file| file.key.clone()),
            anchor: annotation.anchor.clone(),
            outdated: None,
            following: false,
            unknown: false,
            original: None,
        };
        let Some(file) = file else {
            if annotation.target != AnchorTarget::Review {
                match self.fileless_placement(index) {
                    AnchorPlacement::Following => place.following = true,
                    AnchorPlacement::Unknown => place.unknown = true,
                    _ => {
                        place.outdated = Some(OutdatedReason::FileMissing);
                        place.original = Some(self.original_place(index));
                    }
                }
            }
            return place;
        };
        let AnchorTarget::Lines(lines) = &annotation.target else {
            if place.anchor.file_path != file.entry.path {
                place.anchor.file_path.clone_from(&file.entry.path);
                place.original = Some(self.original_place(index));
            }
            return place;
        };
        match self.lines_now(index, file, lines) {
            LinesNow::Own { .. } => {
                if annotation.anchor.file_path != file.entry.path {
                    self.move_anchor(&mut place.anchor, file, lines);
                    place.original = Some(self.original_place(index));
                }
            }
            LinesNow::Following => place.following = true,
            LinesNow::Unknown => place.unknown = true,
            LinesNow::Outdated(reason) => {
                place.anchor.file_path.clone_from(&file.entry.path);
                place.outdated = Some(reason);
                place.original = Some(self.original_place(index));
            }
            LinesNow::At(now) => {
                self.move_anchor(&mut place.anchor, file, &now);
                if target_of(&place.anchor) != annotation.target
                    || annotation.anchor.file_path != file.entry.path
                {
                    place.original = Some(self.original_place(index));
                }
            }
        }
        place
    }

    /// Write `lines` of `file` into `anchor`, with the versions under review.
    fn move_anchor(&self, anchor: &mut DraftAnchor, file: &FileState, lines: &AnchorLines) {
        crate::places::set_lines(anchor, &file.entry.path, lines);
        anchor.head_oid = self.head_oid(&file.key);
        let blob = |side| self.blob_oid(&file.key, side);
        let (end, other) = match lines.end_side {
            ReviewLineSide::New => (ReviewLineSide::New, lines.old.map(|_| ReviewLineSide::Old)),
            ReviewLineSide::Old => (ReviewLineSide::Old, lines.new.map(|_| ReviewLineSide::New)),
        };
        anchor.blob_oid = blob(end);
        anchor.other_blob_oid = other.filter(|_| lines.is_range).and_then(blob);
    }
}
