//! Item construction for one block.
//!
//! A file block is built from the file's index entry, its resident content, its revealed
//! context, and the annotations anchored in it. Unified and side-by-side items come from the
//! same data; only line items differ.

use super::anchors::{AnchorLines, AnchorTarget, AnnotationBody};
use super::compare::Marks;
use super::gaps::{self, Region};
use super::items::{
    AgentThreadItem, AnchorPlacement, CompareNoteItem, ComposerItem, FileDetailsItem, FileEndItem,
    FileHeaderItem, FileNoticeItem, GapItem, GapState, GutterEntry, GutterEntryKind,
    HunkHeaderItem, LayoutMode, LineContent, LineItem, LineKind, LinePairItem, OutdatedReason,
    PairSide, PlaceholderItem, RemovedSinceItem, ReviewItem, SourceHeaderItem, SourceIntroItem,
    StackLayerLabel, ThreadItem, Uncommitted,
};
use super::keys::{FileNoticeKind, FileRef};
use super::review::{
    AttributionState, Block, BlockKind, Content, DocHunk, DocLine, FileState, Loaded,
    ReviewDocument,
};
use crate::placement::LinesNow;
use bcode_code_review_models::{
    FileSince, RemovedSince, ReviewIndexFlag, ReviewLineKind, ReviewLineSide,
};

use std::collections::BTreeMap;
use std::sync::Arc;

/// Items of one block with their hunk-section parents.
#[derive(Default)]
pub struct Built {
    pub items: Vec<ReviewItem>,
    pub hunk_parent: Vec<Option<u32>>,
    /// Cards anchored at each line item (or at the file's header, for cards with no line), by
    /// block-local index.
    pub gutter: BTreeMap<u32, Vec<GutterEntry>>,
}

/// Estimated rows of a block: placeholders count their estimate, every other item one row.
pub fn block_rows(block: &Block) -> u64 {
    block
        .items
        .iter()
        .map(|item| match item {
            ReviewItem::Placeholder(item) => u64::from(item.estimated_rows),
            _ => 1,
        })
        .sum()
}

/// Estimated rows of a file's content from its `+/-` counts: changed lines, plus a header and
/// six context lines per estimated hunk of up to ten changed lines.
#[must_use]
pub fn estimate_rows(additions: u32, deletions: u32, layout: LayoutMode) -> u32 {
    let changed = additions.saturating_add(deletions);
    if changed == 0 {
        return 1;
    }
    let hunks = changed.div_ceil(10).max(1);
    let lines = match layout {
        LayoutMode::Unified => changed,
        LayoutMode::SideBySide => additions.max(deletions),
    };
    lines.saturating_add(hunks.saturating_mul(7))
}

/// What an item emitted at an annotation slot shows.
#[derive(Debug, Clone, Copy)]
enum Emit {
    /// An annotation, where it is, and its lines now when they are not the anchor's own.
    Annotation(usize, AnchorPlacement, Option<AnchorLines>),
    Composer,
}

/// Where an anchor resolves within a resident file.
enum Location {
    /// A hunk line of this kind; the slot key is the anchor's own side and line.
    Hunk(ReviewLineKind),
    /// An unchanged line outside hunks, by context-side line.
    Region {
        context_line: u32,
        revealed: bool,
    },
    /// Past the last returned hunk of a truncated diff.
    Truncated,
    Missing,
}

/// Annotation slots of one file block.
#[derive(Default)]
struct Slots {
    file_level: Vec<Emit>,
    lines: BTreeMap<(ReviewLineSide, u32), Vec<Emit>>,
    /// Hidden anchors by context-side line.
    hidden: BTreeMap<u32, Vec<Emit>>,
}

impl ReviewDocument {
    pub(super) fn build_block(&self, block: usize) -> Built {
        let hidden = match self.blocks[block].kind {
            BlockKind::ReviewNotes => false,
            BlockKind::SourceHeader(group) => self.group_hidden(group),
            BlockKind::File(file) => self.file_hidden(file),
        };
        if hidden {
            return Built {
                items: Vec::new(),
                hunk_parent: Vec::new(),
                ..Built::default()
            };
        }
        match self.blocks[block].kind {
            BlockKind::ReviewNotes => self.build_review_notes(),
            BlockKind::SourceHeader(group) => self.build_source_header(group),
            BlockKind::File(file) => self.build_file(file),
        }
    }

    fn build_review_notes(&self) -> Built {
        let mut items = Vec::new();
        for &index in &self.review_annotations {
            let placement = if self.annotations[index].target == AnchorTarget::Review {
                AnchorPlacement::Review
            } else {
                self.fileless_placement(index)
            };
            self.push_annotation(index, placement, None, &mut items);
        }
        if let Some(anchor) = &self.composer
            && self.composer_after.is_none()
            && anchor
                .file
                .as_ref()
                .is_none_or(|file| !self.file_index.contains_key(file))
        {
            items.push(ReviewItem::Composer(ComposerItem {
                anchor: anchor.clone(),
            }));
        }
        let hunk_parent = vec![None; items.len()];
        Built {
            items,
            hunk_parent,
            ..Built::default()
        }
    }

    fn build_source_header(&self, index: usize) -> Built {
        let group = &self.groups[index];
        // A source's introduction follows its header, once (on its first part).
        let intro = (self.intros.contains(&group.source.source_id)
            && group
                .source
                .part
                .as_ref()
                .is_none_or(|part| part.index == 0))
        .then(|| {
            ReviewItem::SourceIntro(SourceIntroItem {
                source_id: group.source.source_id.clone(),
                under_header: group.show_header,
            })
        });
        // A comparison's summary follows the introduction, then annotations on the source as a
        // whole.
        let mut notes: Vec<ReviewItem> = self.compare_note(index).into_iter().collect();
        for annotation in self.source_annotations.get(&index).into_iter().flatten() {
            let placement = if self.annotations[*annotation].target == AnchorTarget::Review {
                AnchorPlacement::Review
            } else {
                self.fileless_placement(*annotation)
            };
            self.push_annotation(*annotation, placement, None, &mut notes);
        }
        if !group.show_header {
            let items: Vec<ReviewItem> = intro.into_iter().chain(notes).collect();
            return Built {
                hunk_parent: vec![None; items.len()],
                items,
                ..Built::default()
            };
        }
        let stack_size = self
            .groups
            .iter()
            .filter_map(|group| group.stack.as_ref())
            .filter(|stack| !stack.whole)
            .map(|stack| stack.stack.layers.len())
            .max()
            .unwrap_or(0);
        let layer = group.stack.as_ref().and_then(|stack| {
            let top = stack.stack.layers.last()?;
            Some(StackLayerLabel {
                number: top.number,
                title: top.title.clone(),
                position: stack.stack.layers.len(),
                count: if stack.whole {
                    stack.stack.layers.len()
                } else {
                    stack_size.max(stack.stack.layers.len())
                },
                whole_stack: stack.whole,
                base_branch: top.base_branch.clone(),
                head_branch: top.head_branch.clone(),
            })
        });
        let label = group.source.part.as_ref().map_or_else(
            || group.label.clone(),
            |part| format!("{} · {}", group.label, part.label),
        );
        let item = ReviewItem::SourceHeader(SourceHeaderItem {
            source_id: group.source.source_id.clone(),
            part: group.source.part.as_ref().map(|part| part.index),
            label,
            layer,
            file_count: group.files.len(),
            viewed_count: group.viewed,
            loading: group.loading,
        });
        let items: Vec<ReviewItem> = std::iter::once(item).chain(intro).chain(notes).collect();
        Built {
            hunk_parent: vec![None; items.len()],
            items,
            ..Built::default()
        }
    }

    /// What group `index`'s comparison found, once per source (on its first part).
    fn compare_note(&self, index: usize) -> Option<ReviewItem> {
        let group = &self.groups[index];
        if group
            .source
            .part
            .as_ref()
            .is_some_and(|part| part.index != 0)
        {
            return None;
        }
        let comparison = self.group_comparison(index)?;
        let delta = comparison.delta.as_ref();
        let (mut changed_files, mut unchanged_files) = (0, 0);
        for file in group.files.clone() {
            match self.since_of(file) {
                Some(since) if since.changed() => changed_files += 1,
                Some(FileSince::Unchanged) => unchanged_files += 1,
                _ => {}
            }
        }
        let (added, removed) = delta.map_or((0, 0), bcode_code_review_models::LayerDelta::totals);
        Some(ReviewItem::CompareNote(CompareNoteItem {
            source_id: group.source.source_id.clone(),
            part: group.source.part.as_ref().map(|part| part.index),
            kind: delta.map(|delta| delta.kind),
            view: comparison.view,
            changed_files,
            unchanged_files,
            dropped: delta.map_or_default(|delta| {
                delta
                    .files
                    .iter()
                    .filter(|file| file.since == FileSince::Dropped)
                    .map(|file| file.path.clone())
                    .collect()
            }),
            added,
            removed,
            files_shown: self.compare_files_shown.contains(&group.source.source_id),
        }))
    }

    /// Push the annotation at `index`, and the composer when it shows under it.
    fn push_annotation(
        &self,
        index: usize,
        placement: AnchorPlacement,
        now: Option<AnchorLines>,
        items: &mut Vec<ReviewItem>,
    ) {
        let item = self.annotation_item(index, placement, now);
        let after = self.composer_after.as_ref() == Some(&item.key());
        items.push(item);
        if after && let Some(anchor) = &self.composer {
            items.push(ReviewItem::Composer(ComposerItem {
                anchor: anchor.clone(),
            }));
        }
    }

    fn annotation_item(
        &self,
        index: usize,
        placement: AnchorPlacement,
        now: Option<AnchorLines>,
    ) -> ReviewItem {
        let annotation = &self.annotations[index];
        let range = |lines: &AnchorLines| (lines.end_side, lines.start_line(), lines.end_line());
        let made = match &annotation.target {
            AnchorTarget::Lines(lines) => Some(range(lines)),
            AnchorTarget::Review | AnchorTarget::File => None,
        };
        let lines = now
            .as_ref()
            .filter(|_| !placement.is_outdated())
            .map(range)
            .or(made);
        let renamed = || {
            self.file_of(annotation)
                .is_some_and(|file| self.files[file].entry.path != annotation.anchor.file_path)
        };
        let original = (placement.is_outdated()
            || lines != made
            || (!matches!(
                placement,
                AnchorPlacement::Following | AnchorPlacement::Unknown
            ) && renamed()))
        .then(|| self.original_place(index));
        match &annotation.body {
            AnnotationBody::Thread {
                comment_ids,
                resolved,
                kind,
                severity,
            } => ReviewItem::Thread(ThreadItem {
                thread_id: match &annotation.key {
                    super::keys::ItemKey::Thread { thread_id } => thread_id.clone(),
                    _ => String::new(),
                },
                placement,
                comment_ids: comment_ids.clone(),
                suggestion_ids: annotation.suggestion_ids.clone(),
                resolved: *resolved,
                kind: *kind,
                severity: *severity,
                lines,
                original,
            }),
            AnnotationBody::Agent { exchange_id } => ReviewItem::AgentThread(AgentThreadItem {
                id: match &annotation.key {
                    super::keys::ItemKey::AgentThread { id } => id.clone(),
                    _ => String::new(),
                },
                exchange_id: exchange_id.clone(),
                placement,
                suggestion_ids: annotation.suggestion_ids.clone(),
                lines,
                original,
            }),
        }
    }

    /// The gutter entry of the annotation at `index` anchored on `side`.
    fn gutter_entry(&self, index: usize, side: ReviewLineSide) -> GutterEntry {
        let annotation = &self.annotations[index];
        let kind = match &annotation.body {
            AnnotationBody::Thread { resolved, .. } => GutterEntryKind::Thread {
                resolved: *resolved,
            },
            AnnotationBody::Agent { .. } => GutterEntryKind::Agent,
        };
        GutterEntry {
            key: annotation.key.clone(),
            side,
            kind,
            shown: self.card_shown(&annotation.key),
        }
    }

    fn emit(&self, emit: Emit, items: &mut Vec<ReviewItem>) {
        match emit {
            Emit::Annotation(index, placement, now) => {
                self.push_annotation(index, placement, now, items);
            }
            Emit::Composer => {
                if let Some(anchor) = &self.composer {
                    items.push(ReviewItem::Composer(ComposerItem {
                        anchor: anchor.clone(),
                    }));
                }
            }
        }
    }

    fn build_file(&self, file: usize) -> Built {
        let state = &self.files[file];
        let key = state.key.clone();
        let mut items = self.file_head(file);
        let mut parents = vec![None; items.len()];
        if self.folded(file) {
            self.end_file(file, &mut items, &mut parents);
            return Built {
                items,
                hunk_parent: parents,
                ..Built::default()
            };
        }
        let regions = state.regions();
        let slots = self.slots(file, &regions);
        // Cards with no line to sit on (whole-file and outdated ones) are listed on the file's
        // header, which stands in for their line.
        let mut gutter = BTreeMap::new();
        for emit in &slots.file_level {
            if let Emit::Annotation(index, ..) = *emit {
                let entry = self.gutter_entry(index, ReviewLineSide::New);
                let shown = entry.shown;
                gutter.entry(0).or_insert_with(Vec::new).push(entry);
                if !shown {
                    continue;
                }
            }
            self.emit(*emit, &mut items);
        }
        parents.resize(items.len(), None);
        match &state.content {
            Content::Unloaded | Content::Loading(_) => {
                items.push(ReviewItem::Placeholder(PlaceholderItem {
                    file: key,
                    estimated_rows: if self.groups[state.group].source.mode
                        == bcode_code_review_models::ResolvedSourceMode::Browse
                    {
                        1
                    } else {
                        estimate_rows(state.entry.additions, state.entry.deletions, self.layout)
                    },
                    loading: matches!(state.content, Content::Loading(_)),
                }));
                parents.push(None);
            }
            Content::Failed(reason) => {
                items.push(notice(
                    &key,
                    FileNoticeKind::Unavailable,
                    Some(reason.clone()),
                ));
                parents.push(None);
            }
            Content::Loaded(loaded) => {
                let marks = self.file_marks(file);
                let mut builder = FileBuilder {
                    doc: self,
                    state,
                    loaded,
                    key,
                    items,
                    parents,
                    slots,
                    marks,
                    removals: marks.map_or(&[][..], |marks| &marks.removed_since),
                    hunk_seen: false,
                    gutter,
                };
                builder.content(&regions);
                let (mut items, mut parents) = (builder.items, builder.parents);
                self.end_file(file, &mut items, &mut parents);
                return Built {
                    items,
                    hunk_parent: parents,
                    gutter: builder.gutter,
                };
            }
        }
        self.end_file(file, &mut items, &mut parents);
        Built {
            items,
            hunk_parent: parents,
            gutter,
        }
    }

    /// A file's header, and its details when the document has them.
    fn file_head(&self, file: usize) -> Vec<ReviewItem> {
        let state = &self.files[file];
        let key = state.key.clone();
        let attribution = match &state.attribution {
            AttributionState::Loaded(attribution) => Some(attribution),
            _ => None,
        };
        let layers = attribution.map_or_default(super::review::Attribution::layers);
        let group = &self.groups[state.group];
        let mut items = vec![ReviewItem::FileHeader(FileHeaderItem {
            file: key.clone(),
            status: state.entry.status,
            old_path: state.entry.old_path.clone(),
            additions: state.entry.additions,
            deletions: state.entry.deletions,
            flags: state.entry.flags.iter().copied().collect(),
            viewed: state.viewed.is_viewed(),
            load: state.load_state(),
            layers: layers.clone(),
            thread_count: self.file_annotations[file].len(),
            since: self.since_of(file),
            versions: self.file_versions(file),
            position: u32::try_from(file - group.files.start + 1).unwrap_or(u32::MAX),
            count: u32::try_from(group.files.len()).unwrap_or(u32::MAX),
            collapsed: self.folded(file),
            uncommitted: state.uncommitted.filter(|counts| {
                self.config.uncommitted_marks && *counts != Uncommitted::default()
            }),
        })];
        if self.chrome.details && !self.folded(file) {
            items.push(ReviewItem::FileDetails(FileDetailsItem {
                file: key,
                status: state.entry.status,
                old_path: state.entry.old_path.clone(),
                flags: state.entry.flags.iter().copied().collect(),
                layers,
                thread_count: self.file_annotations[file].len(),
                line_count: state.line_count,
                hunks: state
                    .loaded()
                    .map(|loaded| u32::try_from(loaded.hunks.len()).unwrap_or(u32::MAX)),
                viewed: state.viewed.is_viewed(),
                collapsed: self.folded(file),
                in_stack: group.stack.is_some(),
            }));
        }
        items
    }

    /// The break after `file`'s content, when the document has them.
    fn end_file(&self, file: usize, items: &mut Vec<ReviewItem>, parents: &mut Vec<Option<u32>>) {
        if !self.chrome.ends {
            return;
        }
        let state = &self.files[file];
        let group = &self.groups[state.group];
        let next = file + 1;
        let has_next = next < group.files.end;
        items.push(ReviewItem::FileEnd(FileEndItem {
            file: state.key.clone(),
            next_position: has_next
                .then(|| u32::try_from(next - group.files.start + 1).unwrap_or(u32::MAX)),
            count: u32::try_from(group.files.len()).unwrap_or(u32::MAX),
            folded: self.folded(file),
            tight: has_next && self.folded(file) && self.folded(next),
        }));
        parents.push(None);
    }

    /// Resolve every annotation of `file` (and the composer) to a slot.
    fn slots(&self, file: usize, regions: &[Region]) -> Slots {
        let state = &self.files[file];
        let mut slots = Slots::default();
        let shows_changes = self.shows_changes(file);
        let place = |emit: Emit, target: &AnchorTarget, exact: bool, slots: &mut Slots| {
            let AnchorTarget::Lines(lines) = target else {
                slots.file_level.push(emit);
                return;
            };
            let Some(loaded) = state.loaded() else {
                // Line anchors are placed once content is resident; the composer stays visible.
                if matches!(emit, Emit::Composer) {
                    slots.file_level.push(emit);
                }
                return;
            };
            // Showing only what changed, old-side lines are the baseline's, not the anchor's;
            // showing an older version, no line is the anchor's.
            if (shows_changes && lines.end_side == ReviewLineSide::Old)
                || state.content_head.is_some()
            {
                if let Emit::Annotation(index, _, now) = emit {
                    slots
                        .file_level
                        .push(Emit::Annotation(index, AnchorPlacement::File, now));
                }
                return;
            }
            let (placement, slot) = locate_anchor(state, loaded, regions, lines, exact);
            let emit = match emit {
                Emit::Annotation(index, _, now) => Emit::Annotation(index, placement, now),
                Emit::Composer => Emit::Composer,
            };
            match slot {
                Slot::File => slots.file_level.push(emit),
                Slot::Line(side, line) => slots.lines.entry((side, line)).or_default().push(emit),
                Slot::Hidden(line) => slots.hidden.entry(line).or_default().push(emit),
            }
        };
        for &index in &self.file_annotations[file] {
            let AnchorTarget::Lines(lines) = &self.annotations[index].target else {
                slots
                    .file_level
                    .push(Emit::Annotation(index, AnchorPlacement::File, None));
                continue;
            };
            // A line anchor names lines of the content it was made on. Once the content is
            // another one it is shown where those lines are now, never at whatever line has its
            // number.
            let (now, exact) = match self.lines_now(index, state, lines) {
                LinesNow::Own { exact } => (None, exact),
                LinesNow::At(now) => (Some(now), true),
                LinesNow::Following => {
                    let placement = AnchorPlacement::Following;
                    slots
                        .file_level
                        .push(Emit::Annotation(index, placement, None));
                    continue;
                }
                LinesNow::Unknown => {
                    let placement = AnchorPlacement::Unknown;
                    slots
                        .file_level
                        .push(Emit::Annotation(index, placement, None));
                    continue;
                }
                LinesNow::Outdated(reason) => {
                    let placement = AnchorPlacement::Outdated(reason);
                    slots
                        .file_level
                        .push(Emit::Annotation(index, placement, None));
                    continue;
                }
            };
            let target = AnchorTarget::Lines(now.unwrap_or(*lines));
            let emit = Emit::Annotation(index, AnchorPlacement::File, now);
            place(emit, &target, exact, &mut slots);
        }
        if let Some(anchor) = &self.composer
            && self.composer_after.is_none()
            && anchor.file.as_ref() == Some(&state.key)
        {
            place(Emit::Composer, &anchor.target, false, &mut slots);
        }
        slots
    }
}

enum Slot {
    File,
    Line(ReviewLineSide, u32),
    Hidden(u32),
}

fn locate_anchor(
    state: &FileState,
    loaded: &Loaded,
    regions: &[Region],
    lines: &AnchorLines,
    exact: bool,
) -> (AnchorPlacement, Slot) {
    let end = (lines.end_side, lines.end_line());
    let start = (lines.end_side, lines.start_line());
    let end_location = locate_line(state, loaded, regions, end.0, end.1);
    let outdated = |reason| (AnchorPlacement::Outdated(reason), Slot::File);
    if lines.is_range {
        if matches!(
            locate_line(state, loaded, regions, start.0, start.1),
            Location::Missing
        ) {
            return outdated(OutdatedReason::LineMissing);
        }
        // Removed lines that are back are not what was commented on.
        if !exact
            && lines.end_kind == ReviewLineKind::Removed
            && matches!(
                end_location,
                Location::Hunk(ReviewLineKind::Context | ReviewLineKind::Added)
                    | Location::Region { .. }
            )
        {
            return outdated(OutdatedReason::LineChanged);
        }
    } else if !exact {
        // A line known to be the commented one is it whichever diff shows it: a new line is
        // added in one and context in another, and a view without whitespace changes shows some
        // removed lines as context.
        let kind_matches = match (&end_location, lines.end_kind) {
            (Location::Hunk(kind), expected) => *kind == expected,
            (Location::Region { .. }, kind) => kind == ReviewLineKind::Context,
            (Location::Truncated | Location::Missing, _) => true,
        };
        if !kind_matches {
            return outdated(OutdatedReason::LineChanged);
        }
    }
    match end_location {
        Location::Hunk(_) => (AnchorPlacement::Line, Slot::Line(end.0, end.1)),
        Location::Region {
            context_line,
            revealed: true,
        } => (
            AnchorPlacement::Line,
            Slot::Line(state.context_side(), context_line),
        ),
        Location::Region { context_line, .. } => {
            (AnchorPlacement::HiddenContext, Slot::Hidden(context_line))
        }
        Location::Truncated => (AnchorPlacement::HiddenContext, Slot::File),
        Location::Missing => outdated(OutdatedReason::LineMissing),
    }
}

fn locate_line(
    state: &FileState,
    loaded: &Loaded,
    regions: &[Region],
    side: ReviewLineSide,
    line: u32,
) -> Location {
    if line == 0 || loaded.binary {
        return Location::Missing;
    }
    let index = loaded
        .ranges
        .partition_point(|range| gaps::hunk_span(range, side).next <= line);
    if let Some(hunk) = loaded.hunks.get(index)
        && gaps::hunk_span(&hunk.range, side).first <= line
    {
        let found = hunk.lines.iter().find(|candidate| match side {
            ReviewLineSide::Old => candidate.old == Some(line),
            ReviewLineSide::New => candidate.new == Some(line),
        });
        return found.map_or(Location::Missing, |line| Location::Hunk(line.kind));
    }
    let context_side = state.context_side();
    for region in regions {
        let context_line = if side == context_side {
            Some(line)
        } else {
            region
                .other_offset
                .and_then(|offset| u32::try_from(i64::from(line) - offset).ok())
        };
        if let Some(context_line) = context_line
            && region.contains(context_line)
        {
            return Location::Region {
                context_line,
                revealed: region.end.is_some() && state.revealed.contains(context_line),
            };
        }
    }
    if loaded.truncated.is_some()
        && loaded
            .ranges
            .last()
            .is_some_and(|last| line >= gaps::hunk_span(last, side).next)
    {
        return Location::Truncated;
    }
    Location::Missing
}

fn notice(file: &FileRef, kind: FileNoticeKind, reason: Option<Arc<str>>) -> ReviewItem {
    ReviewItem::FileNotice(FileNoticeItem {
        file: file.clone(),
        kind,
        reason,
        truncation: None,
    })
}

/// Rows `lines` (one hunk's) take in `layout`: one per line unified; side by side, one per
/// context line and one per pair of a run of removed lines with the added lines after it.
fn diff_rows(lines: &[DocLine], layout: LayoutMode) -> u32 {
    let rows = match layout {
        LayoutMode::Unified => lines.len(),
        LayoutMode::SideBySide => {
            let (mut rows, mut removed, mut added) = (0, 0, 0);
            for line in lines {
                match line.kind {
                    ReviewLineKind::Removed => {
                        if added > 0 {
                            rows += std::mem::take(&mut removed).max(std::mem::take(&mut added));
                        }
                        removed += 1;
                    }
                    ReviewLineKind::Added => added += 1,
                    ReviewLineKind::Context => {
                        rows += std::mem::take(&mut removed).max(std::mem::take(&mut added)) + 1;
                    }
                }
            }
            rows + removed.max(added)
        }
    };
    u32::try_from(rows).unwrap_or(u32::MAX)
}

const fn line_kind(kind: ReviewLineKind) -> LineKind {
    match kind {
        ReviewLineKind::Context => LineKind::Context,
        ReviewLineKind::Added => LineKind::Added,
        ReviewLineKind::Removed => LineKind::Removed,
    }
}

struct FileBuilder<'a> {
    doc: &'a ReviewDocument,
    state: &'a FileState,
    loaded: &'a Loaded,
    key: FileRef,
    items: Vec<ReviewItem>,
    parents: Vec<Option<u32>>,
    slots: Slots,
    /// Lines new since the comparison's baseline, when marked.
    marks: Option<&'a Marks>,
    /// Removed-since markers not placed yet, by position.
    removals: &'a [RemovedSince],
    /// The hunk being built has nothing new since the baseline (its file is marked).
    hunk_seen: bool,
    /// Cards anchored at each line item, by local index.
    gutter: BTreeMap<u32, Vec<GutterEntry>>,
}

impl FileBuilder<'_> {
    /// Whether a line is new (or newly removed) since the baseline.
    fn since(&self, side: ReviewLineSide, line: Option<u32>) -> bool {
        match (self.marks, line) {
            (Some(marks), Some(line)) => match side {
                ReviewLineSide::New => marks.new_line(line),
                ReviewLineSide::Old => marks.removed(line),
            },
            _ => false,
        }
    }

    /// The baseline line new-side line `line` replaced, when it is new since and replaced one.
    fn was(&self, line: Option<u32>) -> Option<Arc<str>> {
        self.marks?.was(line?).cloned()
    }

    /// Lines of `hunk` new (or removed) since the baseline, when the file is marked.
    fn since_lines(&self, hunk: &DocHunk) -> Option<u32> {
        let marks = self.marks?;
        let marked = hunk
            .lines
            .iter()
            .filter(|line| match line.kind {
                ReviewLineKind::Removed => self.since(ReviewLineSide::Old, line.old),
                _ => self.since(ReviewLineSide::New, line.new),
            })
            .count();
        let range = hunk.range;
        let removed = marks.removed_within(
            range.new_start,
            range.new_start.saturating_add(range.new_count),
        );
        u32::try_from(marked + removed).ok()
    }

    /// Whether an annotation (or the composer) is anchored on a line of `hunk`.
    fn anchors_in(&self, hunk: &DocHunk) -> bool {
        hunk.lines.iter().any(|line| {
            line.old
                .is_some_and(|old| self.slots.lines.contains_key(&(ReviewLineSide::Old, old)))
                || line
                    .new
                    .is_some_and(|new| self.slots.lines.contains_key(&(ReviewLineSide::New, new)))
        })
    }

    /// Place the removed-since markers that stand before new-side line `before` (every one
    /// left, with `None`).
    fn removals_before(&mut self, before: Option<u32>, parent: Option<u32>) {
        while let Some((removal, rest)) = self.removals.split_first() {
            if before.is_some_and(|before| removal.before_new_line > before) {
                break;
            }
            self.removals = rest;
            let item = ReviewItem::RemovedSince(RemovedSinceItem {
                file: self.key.clone(),
                before_new_line: removal.before_new_line,
                lines: removal.lines.clone().into(),
                expanded: self
                    .doc
                    .removal_expanded(&self.key, removal.before_new_line),
                uncommitted: self.doc.groups[self.state.group].source.mode
                    == bcode_code_review_models::ResolvedSourceMode::Browse,
            });
            self.push(item, parent);
        }
    }

    fn push(&mut self, item: ReviewItem, parent: Option<u32>) {
        self.items.push(item);
        self.parents.push(parent);
    }

    fn layer(&self, side: ReviewLineSide, line: Option<u32>, kind: LineKind) -> Option<u64> {
        if !kind.is_change() {
            return None;
        }
        match &self.state.attribution {
            AttributionState::Loaded(attribution) => attribution.layer(side, line?),
            _ => None,
        }
    }

    /// Emit the annotations anchored at `(side, line)`, the line item at local index `at`. Every
    /// card there is listed on the line, and only the shown ones are emitted.
    fn after_line(
        &mut self,
        side: ReviewLineSide,
        line: Option<u32>,
        parent: Option<u32>,
        at: usize,
    ) {
        let Some(line) = line else { return };
        if let Some(emits) = self.slots.lines.remove(&(side, line)) {
            for emit in emits {
                if let Emit::Annotation(index, ..) = emit {
                    let entry = self.doc.gutter_entry(index, side);
                    let shown = entry.shown;
                    self.gutter
                        .entry(u32::try_from(at).unwrap_or(u32::MAX))
                        .or_default()
                        .push(entry);
                    if !shown {
                        continue;
                    }
                }
                let before = self.items.len();
                self.doc.emit(emit, &mut self.items);
                self.parents.resize(self.items.len(), parent);
                debug_assert!(self.items.len() > before || matches!(emit, Emit::Composer));
            }
        }
    }

    fn content(&mut self, regions: &[Region]) {
        let loaded = self.loaded;
        if loaded.binary || self.state.entry.has(ReviewIndexFlag::Binary) && loaded.hunks.is_empty()
        {
            let item = notice(&self.key, FileNoticeKind::Binary, None);
            self.push(item, None);
            return;
        }
        let browse = self.doc.groups[self.state.group].source.mode
            == bcode_code_review_models::ResolvedSourceMode::Browse;
        if loaded.hunks.is_empty() && !browse && loaded.truncated.is_none() {
            let item = notice(&self.key, FileNoticeKind::NoTextChanges, None);
            self.push(item, None);
        }
        let mut next_region = 0;
        for (index, hunk) in loaded.hunks.iter().enumerate() {
            while next_region < regions.len() && regions[next_region].before_hunk == Some(index) {
                self.region(&regions[next_region]);
                next_region += 1;
            }
            self.hunk(hunk);
        }
        for region in &regions[next_region..] {
            self.region(region);
        }
        self.removals_before(None, None);
        if let Some(truncation) = loaded.truncated.clone() {
            self.push(
                ReviewItem::FileNotice(FileNoticeItem {
                    file: self.key.clone(),
                    kind: FileNoticeKind::TooLarge,
                    reason: None,
                    truncation: Some(truncation),
                }),
                None,
            );
        }
        // Anchors that found no item (for example a hidden anchor after the trailing open gap
        // was closed by the line count) are shown at the file end rather than dropped.
        let leftovers: Vec<Emit> = std::mem::take(&mut self.slots.lines)
            .into_values()
            .chain(std::mem::take(&mut self.slots.hidden).into_values())
            .flatten()
            .collect();
        for emit in leftovers {
            self.doc.emit(emit, &mut self.items);
            self.parents.resize(self.items.len(), None);
        }
    }

    fn hunk(&mut self, hunk: &DocHunk) {
        let header = u32::try_from(self.items.len()).ok();
        let layers = match &self.state.attribution {
            AttributionState::Loaded(attribution) => {
                let mut layers: Vec<u64> = hunk
                    .lines
                    .iter()
                    .filter_map(|line| match line.kind {
                        ReviewLineKind::Added => attribution.layer(ReviewLineSide::New, line.new?),
                        ReviewLineKind::Removed => {
                            attribution.layer(ReviewLineSide::Old, line.old?)
                        }
                        ReviewLineKind::Context => None,
                    })
                    .collect();
                layers.sort_unstable();
                layers.dedup();
                layers
            }
            _ => Vec::new(),
        };
        let since_lines = self.since_lines(hunk);
        self.hunk_seen = since_lines == Some(0);
        // A hunk seen before folds to its header, unless something is anchored in it or it
        // was shown again.
        let held_open = self.hunk_seen && self.anchors_in(hunk);
        let folded = self.hunk_seen
            && !held_open
            && self.doc.fold_seen_hunks
            && !self.doc.hunk_revealed(&self.key, hunk.range.new_start);
        self.push(
            ReviewItem::HunkHeader(HunkHeaderItem {
                file: self.key.clone(),
                old_start: hunk.range.old_start,
                old_count: hunk.range.old_count,
                new_start: hunk.range.new_start,
                new_count: hunk.range.new_count,
                heading: hunk.heading.clone(),
                layers,
                since_lines,
                folded,
                held_open,
                rows: diff_rows(&hunk.lines, self.doc.layout),
            }),
            header,
        );
        if folded {
            self.hunk_seen = false;
            return;
        }
        match self.doc.layout {
            LayoutMode::Unified => {
                for line in &hunk.lines {
                    self.unified_line(line, header);
                }
            }
            LayoutMode::SideBySide => self.paired_lines(&hunk.lines, header),
        }
        self.hunk_seen = false;
    }

    fn unified_line(&mut self, line: &DocLine, parent: Option<u32>) {
        let kind = line_kind(line.kind);
        let side = if kind == LineKind::Removed {
            ReviewLineSide::Old
        } else {
            ReviewLineSide::New
        };
        let layer = self.layer(
            side,
            if side == ReviewLineSide::Old {
                line.old
            } else {
                line.new
            },
            kind,
        );
        let since = match side {
            ReviewLineSide::Old => self.since(side, line.old),
            ReviewLineSide::New => self.since(side, line.new),
        };
        if line.new.is_some() {
            self.removals_before(line.new, parent);
        }
        self.push(
            ReviewItem::Line(LineItem {
                file: self.key.clone(),
                kind,
                old_line: line.old,
                new_line: line.new,
                content: LineContent::Text(line.text.clone()),
                layer,
                since,
                was: if since && side == ReviewLineSide::New {
                    self.was(line.new)
                } else {
                    None
                },
                seen: self.hunk_seen,
            }),
            parent,
        );
        let at = self.items.len() - 1;
        self.after_line(ReviewLineSide::Old, line.old, parent, at);
        self.after_line(ReviewLineSide::New, line.new, parent, at);
    }

    fn pair_side(&self, line: &DocLine, side: ReviewLineSide) -> Option<PairSide> {
        let number = match side {
            ReviewLineSide::Old => line.old,
            ReviewLineSide::New => line.new,
        }?;
        let kind = line_kind(line.kind);
        let since = match (side, kind) {
            (ReviewLineSide::Old, LineKind::Removed) | (ReviewLineSide::New, _) => {
                self.since(side, Some(number))
            }
            (ReviewLineSide::Old, _) => false,
        };
        Some(PairSide {
            line: number,
            kind,
            content: LineContent::Text(line.text.clone()),
            layer: self.layer(side, Some(number), kind),
            since,
            was: if since && side == ReviewLineSide::New {
                self.was(Some(number))
            } else {
                None
            },
        })
    }

    fn push_pair(&mut self, old: Option<PairSide>, new: Option<PairSide>, parent: Option<u32>) {
        let emphasize = old
            .as_ref()
            .is_some_and(|side| side.kind == LineKind::Removed)
            && new
                .as_ref()
                .is_some_and(|side| side.kind == LineKind::Added);
        let (old_line, new_line) = (
            old.as_ref().map(|side| side.line),
            new.as_ref().map(|side| side.line),
        );
        if new_line.is_some() {
            self.removals_before(new_line, parent);
        }
        self.push(
            ReviewItem::LinePair(LinePairItem {
                file: self.key.clone(),
                old,
                new,
                emphasize,
                seen: self.hunk_seen,
            }),
            parent,
        );
        let at = self.items.len() - 1;
        self.after_line(ReviewLineSide::Old, old_line, parent, at);
        self.after_line(ReviewLineSide::New, new_line, parent, at);
    }

    /// Pair removed and added runs of a hunk positionally; context lines pair with themselves.
    fn paired_lines(&mut self, lines: &[DocLine], parent: Option<u32>) {
        let mut removed: Vec<&DocLine> = Vec::new();
        let mut added: Vec<&DocLine> = Vec::new();
        let flush = |this: &mut Self, removed: &mut Vec<&DocLine>, added: &mut Vec<&DocLine>| {
            for row in 0..removed.len().max(added.len()) {
                let old = removed
                    .get(row)
                    .and_then(|line| this.pair_side(line, ReviewLineSide::Old));
                let new = added
                    .get(row)
                    .and_then(|line| this.pair_side(line, ReviewLineSide::New));
                this.push_pair(old, new, parent);
            }
            removed.clear();
            added.clear();
        };
        for line in lines {
            match line.kind {
                ReviewLineKind::Removed => {
                    if !added.is_empty() {
                        flush(self, &mut removed, &mut added);
                    }
                    removed.push(line);
                }
                ReviewLineKind::Added => added.push(line),
                ReviewLineKind::Context => {
                    flush(self, &mut removed, &mut added);
                    let old = self.pair_side(line, ReviewLineSide::Old);
                    let new = self.pair_side(line, ReviewLineSide::New);
                    self.push_pair(old, new, parent);
                }
            }
        }
        flush(self, &mut removed, &mut added);
    }

    fn region(&mut self, region: &Region) {
        let side = self.state.context_side();
        let Some(end) = region.end else {
            let hidden_threads = self.slots.hidden.values().map(Vec::len).sum();
            self.push(
                ReviewItem::Gap(GapItem {
                    file: self.key.clone(),
                    side,
                    start: region.start,
                    end: None,
                    other_start: region.other_line(region.start),
                    state: GapState::OpenEnded,
                    hidden_threads,
                }),
                None,
            );
            let hidden = std::mem::take(&mut self.slots.hidden);
            for emit in hidden.into_values().flatten() {
                self.doc.emit(emit, &mut self.items);
                self.parents.resize(self.items.len(), None);
            }
            return;
        };
        let mut cursor = region.start;
        for (start, stop) in self.state.revealed.intersect(region.start, end) {
            if start > cursor {
                self.gap(region, cursor, start - 1);
            }
            for line in start..=stop {
                self.expanded_line(region, line);
            }
            cursor = stop.saturating_add(1);
        }
        if cursor <= end && cursor >= region.start {
            self.gap(region, cursor, end);
        }
    }

    fn gap(&mut self, region: &Region, start: u32, end: u32) {
        let new_end = match self.state.context_side() {
            ReviewLineSide::New => Some(end),
            ReviewLineSide::Old => region.other_line(end),
        };
        if let Some(new_end) = new_end {
            self.removals_before(new_end.checked_add(1), None);
        }
        let hidden: Vec<u32> = self
            .slots
            .hidden
            .range(start..=end)
            .map(|(line, _)| *line)
            .collect();
        let hidden_threads = hidden
            .iter()
            .filter_map(|line| self.slots.hidden.get(line))
            .map(Vec::len)
            .sum();
        self.push(
            ReviewItem::Gap(GapItem {
                file: self.key.clone(),
                side: self.state.context_side(),
                start,
                end: Some(end),
                other_start: region.other_line(start),
                state: GapState::Hidden,
                hidden_threads,
            }),
            None,
        );
        for line in hidden {
            if let Some(emits) = self.slots.hidden.remove(&line) {
                for emit in emits {
                    self.doc.emit(emit, &mut self.items);
                    self.parents.resize(self.items.len(), None);
                }
            }
        }
    }

    fn expanded_content(&self, line: u32) -> LineContent {
        if let Some(text) = self.loaded.context.get(&line) {
            return LineContent::Text(text.clone());
        }
        self.loaded
            .unavailable
            .iter()
            .rev()
            .find(|(start, end, _)| (*start..=*end).contains(&line))
            .map_or(LineContent::Loading, |(_, _, reason)| {
                LineContent::Unavailable(reason.clone())
            })
    }

    fn expanded_line(&mut self, region: &Region, line: u32) {
        let side = self.state.context_side();
        let other = region.other_line(line);
        let content = self.expanded_content(line);
        let (old, new) = match side {
            ReviewLineSide::New => (other, Some(line)),
            ReviewLineSide::Old => (Some(line), other),
        };
        if new.is_some() {
            self.removals_before(new, None);
        }
        let since = self.since(ReviewLineSide::New, new);
        let was = if since { self.was(new) } else { None };
        match self.doc.layout {
            LayoutMode::Unified => {
                self.push(
                    ReviewItem::Line(LineItem {
                        file: self.key.clone(),
                        kind: LineKind::Expanded,
                        old_line: old,
                        new_line: new,
                        content,
                        layer: None,
                        since,
                        was,
                        seen: false,
                    }),
                    None,
                );
            }
            LayoutMode::SideBySide => {
                let make = |line: Option<u32>, since: bool, was: Option<Arc<str>>| {
                    line.map(|line| PairSide {
                        line,
                        kind: LineKind::Expanded,
                        content: content.clone(),
                        layer: None,
                        since,
                        was,
                    })
                };
                self.push(
                    ReviewItem::LinePair(LinePairItem {
                        file: self.key.clone(),
                        old: make(old, false, None),
                        new: make(new, since, was),
                        emphasize: false,
                        seen: false,
                    }),
                    None,
                );
            }
        }
        let at = self.items.len() - 1;
        self.after_line(side, Some(line), None, at);
    }
}
