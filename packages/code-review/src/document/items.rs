//! Review document items. Items are renderer-neutral data: no layout,
//! styling, or terminal types.

use super::keys::{FileNoticeKind, FileRef, ItemKey};
use bcode_code_review_models::{
    DeltaKind, FileSince, ReviewFileStatus, ReviewHunksTruncation, ReviewIndexFlag, ReviewLineSide,
    ReviewThreadKind, ReviewThreadSeverity,
};
use std::collections::BTreeSet;
use std::sync::Arc;

/// Diff layout of the document's line items.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LayoutMode {
    /// One [`ReviewItem::Line`] per diff line.
    #[default]
    Unified,
    /// One [`ReviewItem::LinePair`] per side-by-side row.
    SideBySide,
}

/// How a source under comparison shows its files (see `docs/review-stack-history.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompareView {
    /// The whole change, with what is new since the baseline marked.
    #[default]
    Full,
    /// Only what changed since the baseline: each changed file from the baseline's change
    /// replayed on today's base to the current code.
    Changes,
}

/// What a source's comparison found, shown under its header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompareNoteItem {
    /// Workspace source id.
    pub source_id: String,
    /// Part index.
    pub part: Option<u32>,
    /// What the comparison found; `None` while it computes.
    pub kind: Option<DeltaKind>,
    /// How the source shows its files.
    pub view: CompareView,
    /// Files changed (or new) since the baseline.
    pub changed_files: usize,
    /// Files unchanged since the baseline.
    pub unchanged_files: usize,
    /// Paths the baseline's change had that the current change no longer has.
    pub dropped: Vec<String>,
    /// Lines added since the baseline.
    pub added: u64,
    /// Lines removed since the baseline.
    pub removed: u64,
    /// Whether files the comparison hides (unchanged, or every file of a layer only rebased)
    /// are shown anyway.
    pub files_shown: bool,
}

/// A file's versions in its pull request: in how many of the layer's version steps it
/// changed, and which step it shows when stepped to one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileVersionsItem {
    /// Steps (pairs of consecutive versions) that changed the file.
    pub changed_in: usize,
    /// Steps of the layer.
    pub steps: usize,
    /// The number of the version shown (1-based, as the layer's version list counts them).
    pub version: usize,
    /// The step shown (0-based, into the layer's steps), when the file was stepped to one;
    /// `None` when it is compared like its layer.
    pub shown: Option<usize>,
    /// Whether an earlier step changed the file.
    pub previous: bool,
    /// Whether a later step can be shown (or the layer's comparison again).
    pub next: bool,
}

/// Lines of the baseline's own change that the current change no longer has: a marker between
/// lines, expandable to the removed text (read-only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedSinceItem {
    /// File.
    pub file: FileRef,
    /// The marker stands before this new-side line.
    pub before_new_line: u32,
    /// The removed lines' text.
    pub lines: Arc<[String]>,
    /// Whether the removed text shows.
    pub expanded: bool,
    /// The lines were removed since `HEAD` (uncommitted), not since a comparison's baseline.
    pub uncommitted: bool,
}

/// Lines of a working-tree file added and removed since `HEAD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Uncommitted {
    /// Lines added or changed.
    pub additions: u32,
    /// Lines removed.
    pub deletions: u32,
    /// The file is binary and its content changed (no lines are counted).
    pub binary: bool,
    /// The file was renamed (staged) since `HEAD`.
    pub renamed: bool,
}

/// Kind of one displayed line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    /// Unchanged line inside a hunk.
    Context,
    /// Added line.
    Added,
    /// Removed line.
    Removed,
    /// Unchanged line revealed from a gap.
    Expanded,
}

impl LineKind {
    /// Whether the line is an addition or removal.
    #[must_use]
    pub const fn is_change(self) -> bool {
        matches!(self, Self::Added | Self::Removed)
    }
}

/// Text of one line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineContent {
    /// Loaded text (without the diff marker or line terminator).
    Text(Arc<str>),
    /// Revealed context whose text is being read from its blob.
    Loading,
    /// Revealed context whose text could not be read.
    Unavailable(Arc<str>),
}

impl LineContent {
    /// Loaded text, when available.
    #[must_use]
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            Self::Loading | Self::Unavailable(_) => None,
        }
    }
}

/// Load state of a file's content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileLoad {
    /// Not resident; shown as a placeholder.
    Unloaded,
    /// Requested; shown as a placeholder.
    Loading,
    /// Resident.
    Loaded,
    /// The request failed.
    Failed(Arc<str>),
}

/// Layer label of a stack review (pull request number), from `stack-attribution`.
pub type LayerNumber = u64;

/// Header of one source or source part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceHeaderItem {
    /// Workspace source id.
    pub source_id: String,
    /// Part index.
    pub part: Option<u32>,
    /// Source label (and part label for multi-part sources).
    pub label: String,
    /// Stack layer this source reviews, or the top one when it reviews a whole stack.
    pub layer: Option<StackLayerLabel>,
    /// Number of files in the group.
    pub file_count: usize,
    /// Number of viewed files in the group.
    pub viewed_count: usize,
    /// Whether the group's files are still being listed.
    pub loading: bool,
}

/// The introduction of a source, before its files.
///
/// For a pull request: its description, reviews, and conversation, ending in a break before
/// the first file. What it shows is the presenter's; the document only places it (see
/// [`super::ReviewDocument::set_intros`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceIntroItem {
    /// Workspace source id.
    pub source_id: String,
    /// Whether the source's header (banner) is shown above it.
    pub under_header: bool,
}

/// Position of a reviewed stack layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackLayerLabel {
    /// Pull request number.
    pub number: LayerNumber,
    /// Pull request title.
    pub title: String,
    /// One-based position from the trunk.
    pub position: usize,
    /// Layers in the stack: for a layer of a step-through review, the most any of the review's
    /// stack-layer sources resolved (the whole stack as far as the review reaches); for a stack
    /// source, its layers.
    pub count: usize,
    /// Whether this source reviews the whole stack rather than one layer.
    pub whole_stack: bool,
    /// Branch the layer's pull request goes into (empty when unknown).
    pub base_branch: String,
    /// Branch the layer's pull request comes from (empty when unknown).
    pub head_branch: String,
}

/// Header of one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHeaderItem {
    /// File.
    pub file: FileRef,
    /// File status.
    pub status: ReviewFileStatus,
    /// Old path for renames and copies.
    pub old_path: Option<String>,
    /// Added lines.
    pub additions: u32,
    /// Removed lines.
    pub deletions: u32,
    /// Index flags.
    pub flags: BTreeSet<ReviewIndexFlag>,
    /// Whether the file shows as viewed.
    pub viewed: bool,
    /// Content load state.
    pub load: FileLoad,
    /// Stack layers that wrote or removed lines of this file (whole-stack reviews).
    pub layers: Vec<LayerNumber>,
    /// Threads anchored in this file (including outdated ones), resident or not.
    pub thread_count: usize,
    /// How the file changed since the comparison's baseline, when its source is compared.
    pub since: Option<FileSince>,
    /// The file's versions in its pull request, once its layer's version steps are known.
    pub versions: Option<FileVersionsItem>,
    /// Position of the file in its group (1-based).
    pub position: u32,
    /// Files in its group.
    pub count: u32,
    /// The file's content is collapsed (only its header shows).
    pub collapsed: bool,
    /// Lines changed since `HEAD`, when uncommitted changes are marked and the file has some.
    pub uncommitted: Option<Uncommitted>,
}

/// The end of a file: the break before the next one (see [`super::FileChrome::ends`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEndItem {
    /// File.
    pub file: FileRef,
    /// Position (1-based) of the next file of the same group, when there is one.
    pub next_position: Option<u32>,
    /// Files in the group.
    pub count: u32,
    /// This file is folded: its card ends at its header.
    pub folded: bool,
    /// This file and the next are both folded: a run of folded headers reads as a list, so the
    /// break between them is a light one.
    pub tight: bool,
}

/// The facts and actions under a file's header (see [`super::FileChrome::details`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDetailsItem {
    /// File.
    pub file: FileRef,
    /// File status.
    pub status: ReviewFileStatus,
    /// Old path for renames and copies.
    pub old_path: Option<String>,
    /// Index flags.
    pub flags: BTreeSet<ReviewIndexFlag>,
    /// Stack layers that wrote or removed lines of this file (whole-stack reviews).
    pub layers: Vec<LayerNumber>,
    /// Threads anchored in this file.
    pub thread_count: usize,
    /// Lines of the file's new side (old side for a deleted file), when known.
    pub line_count: Option<u32>,
    /// Hunks of the file's diff, once its content is resident.
    pub hunks: Option<u32>,
    /// Whether the file shows as viewed.
    pub viewed: bool,
    /// The file's content is collapsed.
    pub collapsed: bool,
    /// The file belongs to a stack source.
    pub in_stack: bool,
}

/// Estimated-height stand-in for a file whose content is not resident.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaceholderItem {
    /// File.
    pub file: FileRef,
    /// Estimated rows of the file's content, from its `+/-` counts.
    pub estimated_rows: u32,
    /// Whether the content has been requested.
    pub loading: bool,
}

/// Notice about a file's content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileNoticeItem {
    /// File.
    pub file: FileRef,
    /// Kind.
    pub kind: FileNoticeKind,
    /// Failure reason for [`FileNoticeKind::Unavailable`].
    pub reason: Option<Arc<str>>,
    /// Truncation details for [`FileNoticeKind::TooLarge`].
    pub truncation: Option<ReviewHunksTruncation>,
}

/// Header of one hunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HunkHeaderItem {
    /// File.
    pub file: FileRef,
    /// Old-side start line.
    pub old_start: u32,
    /// Old-side line count.
    pub old_count: u32,
    /// New-side start line.
    pub new_start: u32,
    /// New-side line count.
    pub new_count: u32,
    /// Hunk heading (enclosing function), when git reported one.
    pub heading: Option<Arc<str>>,
    /// Stack layers that wrote or removed lines of this hunk.
    pub layers: Vec<LayerNumber>,
    /// Lines of the hunk new (or removed) since the comparison's baseline, once its file is
    /// marked; `None` while it is not.
    pub since_lines: Option<u32>,
    /// Whether the hunk, with nothing new since the baseline, is folded to this header.
    pub folded: bool,
    /// Whether the hunk has nothing new since the baseline but cannot fold, because a comment,
    /// a draft, or the composer is anchored in it.
    pub held_open: bool,
    /// Rows the hunk's lines take in the document's layout: what a folded hunk hides.
    pub rows: u32,
}

impl HunkHeaderItem {
    /// Whether the hunk has lines new since the comparison's baseline.
    #[must_use]
    pub fn since(&self) -> bool {
        self.since_lines.is_some_and(|lines| lines > 0)
    }

    /// Whether the hunk's file is marked and nothing in the hunk is new since the baseline.
    #[must_use]
    pub fn seen(&self) -> bool {
        self.since_lines == Some(0)
    }
}

/// One unified line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineItem {
    /// File.
    pub file: FileRef,
    /// Line kind.
    pub kind: LineKind,
    /// Old-side line number, when the line exists on the old side.
    pub old_line: Option<u32>,
    /// New-side line number, when the line exists on the new side.
    pub new_line: Option<u32>,
    /// Text.
    pub content: LineContent,
    /// Stack layer that wrote (added) or removed this line.
    pub layer: Option<LayerNumber>,
    /// Whether the line is new (or newly removed) since the comparison's baseline.
    pub since: bool,
    /// The line it replaced in the baseline, when it is new since then and replaced one.
    pub was: Option<Arc<str>>,
    /// Whether the line is in a hunk with nothing new since the comparison's baseline.
    pub seen: bool,
}

impl LineItem {
    /// Side this line is keyed by.
    #[must_use]
    pub const fn key_side(&self) -> (ReviewLineSide, u32) {
        match (self.kind, self.new_line, self.old_line) {
            (LineKind::Removed, _, Some(old)) | (_, None, Some(old)) => (ReviewLineSide::Old, old),
            (_, Some(new), _) => (ReviewLineSide::New, new),
            (_, None, None) => (ReviewLineSide::New, 0),
        }
    }
}

/// One side of a side-by-side row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairSide {
    /// Line number on this side.
    pub line: u32,
    /// Line kind.
    pub kind: LineKind,
    /// Text.
    pub content: LineContent,
    /// Stack layer that wrote or removed this line.
    pub layer: Option<LayerNumber>,
    /// Whether the line is new (or newly removed) since the comparison's baseline.
    pub since: bool,
    /// The line it replaced in the baseline, when it is new since then and replaced one.
    pub was: Option<Arc<str>>,
}

/// One side-by-side row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinePairItem {
    /// File.
    pub file: FileRef,
    /// Old side.
    pub old: Option<PairSide>,
    /// New side.
    pub new: Option<PairSide>,
    /// Intra-line pairing hint: a removed line paired with an added line, whose changed spans
    /// can be emphasized.
    pub emphasize: bool,
    /// Whether the row is in a hunk with nothing new since the comparison's baseline.
    pub seen: bool,
}

/// A comment card anchored at a line, as the line's gutter lists it.
///
/// A line lists every thread and AI answer anchored at it. The cards not shown inline (see
/// [`super::ReviewDocument::set_gutter`] and [`super::ReviewDocument::set_rolled`]) are left out
/// of the document and stand behind the line's marker or a card shown on the line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GutterEntry {
    /// The card's key ([`super::ItemKey::Thread`] or [`super::ItemKey::AgentThread`]).
    pub key: super::ItemKey,
    /// Side of the line it is anchored to.
    pub side: ReviewLineSide,
    /// What it is.
    pub kind: GutterEntryKind,
    /// Whether its card is shown under the line.
    pub shown: bool,
}

/// What a [`GutterEntry`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GutterEntryKind {
    /// A comment thread.
    Thread {
        /// Whether it is resolved.
        resolved: bool,
    },
    /// An AI answer.
    Agent,
}

/// State of a gap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GapState {
    /// Hidden context of known extent.
    Hidden,
    /// Hidden context after the last hunk whose end is not known until the file's line count
    /// arrives.
    OpenEnded,
}

/// Unexpanded context between, before, or after hunks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GapItem {
    /// File.
    pub file: FileRef,
    /// Side the gap's line numbers are counted on (the new side, or the old side for deleted
    /// files).
    pub side: ReviewLineSide,
    /// First hidden line on `side`.
    pub start: u32,
    /// Last hidden line on `side`; `None` when [`GapState::OpenEnded`].
    pub end: Option<u32>,
    /// First hidden line on the other side, when it exists.
    pub other_start: Option<u32>,
    /// State.
    pub state: GapState,
    /// Threads whose anchor line is hidden in this gap.
    pub hidden_threads: usize,
}

impl GapItem {
    /// Hidden lines, when known.
    #[must_use]
    pub fn hidden_lines(&self) -> Option<u32> {
        self.end.map(|end| end - self.start + 1)
    }

    /// Hidden range on the old side, when it exists and is known.
    #[must_use]
    pub fn old_range(&self) -> Option<(u32, u32)> {
        let len = self.hidden_lines()?;
        match self.side {
            ReviewLineSide::Old => Some((self.start, self.start + len - 1)),
            ReviewLineSide::New => self.other_start.map(|start| (start, start + len - 1)),
        }
    }

    /// Hidden range on the new side, when it exists and is known.
    #[must_use]
    pub fn new_range(&self) -> Option<(u32, u32)> {
        let len = self.hidden_lines()?;
        match self.side {
            ReviewLineSide::New => Some((self.start, self.start + len - 1)),
            ReviewLineSide::Old => self.other_start.map(|start| (start, start + len - 1)),
        }
    }
}

/// Where an annotation is shown relative to its anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnchorPlacement {
    /// A review-level annotation.
    Review,
    /// A file-level annotation.
    File,
    /// After its anchor line (the last line of a range).
    Line,
    /// After the gap that hides its anchor line.
    HiddenContext,
    /// The file changed since the anchor was made and the anchor's lines are being looked for;
    /// shown at the file level meanwhile.
    Following,
    /// Where the anchor's lines are is not known, since content could not be read; shown at the
    /// file level. The anchor is not outdated by that.
    Unknown,
    /// The anchor no longer exists; shown at the file (or review) level, never moved to another
    /// line.
    Outdated(OutdatedReason),
}

impl AnchorPlacement {
    /// Whether the anchor is outdated.
    #[must_use]
    pub const fn is_outdated(self) -> bool {
        matches!(self, Self::Outdated(_))
    }
}

/// Why an anchor is outdated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutdatedReason {
    /// The anchored file is not part of the review.
    FileMissing,
    /// The anchored line no longer exists.
    LineMissing,
    /// The anchored lines changed, were removed, or are no longer the same kind of line (for
    /// example a removed line that is no longer removed).
    LineChanged,
    /// The anchored lines may be at more than one place (repeated lines), or the file is too
    /// large to compare. No place is guessed.
    PlaceUnclear,
    /// The anchor was made at a different head commit than the one under review and what it
    /// was made on is not available, so its line numbers may refer to other content.
    RevisionChanged,
    /// The file's content changed since the anchor was made and the content it was made on is
    /// not available, so its line numbers may refer to other content.
    ContentChanged,
}

/// Where an annotation was made, for one that is shown elsewhere or has no place any more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginalPlace {
    /// The file's path then.
    pub path: String,
    /// Whether the annotation is shown in a file of another path now.
    pub renamed: bool,
    /// Line range then on the anchor side, for line anchors.
    pub lines: Option<(ReviewLineSide, u32, u32)>,
    /// The commented lines as they were; empty when they are not known.
    pub text: Vec<bcode_code_review_models::ReviewOriginalLine>,
    /// Commented lines left out of `text`.
    pub omitted: u32,
}

/// A draft or imported thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadItem {
    /// Thread id.
    pub thread_id: String,
    /// Placement relative to the anchor.
    pub placement: AnchorPlacement,
    /// Comment ids in order.
    pub comment_ids: Vec<String>,
    /// Suggestions shown with this thread.
    pub suggestion_ids: Vec<String>,
    /// Whether every comment is resolved.
    pub resolved: bool,
    /// Thread kind.
    pub kind: ReviewThreadKind,
    /// Thread severity.
    pub severity: ReviewThreadSeverity,
    /// Line range on the anchor side, for line anchors: where the lines are now, or the
    /// original ones when they have no place.
    pub lines: Option<(ReviewLineSide, u32, u32)>,
    /// The original place, when this one moved from it or is outdated.
    pub original: Option<std::sync::Arc<OriginalPlace>>,
}

/// An AI exchange, or AI suggestions without one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentThreadItem {
    /// Exchange id, or suggestion id.
    pub id: String,
    /// Exchange id, when this item shows an exchange.
    pub exchange_id: Option<String>,
    /// Placement relative to the anchor.
    pub placement: AnchorPlacement,
    /// Suggestions shown with this exchange.
    pub suggestion_ids: Vec<String>,
    /// Line range on the anchor side, for line anchors: where the lines are now, or the
    /// original ones when they have no place.
    pub lines: Option<(ReviewLineSide, u32, u32)>,
    /// The original place, when this one moved from it or is outdated.
    pub original: Option<std::sync::Arc<OriginalPlace>>,
}

/// The inline composer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposerItem {
    /// Anchor being commented on.
    pub anchor: super::anchors::DocAnchor,
}

/// One item of the review document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewItem {
    /// Source or part header.
    SourceHeader(SourceHeaderItem),
    /// A source's introduction, before its files.
    SourceIntro(SourceIntroItem),
    /// What a source's comparison found.
    CompareNote(CompareNoteItem),
    /// Lines removed since the comparison's baseline.
    RemovedSince(RemovedSinceItem),
    /// File header.
    FileHeader(FileHeaderItem),
    /// Facts and actions under a file header.
    FileDetails(FileDetailsItem),
    /// The end of a file: the break before the next one.
    FileEnd(FileEndItem),
    /// Placeholder for non-resident content.
    Placeholder(PlaceholderItem),
    /// File notice.
    FileNotice(FileNoticeItem),
    /// Hunk header.
    HunkHeader(HunkHeaderItem),
    /// Unified line.
    Line(LineItem),
    /// Side-by-side row.
    LinePair(LinePairItem),
    /// Unexpanded context.
    Gap(GapItem),
    /// Thread.
    Thread(ThreadItem),
    /// AI exchange.
    AgentThread(AgentThreadItem),
    /// Composer.
    Composer(ComposerItem),
}

impl ReviewItem {
    /// Stable key of this item.
    #[must_use]
    pub fn key(&self) -> ItemKey {
        match self {
            Self::SourceHeader(item) => ItemKey::SourceHeader {
                source_id: item.source_id.clone(),
                part: item.part,
            },
            Self::SourceIntro(item) => ItemKey::SourceIntro {
                source_id: item.source_id.clone(),
            },
            Self::CompareNote(item) => ItemKey::CompareNote {
                source_id: item.source_id.clone(),
                part: item.part,
            },
            Self::RemovedSince(item) => ItemKey::RemovedSince {
                file: item.file.clone(),
                before: item.before_new_line,
            },
            Self::FileHeader(item) => ItemKey::FileHeader(item.file.clone()),
            Self::FileDetails(item) => ItemKey::FileDetails(item.file.clone()),
            Self::FileEnd(end) => ItemKey::FileEnd(end.file.clone()),
            Self::Placeholder(item) => ItemKey::Placeholder(item.file.clone()),
            Self::FileNotice(item) => ItemKey::FileNotice {
                file: item.file.clone(),
                kind: item.kind,
            },
            Self::HunkHeader(item) => ItemKey::HunkHeader {
                file: item.file.clone(),
                old_start: item.old_start,
                new_start: item.new_start,
            },
            Self::Line(item) => {
                let (side, line) = item.key_side();
                ItemKey::Line {
                    file: item.file.clone(),
                    side,
                    line,
                }
            }
            Self::LinePair(item) => ItemKey::LinePair {
                file: item.file.clone(),
                old: item.old.as_ref().map(|side| side.line),
                new: item.new.as_ref().map(|side| side.line),
            },
            Self::Gap(item) => ItemKey::Gap {
                file: item.file.clone(),
                start: item.start,
            },
            Self::Thread(item) => ItemKey::Thread {
                thread_id: item.thread_id.clone(),
            },
            Self::AgentThread(item) => ItemKey::AgentThread {
                id: item.id.clone(),
            },
            Self::Composer(_) => ItemKey::Composer,
        }
    }

    /// File this item belongs to.
    #[must_use]
    pub const fn file(&self) -> Option<&FileRef> {
        match self {
            Self::FileHeader(FileHeaderItem { file, .. })
            | Self::FileDetails(FileDetailsItem { file, .. })
            | Self::FileEnd(FileEndItem { file, .. })
            | Self::Placeholder(PlaceholderItem { file, .. })
            | Self::FileNotice(FileNoticeItem { file, .. })
            | Self::HunkHeader(HunkHeaderItem { file, .. })
            | Self::Line(LineItem { file, .. })
            | Self::LinePair(LinePairItem { file, .. })
            | Self::Gap(GapItem { file, .. })
            | Self::RemovedSince(RemovedSinceItem { file, .. }) => Some(file),
            Self::SourceHeader(_)
            | Self::SourceIntro(_)
            | Self::CompareNote(_)
            | Self::Thread(_)
            | Self::AgentThread(_)
            | Self::Composer(_) => None,
        }
    }

    /// Old and new line numbers of a line or row item.
    #[must_use]
    pub fn line_numbers(&self) -> Option<(Option<u32>, Option<u32>)> {
        match self {
            Self::Line(item) => Some((item.old_line, item.new_line)),
            Self::LinePair(item) => Some((
                item.old.as_ref().map(|side| side.line),
                item.new.as_ref().map(|side| side.line),
            )),
            _ => None,
        }
    }

    /// Whether this is a line (or a row with a side) new since the comparison's baseline.
    #[must_use]
    pub fn is_since(&self) -> bool {
        match self {
            Self::Line(item) => item.since,
            Self::LinePair(item) => {
                item.old.as_ref().is_some_and(|side| side.since)
                    || item.new.as_ref().is_some_and(|side| side.since)
            }
            _ => false,
        }
    }

    /// Whether this is a changed line (or a row with a changed side).
    #[must_use]
    pub fn is_change(&self) -> bool {
        match self {
            Self::Line(item) => item.kind.is_change(),
            Self::LinePair(item) => {
                item.old.as_ref().is_some_and(|side| side.kind.is_change())
                    || item.new.as_ref().is_some_and(|side| side.kind.is_change())
            }
            _ => false,
        }
    }

    /// Sticky-header level: files are level 0, hunks level 1.
    #[must_use]
    pub const fn header_level(&self) -> Option<u8> {
        match self {
            Self::FileHeader(_) => Some(0),
            Self::HunkHeader(_) => Some(1),
            _ => None,
        }
    }
}
